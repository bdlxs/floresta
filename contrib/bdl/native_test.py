"""Isolated native tests. Optional independent Core and Namecoin checks."""
import argparse
import asyncio
import json
import signal
import subprocess
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

from native_pool import ROOT, Floresta, listener
from bitcoin_solo import Job, digest
from chains import target_for
from test_bitcoin_solo import port
from test_multi import prepare, regtest

MINER = "mipcBbFg9gMiCh81Kj8tqqdgoZub1ZJRfn"
FEE = "n2eMqTT929pb1RDNuqEnxdaLau1rxy3efi"


@contextmanager
def daemon(binary, path, peer=1):
    number = port()
    cookie = path / "cookie"
    node = Floresta(number, cookie)
    peers = peer if isinstance(peer, tuple) else (peer,)
    args = [binary, "--network", "regtest", "--data-dir", path,
            "--disable-dns-seeds", *[v for p in peers for v in ("--connect", f"127.0.0.1:{p}")],
            "--rpc-address", f"127.0.0.1:{number}", "--rpc-cookie-file", cookie,
            "--no-log-file", "--no-cfilters", "--disable-electrum",
            "--no-assume-utreexo", "--assume-valid", "0"]
    with subprocess.Popen(args, stdout=subprocess.DEVNULL) as proc:
        try:
            for _ in range(300):
                if proc.poll() is not None:
                    raise RuntimeError("Daemon exited")
                try:
                    if node.request("getblockchaininfo", [])["chain"] == "regtest":
                        break
                except (OSError, ValueError):
                    pass
                time.sleep(.1)
            else:
                raise TimeoutError("Floresta")
            status = Path(f"/proc/{proc.pid}/status").read_text().splitlines()
            print([s for s in status if s.startswith(("VmHWM:", "VmRSS:", "RssFile:"))])
            print("Allocated bytes", sum(p.stat().st_blocks * 512 for p in path.rglob("*")))
            node.process = proc
            yield node
        finally:
            proc.send_signal(signal.SIGINT)
            try:
                proc.wait(timeout=20)
            except subprocess.TimeoutExpired:
                proc.terminate()
                proc.wait(timeout=20)
                print("Temporary daemon required SIGTERM after SIGINT")


async def stratum(btc, aux=None):
    user, child_fee = MINER, None
    if aux:
        child_miner, child_fee = await prepare(aux)
        user += "+" + child_miner
    user += ".native"
    async with await listener(btc, FEE, 0, 1, aux, child_fee) as server:
        reader, writer = await asyncio.open_connection(*server.sockets[0].getsockname())

        async def receive():
            return json.loads(await asyncio.wait_for(reader.readline(), 15))

        async def call(method, params):
            writer.write(json.dumps(dict(id=1, method="mining." + method, params=params)).encode() + b"\n")
            await writer.drain()
            reply = await receive()
            assert not reply.get("error"), reply.get("error")
            return reply["result"]

        try:
            _, extra, size = await call("subscribe", ["BDL-native"])
            assert size == 4 and await call("authorize", [user, "x"])
            assert (await receive())["method"] == "mining.set_difficulty"
            job, prev, first, last, branch, version, bits, stamp, clean = (await receive())["params"]
            assert clean and not branch
            root = digest(bytes.fromhex(first + extra + "00000000" + last))
            parent = b"".join(bytes.fromhex(prev[i:i+8])[::-1] for i in range(0, 64, 8))
            prefix = bytes.fromhex(version)[::-1] + parent + root
            prefix += bytes.fromhex(stamp)[::-1] + bytes.fromhex(bits)[::-1]
            nonce = next(n for n in range(500) if int.from_bytes(
                digest(prefix + n.to_bytes(4, "little")), "little") <= target_for(bits))
            header = prefix + nonce.to_bytes(4, "little")
            assert await call("submit", [user, job, "00000000", stamp, f"{nonce:08x}"])
            assert await btc.call("getbestblockhash") == digest(header)[::-1].hex()
            if aux:
                assert await aux.call("getblockcount") == 102
            print("Stratum native BTC" + (" + NMC AuxPoW" if aux else ""), "verified")
        finally:
            writer.close()
            await writer.wait_closed()


async def candidate(node, template):
    job = Job(template, await node.script(MINER), await node.script(FEE), bytes(4))
    for nonce in range(500):
        _, block, _ = job.candidate(bytes(4), template["curtime"], nonce, template["version"])
        if block:
            return block
    raise AssertionError("No regtest solution")


