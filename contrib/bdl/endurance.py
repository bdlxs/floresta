"""Generate and validate real regtest blocks from native templates, with a Core oracle."""
import argparse
import base64
import http.client
import json
import os
import statistics
import struct
import tempfile
import time
from pathlib import Path

from native_test import ROOT, daemon, regtest
from bitcoin_solo import compact, digest, output


class Local:
    def __init__(self, node):
        self.conn = http.client.HTTPConnection("127.0.0.1", node.port, timeout=45)
        self.headers = {"Content-Type": "application/json",
                        "Authorization": "Basic " + base64.b64encode(node.cookie.read_bytes().strip()).decode()}

    def __call__(self, method, *args):
        self.conn.request("POST", "/", json.dumps(dict(id=1, method=method, params=args)), self.headers)
        reply = json.load(self.conn.getresponse())
        if reply.get("error"):
            raise RuntimeError(method, reply["error"]["code"])
        return reply["result"]


def mine(t, script, tag=b"BDL3"):
    # No pool fee floor here. Regtest subsidy reaches zero before block 10,000.
    h = t["height"]
    data = h.to_bytes((h.bit_length() + 8) // 8, "little")
    prefix = bytes([80+h]) if h <= 16 else compact(len(data)) + data
    prefix += compact(len(tag)) + tag
    tx = struct.pack("<I", 2) + b"\x01" + bytes(32) + b"\xff" * 4 + compact(len(prefix)) + prefix
    tx += b"\xff" * 4 + b"\x02" + output(t["coinbasevalue"], script)
    tx += output(0, bytes.fromhex(t["default_witness_commitment"])) + bytes(4)
    txs = t["transactions"]
    level = [digest(tx)] + [bytes.fromhex(v["txid"])[::-1] for v in txs]
    while len(level) > 1:
        if len(level) % 2:
            level.append(level[-1])
        level = [digest(level[i]+level[i+1]) for i in range(0, len(level), 2)]
    header = struct.pack("<I", t["version"]) + bytes.fromhex(t["previousblockhash"])[::-1] + level[0]
    header += struct.pack("<II", t["curtime"], int(t["bits"], 16))
    for n in range(1000):
        hdr = header + struct.pack("<I", n)
        if int.from_bytes(digest(hdr), "little") <= int(t["target"], 16):
            break
    else:
        raise RuntimeError("no valid nonce")
    witness = tx[:4]+b"\x00\x01"+tx[4:-4]+b"\x01\x20"+bytes(32)+tx[-4:]
    raw = hdr + compact(len(txs)+1) + witness + b"".join(bytes.fromhex(v["data"]) for v in txs)
    return raw.hex(), digest(hdr)[::-1].hex(), digest(tx)[::-1].hex()


def spend(core, txid, address, amount):
    unsigned = core("createrawtransaction", [{"txid": txid, "vout": 0}], {address: amount})
    signed = core("signrawtransactionwithwallet", unsigned)
    assert signed["complete"]
    return signed["hex"]


def usage(proc):
    path = Path(f"/proc/{proc.pid}")
    rss = next(line for line in (path / "status").read_text().splitlines() if line.startswith("VmHWM"))
    ticks = sum(map(int, (path / "stat").read_text().split()[13:15]))
    return int(rss.split()[1]), ticks / os.sysconf("SC_CLK_TCK")


def run(binary, count):
    with regtest(ROOT / "coins-v1", "BTC") as (ref, _), tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp)
        core = Local(ref)
        core("createwallet", "oracle")
        addr = core("getnewaddress", "", "bech32")
        script = bytes.fromhex(core("validateaddress", addr)["scriptPubKey"])
        durations = {"getblocktemplate": [], "submitblock": []}
        peak = cpu = height = 0
        start = time.monotonic()
        tip = core("getbestblockhash")
        roots = None
        for stop in sorted({min(count, n) for n in (100, 550, 601, 2500, 7500, count)}):
            with daemon(binary, path) as node:
                rpc = Local(node)
                assert rpc("getbestblockhash") == tip
                if roots is not None:
                    assert rpc("getroots") == roots
                while height < stop:
                    if height == 600:
                        tx = spend(core, first, addr, 49.9999)
                        assert core("sendrawtransaction", tx) == rpc("sendrawtransaction", tx)
                    begin = time.monotonic()
                    t = rpc("getblocktemplate", {"rules": ["segwit"]})
                    durations["getblocktemplate"].append(time.monotonic() - begin)
                    assert t["height"] == height + 1 and t["previousblockhash"] == tip
                    if height == 600:
                        assert [i["fee"] for i in t["transactions"]] == [10000]
                    if height % 500 == 0:
                        model = core("getblocktemplate", {"rules": ["segwit"]})
                        for key in ("bits", "height", "target", "mintime", "coinbasevalue"):
                            assert model[key] == t[key], (height, key)
                    raw, tip, coinbase = mine(t, script)
                    if height == 0:
                        first = coinbase
                    begin = time.monotonic()
                    reply = rpc("submitblock", raw)
                    durations["submitblock"].append(time.monotonic() - begin)
                    assert reply is None, (height + 1, reply)
                    assert core("submitblock", raw) is None, height + 1
                    height += 1
                    if height % 500 == 0 or height == stop:
                        assert rpc("getbestblockhash") == core("getbestblockhash") == tip
                        print("height", height, "elapsed", round(time.monotonic()-start, 1),
                              "RSS peak KiB, CPU s", usage(node.process))
                roots = rpc("getroots")
                rss, seconds = usage(node.process)
                peak = max(peak, rss)
                cpu += seconds
                rpc.conn.close()
                if stop in (550, 2500):
                    node.process.kill()
                    node.process.wait(timeout=10)
        for method, samples in durations.items():
            print(method, "ms p50 p95 max", *(round(v*1000, 3) for v in (
                statistics.median(samples), sorted(samples)[int(.95*len(samples))], max(samples))))
        print("blocks", height, "peak KiB", peak, "CPU seconds", round(cpu, 2),
              "allocated bytes", sum(p.stat().st_blocks * 512 for p in path.rglob("*")),
              "elapsed", round(time.monotonic()-start, 2))
        core.conn.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--count", type=int, default=10000)
    args = parser.parse_args()
    if not __debug__ or args.count < 1:
        raise RuntimeError("Positive count and assertions required")
    run(args.binary, args.count)
