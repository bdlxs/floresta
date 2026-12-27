"""Compare dry-run mainnet templates with the blocks really mined. Nothing is ever submitted.

Usage: mainnet_dry.py PORT COOKIE [BLOCKS]
"""
import json
import sys
import time
from functools import partial
from hashlib import sha256
from pathlib import Path

from check import RpcError, rpc


def dsha(data):
    return sha256(sha256(data).digest()).digest()


def expected_target(bits):
    size, word = int(bits[:2], 16), int(bits[2:], 16)
    return "%064x" % (word << 8 * (size - 3))


def check_template(t, node):
    """What can be verified alone, without the code that built the template."""
    assert t["dryrun"] is True
    assert t["height"] == node("getblockcount") + 1
    assert t["target"] == expected_target(t["bits"])
    subsidy = 50 * 10**8 >> t["height"] // 210_000
    assert t["coinbasevalue"] == subsidy + sum(tx["fee"] for tx in t["transactions"])
    assert t["mintime"] <= t["curtime"] <= time.time() + 5
    if not t["transactions"]:
        root = bytes(32)
        assert t["default_witness_commitment"] == "6a24aa21a9ed" + dsha(root + bytes(32)).hex()


def compare(t, header):
    """The template must have allowed the header that was really mined on the same parent."""
    raw = bytes.fromhex(header)
    assert raw[4:36][::-1].hex() == t["previousblockhash"]
    stamp = int.from_bytes(raw[68:72], "little")
    assert raw[72:76][::-1].hex() == t["bits"], "Wrong difficulty"
    assert stamp >= t["mintime"], "Minimum time too high"
    assert int.from_bytes(dsha(raw), "little") <= int(t["target"], 16)


def main():
    node = partial(rpc, int(sys.argv[1]), Path(sys.argv[2]))
    wanted = int(sys.argv[3]) if len(sys.argv) > 3 else 6
    try:
        node("submitblock", "00")
        raise SystemExit("submitblock must stay unavailable")
    except RpcError as e:
        assert e.args[0] == -32601, e.args
    seen, slowest, last = 0, 0.0, None
    while seen < wanted:
        try:
            begin = time.monotonic()
            t = node("getblocktemplate", {"rules": ["segwit"]})
            slowest = max(slowest, time.monotonic() - begin)
            if last is None or t["previousblockhash"] != last["previousblockhash"]:
                check_template(t, node)
                if last is not None:
                    # Every block since the last template, so a quick pair isn't missed
                    tip = node("getblockhash", last["height"])
                    compare(last, node("getblockheader", tip, False))
                    seen += 1
                    print(json.dumps({"height": last["height"], "bits": last["bits"],
                                      "match": True, "slowest_s": round(slowest, 3)}), flush=True)
                last = t
        except (OSError, RpcError) as e:
            print("retry:", type(e).__name__, flush=True)
        time.sleep(3)
    print("OK", seen, "blocks")


if __name__ == "__main__":
    main()