async def exercise(node, reference=None):
    await node.check()
    original = await node.template()
    assert original["height"] == 1
    if reference:
        model = await reference.template()
        for field in ("height", "previousblockhash", "bits", "target", "coinbasevalue",
                      "mintime", "default_witness_commitment", "transactions"):
            assert original[field] == model[field], field
    block = await candidate(node, original)
    bad = [block[:-1] + bytes([block[-1] ^ 1]),
           block[:-5] + bytes([1]) + block[-4:]]
    for changes in (dict(coinbasevalue=original["coinbasevalue"] + 1), dict(height=2),
                    dict(curtime=original["mintime"] - 1), dict(version=1),
                    dict(curtime=int(time.time()) + 8000), dict(bits="207ffffe")):
        bad.append(await candidate(node, dict(original, **changes)))
    nonce = next(i.to_bytes(4, "little") for i in range(500)
                 if int.from_bytes(digest(block[:76] + i.to_bytes(4, "little")), "little")
                 > int(original["target"], 16))
    bad.append(block[:76] + nonce + block[80:])
    before = await node.call("getroots")
    for raw in bad:
        reason = await node.call("submitblock", raw.hex())
        assert isinstance(reason, str) and reason
        assert await node.call("getbestblockhash") == original["previousblockhash"]
        assert await node.call("getroots") == before
        print("Rejected", reason)
    assert await node.call("submitblock", block.hex()) is None
    assert await node.call("submitblock", block.hex()) == "duplicate"
    assert await node.call("getroots") != before
    tip = digest(block[:80])[::-1].hex()
    assert await node.call("getbestblockhash") == tip
    if reference:
        assert await reference.call("submitblock", block.hex()) is None
        assert await reference.call("getbestblockhash") == tip
        print("Independent Core template and block verified")
    node.cached = None
    await stratum(node)
    return await node.call("getbestblockhash"), await node.call("getroots")


