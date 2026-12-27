"""Regtest-only reorg, crash, RPC and bounded-storage tests."""
import argparse
import concurrent.futures
import tempfile
import time
from pathlib import Path

from endurance import Local, mine, spend
from native_test import ROOT, daemon, regtest

OPTIONS = {"rules": ["segwit"]}


def longpoll(node, trigger):
    rpc = Local(node)
    old = rpc("getblocktemplate", OPTIONS)
    with concurrent.futures.ThreadPoolExecutor(1) as pool:
        future = pool.submit(rpc, "getblocktemplate", dict(OPTIONS, longpollid=old["longpollid"]))
        time.sleep(.5)
        assert not future.done()
        trigger()
        fresh = future.result(timeout=12)
        assert fresh["longpollid"] != old["longpollid"]
        rpc.conn.close()
        return fresh


def fork(binary):
    with regtest(ROOT / "coins-v1", "BTC") as (ref, _), tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp)
        core = Local(ref)
        core("createwallet", "fork")
        payout = core("getnewaddress", "", "bech32")
        script = bytes.fromhex(core("validateaddress", payout)["scriptPubKey"])
        with daemon(binary, path) as node:
            rpc = Local(node)
            hashes = core("generatetoaddress", 100, payout)
            for h in hashes:
                assert rpc("submitblock", core("getblock", h, 0)) is None
            # Compete with a parent older than the default rollback window.
            assert rpc("submitblock", core("getblock", hashes[2], 0)) == "reorg-history-unavailable"
            assert rpc("getbestblockhash") == hashes[-1]
            first = core("getblock", hashes[0], 1)["tx"][0]
            raw = spend(core, first, payout, 49.9999)
            replacement = spend(core, first, payout, 49.9998)
            txid = core("decoderawtransaction", raw)["txid"]
            t = longpoll(node, lambda: rpc("sendrawtransaction", raw))
            assert t["transactions"][0]["txid"] == txid
            block, tip, _ = mine(t, script)
            fresh = longpoll(node, lambda: submit(rpc, block))
            assert fresh["previousblockhash"] == tip
            assert core("submitblock", block) is None
            print("Longpoll woke on mempool and tip changes")
            for depth in (1, 3, 6):
                for _ in range(depth-1):
                    h = core("generatetoaddress", 1, payout)[0]
                    submit(rpc, core("getblock", h, 0))
                prior = rpc("getbestblockhash")
                core("invalidateblock", tip)
                for i in range(depth+1):
                    h = core("generateblock", core("getnewaddress"), [])["hash"]
                    reason = rpc("submitblock", core("getblock", h, 0))
                    if i < depth:
                        assert reason == "inconclusive-not-best-prevblk", (depth, i, reason)
                        assert rpc("getbestblockhash") == prior
                    else:
                        assert reason is None, (depth, i, reason)
                assert rpc("getbestblockhash") == core("getbestblockhash")
                assert rpc("getrawmempool") == [txid]
                t = rpc("getblocktemplate", OPTIONS)
                assert t["transactions"][0]["txid"] == txid
                block, tip, _ = mine(t, script, f"redo{depth}".encode())
                submit(rpc, block)
                assert core("submitblock", block) is None
                assert not rpc("getrawmempool")
                print("Reorg, restoration and respending verified at depth", depth)
            # A different spend on the winning branch must prevent resurrection.
            core("invalidateblock", tip)
            h = core("generateblock", core("getnewaddress"), [])["hash"]
            assert rpc("submitblock", core("getblock", h, 0)) == "inconclusive-not-best-prevblk"
            h = core("generateblock", core("getnewaddress"), [replacement])["hash"]
            submit(rpc, core("getblock", h, 0))
            assert rpc("getbestblockhash") == h
            assert not rpc("getrawmempool")
            assert not rpc("getblocktemplate", OPTIONS)["transactions"]
            print("Winning branch conflict excluded from re-admission")
            tip = rpc("getbestblockhash")
            roots = rpc("getroots")
            rpc.conn.close()
        with daemon(binary, path) as node:
            assert node.request("getbestblockhash", []) == tip
            assert node.request("getroots", []) == roots
        core.conn.close()


def submit(rpc, block):
    result = rpc("submitblock", block)
    assert result is None, result


