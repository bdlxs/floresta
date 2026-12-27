"""Compare the fees of dry-run mainnet templates with those of the blocks really mined.

Usage: mainnet_fees.py PORT COOKIE DATADIR [BLOCKS]
Reads the last template built before each block, and the block itself from the recent blocks.
"""
import json
import sys
import time
from functools import partial
from pathlib import Path

from check import RpcError, rpc
from mainnet_dry import check_template, compare


def reward(raw):
    """Sum of the coinbase outputs, and the number of transactions, of a serialized block."""
    def varint(at):
        size = {0xfd: 2, 0xfe: 4, 0xff: 8}.get(raw[at])
        if size is None:
            return raw[at], at + 1
        return int.from_bytes(raw[at + 1:at + 1 + size], "little"), at + 1 + size

    txs, at = varint(80)
    at += 4 + 2 * (raw[at + 4] == 0)
    inputs, at = varint(at)
    assert inputs == 1
    size, at = varint(at + 36)
    outputs, at = varint(at + size + 4)
    total = 0
    for _ in range(outputs):
        total += int.from_bytes(raw[at:at + 8], "little")
        size, at = varint(at + 8)
        at += size
    return total, txs


def main():
    node, datadir = partial(rpc, int(sys.argv[1]), Path(sys.argv[2])), Path(sys.argv[3])
    wanted = int(sys.argv[4]) if len(sys.argv) > 4 else 12
    try:
        node("submitblock", "00")
        raise SystemExit("submitblock must stay unavailable")
    except RpcError as e:
        assert e.args[0] == -32601, e.args
    rows, delays, last = [], [], None
    while len(rows) < wanted:
        try:
            begin = time.monotonic()
            t = node("getblocktemplate", {"rules": ["segwit"]})
            delays.append(time.monotonic() - begin)
            if t["height"] != node("getblockcount") + 1:
                continue  # A block arrived in between
            check_template(t, node)
            if last and t["previousblockhash"] != last["previousblockhash"]:
                height, tip = last["height"], node("getblockhash", last["height"])
                compare(last, node("getblockheader", tip, False))
                name = next(datadir.rglob(f"recent_blocks/{height}-{tip}"))
                total, txs = reward(name.read_bytes())
                subsidy = 50 * 10**8 >> height // 210_000
                ours = last["coinbasevalue"] - subsidy
                rows.append((ours, total - subsidy))
                print(json.dumps({
                    "height": height, "our_fees": ours, "real_fees": total - subsidy,
                    "our_txs": len(last["transactions"]), "real_txs": txs - 1,
                    "template_age_s": round(time.monotonic() - seen, 1),
                    "slowest_s": round(max(delays), 3)}), flush=True)
                delays.clear()
            last, seen = t, time.monotonic()
        except (OSError, RpcError) as e:
            print("retry:", type(e).__name__, *e.args[:1], flush=True)
        time.sleep(2)
    ours, real = map(sum, zip(*rows))
    print(f"OK {len(rows)} blocks, {ours / max(real, 1):.1%} of the fees")


if __name__ == "__main__":
    main()