async def fees(node, ref):
    await ref.call("createwallet", "signer")
    payout = await ref.call("getnewaddress", "", "bech32")
    hashes = await ref.call("generatetoaddress", 100, payout)
    for height, h in enumerate(hashes, 1):
        raw = await ref.call("getblock", h, 0)
        reason = await node.call("submitblock", raw)
        assert reason is None, (height, reason)
    assert await node.call("getbestblockhash") == hashes[-1]
    coinbase = (await ref.call("getblock", hashes[0], 2))["tx"][0]
    assert coinbase["vout"][0]["value"] == 50

    async def signed(prev, value):
        address = await ref.call("getnewaddress", "", "bech32")
        raw = await ref.call("createrawtransaction", [{"txid": prev, "vout": 0}], {address: value})
        tx = await ref.call("signrawtransactionwithwallet", raw)
        assert tx["complete"]
        return tx["hex"], await ref.call("sendrawtransaction", tx["hex"])

    parent, first = await signed(coinbase["txid"], 49.9999)
    child, second = await signed(first, 49.9997)
    assert await node.call("sendrawtransaction", parent) == first
    assert await node.call("sendrawtransaction", child) == second
    t = await node.template()
    assert [tx["txid"] for tx in t["transactions"]] == [first, second], t["height"]
    assert [tx["fee"] for tx in t["transactions"]] == [10000, 20000]
    assert [tx["depends"] for tx in t["transactions"]] == [[], [1]]
    assert t["coinbasevalue"] == 5000030000
    assert (await ref.template())["default_witness_commitment"] == t["default_witness_commitment"]
    block = await candidate(node, t)
    old = await node.call("getroots")
    # Mutate only the signature and recompute the witness commitment so
    # script verification, not the structural check, must reject the spend.
    decoded = await ref.call("decoderawtransaction", parent)
    sig = bytes.fromhex(decoded["vin"][0]["txinwitness"][0])
    mutated = bytearray.fromhex(parent)
    mutated[mutated.index(sig) + 10] ^= 1
    child_hash = digest(bytes.fromhex(child))
    root = digest(digest(bytes(32) + digest(mutated)) + digest(child_hash + child_hash))
    commitment = "6a24aa21a9ed" + digest(root + bytes(32)).hex()
    invalid = dict(t, default_witness_commitment=commitment,
                   transactions=[dict(t["transactions"][0], data=mutated.hex()), t["transactions"][1]])
    bad = await candidate(node, invalid)
    assert await node.call("submitblock", bad.hex()) == "bad-block-transactions"
    assert await ref.call("submitblock", bad.hex()) is not None
    assert await node.call("getroots") == old
    print("Bad signature rejected by Floresta and Core")
    excessive = await candidate(node, dict(t, coinbasevalue=t["coinbasevalue"] + 1))
    assert await node.call("submitblock", excessive.hex()) == "bad-block-transactions"
    assert await node.call("getroots") == old
    assert await node.call("submitblock", block.hex()) is None
    assert await node.call("getrawmempool") == []
    assert await ref.call("submitblock", block.hex()) is None
    assert await node.call("getbestblockhash") == await ref.call("getbestblockhash")
    print("Mature spend, child, 30000 sat, Utreexo proof and Core validation verified")
    next_tx, txid = await signed(second, 49.9996)
    assert await node.call("sendrawtransaction", next_tx) == txid
    node.cached = None
    following = await node.template()
    assert [tx["txid"] for tx in following["transactions"]] == [txid]
    return next_tx, await candidate(node, following), await node.call("getroots")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--compare", action="store_true")
    parser.add_argument("--merged", action="store_true")
    parser.add_argument("--fees", action="store_true")
    parser.add_argument("--p2p", action="store_true")
    args = parser.parse_args()
    if not __debug__:
        raise RuntimeError("Assertions required")
    with tempfile.TemporaryDirectory() as tmp:
        with daemon(args.binary, Path(tmp)) as node:
            if args.compare:
                with regtest(ROOT / "coins-v1", "BTC") as (ref, _):
                    expected = asyncio.run(exercise(node, ref))
            else:
                expected = asyncio.run(exercise(node))
        with daemon(args.binary, Path(tmp)) as node:
            assert (node.request("getbestblockhash", []), node.request("getroots", [])) == expected
            print("Persistent tip and Utreexo roots verified")
            if args.merged:
                with regtest(ROOT / "coins-v1", "NMC") as (aux, _):
                    asyncio.run(stratum(node, aux))
    if args.fees:
        with regtest(ROOT / "coins-v1", "BTC") as (ref, _):
            with tempfile.TemporaryDirectory() as tmp:
                with daemon(args.binary, Path(tmp)) as node:
                    tx, raw, roots = asyncio.run(fees(node, ref))
                with daemon(args.binary, Path(tmp)) as node:
                    txid = node.request("sendrawtransaction", [tx])
                    assert node.request("getroots", []) == roots
                    txs = node.request("getblocktemplate", [{"rules": ["segwit"]}])["transactions"]
                    assert [item["txid"] for item in txs] == [txid]
                    assert node.request("submitblock", [raw.hex()]) is None
                    assert node.request("getroots", []) != roots
                    assert ref.request("submitblock", [raw.hex()]) is None
                    print("Persisted proof restored and spent after restart")
    if args.p2p:
        propagation(args.binary)


def propagation(binary):
    with regtest(ROOT / "coins-v1", "BTC") as (peer, p2p), tempfile.TemporaryDirectory() as tmp:
        # Start from a shared fresh parent so Core is outside IBD and can
        # directly fetch a newly announced block. Only the parent uses RPC.
        peer.request("createwallet", ["seed"])
        h = peer.request("generatetoaddress", [1, peer.request("getnewaddress", [])])[0]
        with daemon(binary, Path(tmp)) as node:
            assert node.request("submitblock", [peer.request("getblock", [h, 0])]) is None
        with daemon(binary, Path(tmp), p2p) as node:
            for _ in range(300):
                if node.request("getconnectioncount", []):
                    break
                time.sleep(.1)
            else:
                raise TimeoutError("No regtest connection")
            assert not peer.request("getblockchaininfo", [])["initialblockdownload"]
            asyncio.run(stratum(node))
            tip = node.request("getbestblockhash", [])
            for _ in range(150):
                if peer.request("getbestblockhash", []) == tip:
                    print("Core received the validated block via P2P")
                    for state in peer.request("getpeerinfo", []):
                        peer.request("disconnectnode", [state["addr"]])
                    return
                time.sleep(.1)
            info = peer.request("getblockchaininfo", [])
            print("Core blocks, headers", info["blocks"], info["headers"])
            for state in peer.request("getpeerinfo", []):
                print("P2P commands", list(state["bytesrecv_per_msg"]), list(state["bytessent_per_msg"]))
            raise TimeoutError("P2P propagation")


if __name__ == "__main__":
    main()
