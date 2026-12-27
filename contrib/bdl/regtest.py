"""Run with python3 -EB from the repo. Only temporary regtest nodes are used."""
import asyncio
import http.client
import json
import os
import subprocess
import sys
import tempfile
import time
from functools import partial
from pathlib import Path

from check import RpcError, compare, rpc

ROOT = Path.home() / ".local/lib/bdl-multipool"
sys.path.insert(0, str(ROOT / "solo-v3/pool"))
from bitcoin_solo import digest, session
from chains import target_for
from test_bitcoin_solo import port
from test_multi import check, regtest


async def rolling(core):
    """Check a BIP310 six-field share against the installed server and Core."""
    miner = await core.call("getnewaddress")
    fee = await core.script(await core.call("getnewaddress"))
    server = await asyncio.start_server(
        lambda r, w: session(r, w, core, fee, 1), "127.0.0.1", 0
    )
    async with server:
        reader, writer = await asyncio.open_connection(*server.sockets[0].getsockname())

        async def read():
            return json.loads(await asyncio.wait_for(reader.readline(), 10))

        async def request(method, params):
            body = dict(id=1, method="mining." + method, params=params)
            writer.write(json.dumps(body).encode() + b"\n")
            await writer.drain()
            return await read()

        try:
            options = [["version-rolling"], {"version-rolling.mask": "1fffe000"}]
            config = (await request("configure", options))["result"]
            assert config["version-rolling"] and config["version-rolling.mask"] == "1fffe000"
            _, extra, size = (await request("subscribe", ["BDL-regtest"]))["result"]
            assert size == 4
            user = miner + ".rolling"
            assert (await request("authorize", [user, "x"]))["result"]
            assert (await read())["method"] == "mining.set_difficulty"
            job, prev, first, last, branch, version, bits, stamp, clean = (await read())["params"]
            assert clean
            root = digest(bytes.fromhex(first + extra + "00000000" + last))
            for sibling in branch:
                root = digest(root + bytes.fromhex(sibling))
            parent = b"".join(bytes.fromhex(prev[i:i+8])[::-1] for i in range(0, 64, 8))
            rolled = int(version, 16) ^ 0x2000
            prefix = rolled.to_bytes(4, "little") + parent + root
            prefix += bytes.fromhex(stamp)[::-1] + bytes.fromhex(bits)[::-1]
            nonce = next(n for n in range(500) if int.from_bytes(
                digest(prefix + n.to_bytes(4, "little")), "little") <= target_for(bits))
            share = [user, job, "00000000", stamp, f"{nonce:08x}"]
            assert (await request("submit", share + ["80000000"]))["error"]
            assert (await request("submit", share + [f"{rolled & 0x1fffe000:08x}"]))["result"]
            block = await core.call("getblockheader", await core.call("getbestblockhash"))
            assert block["version"] == rolled and block["nonce"] == nonce
            print("Stratum V1 version rolling verified")
        finally:
            writer.close()
            await writer.wait_closed()


