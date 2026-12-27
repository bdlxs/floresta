"""Regtest: btc_pool.py on Floresta, with Core as the judge of its blocks and payouts."""
import argparse
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

from autonomy import follow, wait
from bridge import bridge
from endurance import Local
from miner_probe import Miner
from mining_pool import WINDOW
from native_test import ROOT, daemon, port, regtest


def figures(http):
    url = f"http://127.0.0.1:{http}/api/v1/miningboard/BTC"
    return json.load(urllib.request.urlopen(url, timeout=5))


def run(florestad, utreexod):
    os.environ.update(FLORESTA_PROOF_COINS="2", FLORESTA_RECENT_BLOCKS=str(WINDOW))
    listen, stratum, http = port(), port(), port()
    with (regtest(ROOT / "coins-v1", "BTC") as (ref, p2p),
          tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory() as side,
          tempfile.TemporaryDirectory() as kept):
        core = Local(ref)
        core("createwallet", "pool")
        payout, miner, fee = (core("getnewaddress", "", "bech32") for _ in range(3))
        core("generatetoaddress", 130, payout)
        with bridge(utreexod, Path(side), p2p, listen), daemon(florestad, Path(tmp), (p2p, listen)) as node:
            rpc = Local(node)
            follow(core, rpc, "initial sync")
            command = [sys.executable, "-EBu", str(Path(__file__).with_name("btc_pool.py")), "--chain", "regtest",
                       "--rpc", str(node.port), "--cookie", str(node.cookie), "--fee-address", fee,
                       "--folder", kept, "--port", str(stratum), "--http", str(http), "--public", "pool.test:1"]
            pool = subprocess.Popen(command)
            try:
                def ready():
                    try:
                        return figures(http)["network"]["height"] == 130
                    except OSError:
                        return False
                wait(ready, "pool ready")
                worker = Miner("127.0.0.1", stratum, miner + ".one")
                idle = Miner("127.0.0.1", stratum, miner + ".two")
                for n in range(3):
                    height, old = 131 + n, idle.job[0]
                    share = worker.share("00000001", 1 << 13)
                    assert worker.call("mining.submit", *share)["result"] is True
                    begin = time.monotonic()
                    while idle.job[0] == old or not idle.job[8]:
                        idle.read()
                    late = time.monotonic() - begin
                    wait(lambda: core("getblockcount") == height, f"block {height} on Core")
                    follow(core, rpc, "our block")
                    block = core("getblock", core("getbestblockhash"), 2)
                    paid = {o["scriptPubKey"].get("address"): round(o["value"] * 1e8)
                            for o in block["tx"][0]["vout"] if o["value"]}
                    total = sum(paid.values())
                    assert paid == {miner: total - total // 50, fee: total // 50}, paid
                    print(f"Block {height}: Core accepts it, 98 % and 2 %, next job after {late * 1e3:.0f} ms")
                    while worker.job[0] == share[1] or not worker.job[8]:
                        worker.read()
                    assert worker.call("mining.submit", *share)["error"][0] == 21

                # Blocks of others: nobody gets disconnected
                for _ in range(5):
                    begin = time.monotonic()
                    core("generatetoaddress", 1, payout)
                    old = idle.job[0]
                    while idle.job[0] == old or not idle.job[8]:
                        idle.read()
                    print(f"New job {time.monotonic() - begin:.2f} s after a block of someone else")
                stats = figures(http)
                assert stats["pool"]["workers"] == 2 and stats["pool"]["miners"] == 1, stats
                assert [b["height"] for b in stats["blocks"]] == [133, 132, 131], stats
                assert len(list(Path(kept).glob("*.hex"))) == 3
                print("OK", json.dumps(stats["pool"]))
            finally:
                pool.terminate()
                pool.wait(30)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("florestad", type=Path)
    parser.add_argument("utreexod", type=Path)
    args = parser.parse_args()
    run(args.florestad.resolve(), args.utreexod.resolve())