def faults(binary):
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp)
        with daemon(binary, path) as node:
            rpc = Local(node)
            t = rpc("getblocktemplate", OPTIONS)
            raw, _, _ = mine(t, b"\x51")
            submit(rpc, raw)
            journal = next(path.rglob("mining-proofs-v1"))
            prior = rpc("getbestblockhash")
            roots = rpc("getroots")
            block, tip, _ = mine(rpc("getblocktemplate", OPTIONS), b"\x51")
            # Only the temporary journal's scratch path is redirected to Linux's
            # device that rejects writes with ENOSPC. Never fill the host disk.
            scratch = journal / "writing"
            scratch.symlink_to("/dev/full")
            assert rpc("submitblock", block) == "proof-journal-write"
            assert rpc("getbestblockhash") == prior and rpc("getroots") == roots
            scratch.rename(journal / "full-device")
            scratch.mkdir()
            assert rpc("submitblock", block) == "proof-journal-write"
            assert rpc("getbestblockhash") == prior
            scratch.rename(journal / "bad-path")
            submit(rpc, block)
            roots = rpc("getroots")
            node.process.kill()
            node.process.wait(timeout=10)
            rpc.conn.close()
        # Emulate interruption between validated chain flush and checkpoint rename.
        (journal / "2.snap").rename(journal / "pending")
        (journal / "writing").write_bytes(b"BDLPRF01")
        with daemon(binary, path) as node:
            rpc = Local(node)
            assert rpc("getbestblockhash") == tip and rpc("getroots") == roots
            submit(rpc, mine(rpc("getblocktemplate", OPTIONS), b"\x51")[0])
            assert (journal / "2.snap").exists()
            tip = rpc("getbestblockhash")
            rpc.conn.close()
        slot = journal / "3.snap"
        good = slot.read_bytes()
        (journal / "recovery.snap").write_bytes(good)
        slot.write_bytes(good[:-1])
        with daemon(binary, path) as node:
            rpc = Local(node)
            assert rpc("getbestblockhash") == tip
            assert slot.read_bytes() == good
            rpc.conn.close()
        print("ENOSPC, journal I/O error, SIGKILL and pending checkpoint verified")


def peers(binary):
    with regtest(ROOT / "coins-v1", "BTC") as (one, p1), regtest(ROOT / "coins-v1", "BTC") as (two, p2):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            a, b = Local(one), Local(two)
            a("createwallet", "seed")
            h = a("generatetoaddress", 1, a("getnewaddress"))[0]
            raw = a("getblock", h, 0)
            submit(b, raw)
            with daemon(binary, path) as node:
                submit(Local(node), raw)
            for cycle in range(2):
                with daemon(binary, path, (p1,p2)) as node:
                    rpc = Local(node)
                    for _ in range(300):
                        if rpc("getconnectioncount") >= 2:
                            break
                        time.sleep(.1)
                    else:
                        raise TimeoutError("two local peers")
                    for _ in range(5):
                        raw, tip, _ = mine(rpc("getblocktemplate", OPTIONS), b"\x51")
                        submit(rpc, raw)
                    for _ in range(200):
                        if a("getbestblockhash") == b("getbestblockhash") == tip:
                            break
                        time.sleep(.1)
                    else:
                        raise TimeoutError("two-peer propagation")
                    print("Both independent peers caught up", cycle+1)
                    for peer in (a,b):
                        for item in peer("getpeerinfo"):
                            peer("disconnectnode", item["addr"])
                    rpc.conn.close()
            a.conn.close()
            b.conn.close()


def scale(binary):
    # Spend a mature OP_TRUE coinbase on regtest. No mempool policy exemptions
    # are requested from Core, which verifies the complete assembled blocks.
    import struct
    from bitcoin_solo import digest, output
    with regtest(ROOT / "coins-v1", "BTC") as (ref, _), tempfile.TemporaryDirectory() as tmp:
        with daemon(binary, Path(tmp)) as node:
            core, rpc = Local(ref), Local(node)
            coins = []
            for _ in range(102):
                raw, _, coin = mine(rpc("getblocktemplate", OPTIONS), b"\x51")
                submit(rpc, raw)
                submit(core, raw)
                coins.append(coin)

            def tx(prev, value):
                return (struct.pack("<I", 2) + b"\x01" + bytes.fromhex(prev)[::-1]
                        + bytes(4) + b"\x00" + bytes.fromhex("ffffffff01")
                        + output(value, b"\x51") + bytes(4))

            prev = coins[0]
            ids = []
            for i in range(270):
                data = tx(prev, 5_000_000_000 - (i+1)*100)
                prev = rpc("sendrawtransaction", data.hex())
                ids.append(prev)
            high = rpc("sendrawtransaction", tx(coins[1], 4_999_950_000).hex())
            orphan = rpc("sendrawtransaction", tx(digest(b"orphan").hex(), 1000).hex())
            try:
                rpc("sendrawtransaction", tx(coins[1], 4_999_940_000).hex())
            except RuntimeError as err:
                assert err.args[0] == "sendrawtransaction"
            else:
                raise AssertionError("Mempool double spend")
            start = time.monotonic()
            t = rpc("getblocktemplate", OPTIONS)
            latency = time.monotonic() - start
            selected = t["transactions"]
            assert [v["txid"] for v in selected] == [high, *ids], len(selected)
            assert all(v["depends"] == [i] for i,v in enumerate(selected) if i >= 2)
            weight = sum(v["weight"] for v in selected)
            assert weight > 60_000 and t["coinbasevalue"] == 5_000_077_000
            raw, tip, _ = mine(t, b"\x51")
            submit(rpc, raw)
            submit(core, raw)
            assert rpc("getbestblockhash") == core("getbestblockhash") == tip
            assert orphan not in rpc("getrawmempool")
            print("Package verified", len(selected), "tx", weight, "WU, template ms", round(latency*1000, 3))
            core.conn.close()
            rpc.conn.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("cases", nargs="*", default=["faults", "fork", "peers", "scale"])
    args = parser.parse_args()
    if not __debug__:
        raise RuntimeError("Assertions required")
    for case in args.cases:
        {"fork": fork, "faults": faults, "peers": peers, "scale": scale}[case](args.binary)