def observer(binary, core, extended):
    with tempfile.TemporaryDirectory() as tmp:
        cookie = Path(tmp) / "cookie"
        number = port()
        call = partial(rpc, number, cookie)
        args = [binary, "--network", "regtest", "--data-dir", tmp,
                "--disable-dns-seeds", "--connect", "127.0.0.1:1",
                "--rpc-address", f"127.0.0.1:{number}", "--rpc-cookie-file", cookie,
                "--no-log-file", "--no-cfilters", "--disable-electrum",
                "--no-assume-utreexo", "--assume-valid", "0"]
        with subprocess.Popen(args, stdout=subprocess.DEVNULL) as proc:
            try:
                for _ in range(150):
                    if proc.poll() is not None:
                        raise RuntimeError("Floresta exited")
                    try:
                        info = call("getblockchaininfo")
                        break
                    except (OSError, RuntimeError):
                        time.sleep(.2)
                else:
                    raise TimeoutError("Floresta")
                print("Observer", info["chain"], info["blocks"], info["initialblockdownload"])
                assert info["chain"] == "regtest"
                assert call("getblockhash", 0) == core.request("getblockhash", [0])
                conn = http.client.HTTPConnection("127.0.0.1", number, timeout=5)
                conn.request("POST", "/", json.dumps(dict(id=1, method="getblockcount", params=[])))
                assert conn.getresponse().status == 401
                conn.close()
                if not extended:
                    for method in ["getblocktemplate", "submitblock"]:
                        try:
                            call(method)
                        except RpcError as exc:
                            assert exc.args == (-32601,)
                            continue
                        raise AssertionError(method)
                else:
                    assert call("getblocktemplate", {"rules": ["segwit"]})["height"] == 1
                if extended:
                    addr = core.request("getnewaddress", [])
                    expected = core.request("validateaddress", [addr])
                    actual = call("validateaddress", addr)
                    assert actual["isvalid"] and actual["scriptPubKey"] == expected["scriptPubKey"]
                    assert not call("validateaddress", "invalid")["isvalid"]
                    assert call("getrawmempool") == []
                    # A real signed transaction from a separate Core regtest.
                    # Presence here only demonstrates relay storage.
                    core.request("generatetoaddress", [101, addr])
                    txid = core.request("sendtoaddress", [core.request("getnewaddress", []), 0.1, "", "", False, True, None, "unset", None, 2])
                    raw = core.request("getrawtransaction", [txid])
                    assert call("sendrawtransaction", raw) == txid
                    assert call("getrawmempool", False, False) == [txid]
                    assert call("getblocktemplate", {"rules": ["segwit"]})["transactions"] == []
                    try:
                        call("getrawmempool", True)
                    except RpcError as exc:
                        assert exc.args == (-32602,)
                    else:
                        raise AssertionError("verbose")
                def ticks():
                    return sum(map(int, Path(f"/proc/{proc.pid}/stat").read_text().split()[13:15]))
                start = time.monotonic()
                before = ticks()
                time.sleep(5)
                print("Observer CPU % of one core",
                      100 * (ticks() - before) / os.sysconf("SC_CLK_TCK") / (time.monotonic() - start))
                stats = Path(f"/proc/{proc.pid}/status").read_text().splitlines()
                print([line for line in stats if line.startswith(("VmRSS:", "VmHWM:"))])
                print("allocated bytes", sum(p.stat().st_blocks * 512 for p in Path(tmp).rglob("*")))
            finally:
                proc.terminate()
                proc.wait(timeout=30)


def fork_test():
    with regtest(ROOT / "coins-v1", "BTC") as (core, _):
        call = partial(rpc, core.port, core.cookie)
        call("createwallet", "parent")
        addr = call("getnewaddress")
        call("generatetoaddress", 1, addr)
        height = call("getblockcount")
        tip = call("generatetoaddress", 1, addr)[0]
        block = bytearray.fromhex(call("getblock", tip, 0))
        block[-1] ^= 1  # Change coinbase locktime, preserving the mined header.
        with regtest(ROOT / "coins-v1", "BTC") as (other, peer_port):
            peer = partial(rpc, other.port, other.cookie)
            # Seed both nodes with a common history but leave their tips independent.
            for index in range(1, height + 1):
                raw = call("getblock", call("getblockhash", index), 0)
                assert peer("submitblock", raw) is None
            rejection = peer("submitblock", block.hex())
            assert rejection == "bad-txnmrklroot", rejection
            print("Invalid block rejected", rejection)
            peer("createwallet", "fork")
            new = peer("generatetoaddress", 2, peer("getnewaddress"))[-1]
            assert peer("getblockhash", height + 1) != tip
            try:
                compare(call, peer, "regtest")
            except SystemExit as exc:
                assert "Different BTC tips" in str(exc)
            else:
                raise AssertionError("Undetected fork")
            call("addnode", f"127.0.0.1:{peer_port}", "onetry")
            for _ in range(200):
                if call("getbestblockhash") == new:
                    break
                time.sleep(.1)
            assert call("getbestblockhash") == new
            assert call("getblockheader", tip)["confirmations"] == -1
            assert compare(call, peer, "regtest") == height + 2
            print("Core P2P reorg and monitor verified")
        asyncio.run(rolling(core))


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Assertions required")
    with regtest(ROOT / "coins-v1", "BTC") as (core, _):
        core.request("createwallet", ["isolation"])
        observer(sys.argv[1], core, "--baseline" not in sys.argv)
    fork_test()
    subprocess.run([sys.executable, "-EB", ROOT / "solo-v3/pool/test_bitcoin_solo.py"], check=True)
    asyncio.run(check(ROOT / "coins-v1", "BTC"))
