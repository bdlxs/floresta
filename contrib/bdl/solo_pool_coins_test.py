"""Regtest: solo_pool.py on the official node of each coin, which judges its blocks and payouts."""
import argparse
import asyncio
import contextlib
import json
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

from miner_probe import Miner
from native_test import ROOT, port
from test_multi import prepare, regtest

UNITS = {"XEC": 100, "PPC": 10**6}


def figures(http, coin):
    url = f"http://127.0.0.1:{http}/api/v1/miningboard/{coin}"
    return json.load(urllib.request.urlopen(url, timeout=5))


def ready(http, coin):
    for _ in range(150):
        with contextlib.suppress(OSError):
            return figures(http, coin)
        time.sleep(.2)
    raise TimeoutError("pool")


def run(coin, scheme):
    root = ROOT / ("solo-v3/daemons" if coin == "PPC" else "coins-v1")
    with contextlib.ExitStack() as stack:
        node, p2p = stack.enter_context(regtest(root, coin))
        call = node.request
        if coin in ("BCH", "XEC"):
            # They only build templates with a peer
            peer, _ = stack.enter_context(regtest(ROOT / "coins-v1", coin))
            peer.request("addnode", [f"127.0.0.1:{p2p}", "onetry"])
            while not call("getconnectioncount", []):
                time.sleep(.1)
        miner, fee = asyncio.run(prepare(node))
        kept, stratum, http = stack.enter_context(tempfile.TemporaryDirectory()), port(), port()
        pool = subprocess.Popen([
            sys.executable, "-EBu", str(Path(__file__).with_name("solo_pool.py")), "--coin", coin, "--scheme", scheme, "--chain", "regtest",
            "--rpc", str(node.port), "--cookie", str(node.cookie), "--fee-address", fee,
            "--folder", kept, "--port", str(stratum), "--http", str(http)])
        try:
            ready(http, coin)
            worker = Miner("127.0.0.1", stratum, miner + ".rig")
            for height in (102, 103):
                share = worker.share("00000001", 0)
                answer = worker.call("mining.submit", *share)
                assert answer["result"] is True, answer
                assert call("getblockcount", []) == height
                block = call("getblock", [call("getbestblockhash", []), 2])
                outs = [(o["scriptPubKey"]["hex"], round(o["value"] * UNITS.get(coin, 10**8)))
                        for o in block["tx"][0]["vout"]]
                paid = dict(outs)
                mine, ours = (paid[asyncio.run(node.script(a)).hex()] for a in (miner, fee))
                assert ours > 0 and (mine + ours) // 50 == ours, outs
                while worker.job[0] == share[1] or not worker.job[8]:
                    worker.read()
            stats = figures(http, coin)
            assert [b["height"] for b in stats["blocks"]] == [103, 102], stats
            assert stats["blocks"][0]["hash"] == call("getbestblockhash", []), stats
            print("OK", coin, scheme, json.dumps(stats["network"]))
        finally:
            pool.terminate()
            pool.wait(40)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("coins", nargs="*", default=["DGB", "PPC", "BCH", "XEC"])
    parser.add_argument("--scheme", default="SOLO")
    args = parser.parse_args()
    for name in args.coins:
        run(name, args.scheme)
