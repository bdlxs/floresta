"""Read-only state of a signet trial node: sync, peers and local proof coverage."""
import argparse
from functools import partial
from pathlib import Path

from check import rpc


def ratio(part, whole):
    return f"{part}/{whole}" + (f" ({100 * part / whole:.1f} %)" if whole else "")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cookie", type=Path)
    parser.add_argument("--port", type=int, default=38432)
    args = parser.parse_args()
    node = partial(rpc, args.port, args.cookie)
    info = node("getblockchaininfo")
    if info["chain"] != "signet":
        raise SystemExit("Expected a signet node")
    s = node("getutreexoproofstatus")
    print("height", ratio(info["blocks"], info["headers"]), info["bestblockhash"])
    print("peers", node("getconnectioncount"), "initial sync", info["initialblockdownload"])
    print("coins", ratio(s["coins"], s["limit"]), "oldest", s["oldest_coin_height"], "synced", s["synced"])
    print("blocks", s["blocks"], "empty", s["empty_blocks"],
          "fully provable", ratio(s["provable_blocks"], s["blocks"] - s["empty_blocks"]),
          "connected locally", s["local_blocks"])
    print("transactions", ratio(s["provable_txs"], s["txs"]))
    print("inputs", ratio(s["provable_inputs"], s["inputs"]))
    print("selection", ratio(s["shadow_selected"], s["shadow_txs"]))
    if s["failures"]:
        raise SystemExit(f"{s['failures']} local proof failures")


if __name__ == "__main__":
    main()
