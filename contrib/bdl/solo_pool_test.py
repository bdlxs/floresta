"""Regtest: solo_pool.py on Floresta and Namecoin. Core and namecoind judge blocks and payouts."""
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


def figures(http, coin="BTC"):
    url = f"http://127.0.0.1:{http}/api/v1/miningboard/{coin}"
    return json.load(urllib.request.urlopen(url, timeout=5))


def run(florestad, utreexod):
    os.environ.update(FLORESTA_PROOF_COINS="2", FLORESTA_RECENT_BLOCKS=str(WINDOW))
    listen, stratum, http, behind = port(), port(), port(), port()
    with (regtest(ROOT / "coins-v1", "BTC") as (ref, p2p),
          tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory() as side,
          tempfile.TemporaryDirectory() as kept, regtest(ROOT / "coins-v1", "NMC") as (other, _)):
        def names(method, *params):  # A new connection each time: it closes idle ones
            return other.request(method, params)

        names("createwallet", "names")
        name, name_fee = (names("getnewaddress", "", "bech32") for _ in range(2))
        names("generatetoaddress", 101, name)
        core = Local(ref)
        core("createwallet", "pool")
        payout, miner, fee = (core("getnewaddress", "", "bech32") for _ in range(3))
        core("generatetoaddress", 130, payout)
        with bridge(utreexod, Path(side), p2p, listen), daemon(florestad, Path(tmp), (p2p, listen)) as node:
            rpc = Local(node)
            follow(core, rpc, "initial sync")
            command = [sys.executable, "-EBu", str(Path(__file__).with_name("solo_pool.py")), "--chain", "regtest",
                       "--rpc", str(node.port), "--cookie", str(node.cookie), "--fee-address", fee,
                       "--folder", kept, "--port", str(behind), "--door", "--http", str(http), "--public", "pool.test:1",
                       "--nmc-rpc", str(other.port), "--nmc-cookie", str(other.cookie), "--nmc-fee-address", name_fee]
            routes = Path(side, "routes.json")  # Miners come through the door, as on the real pool
            routes.write_text(json.dumps({"default": "BTC", "routes": {"BTC": {"SOLO": behind}}}))
            door = subprocess.Popen([sys.executable, "-EBu", str(Path(__file__).with_name("door.py")),
                                     str(routes), "--port", str(stratum)])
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

                # A miner of both chains, with the same work
                both = Miner("127.0.0.1", stratum, f"{miner}+{name}.both")
                share = both.share("00000001", 1 << 13)
                assert both.call("mining.submit", *share)["result"] is True
                wait(lambda: core("getblockcount") == 134, "Bitcoin block")
                follow(core, rpc, "our block")
                assert names("getblockcount") == 102, "Namecoin block"
                block = names("getblock", names("getbestblockhash"), 2)
                paid = {o["scriptPubKey"].get("address"): round(o["value"] * 1e8)
                        for o in block["tx"][0]["vout"] if o["value"]}
                total = sum(paid.values())
                assert paid == {name: total - total // 50, name_fee: total // 50}, paid
                stats = figures(http, "NMC")
                assert stats["pool"]["workers"] == 1 and stats["blocks"][0]["hash"] == names("getbestblockhash"), stats
                print("One share, two blocks: accepted by Core and by Namecoin, 98 % and 2 % on both")
                names("generatetoaddress", 1, name)
                begin, old = time.monotonic(), both.job[0]
                while both.job[0] == old or not both.job[8]:
                    both.read()
                print(f"New job {time.monotonic() - begin:.2f} s after a Namecoin block")
                while idle.job[0] == old or not idle.job[8]:
                    idle.read()

                # Blocks of others: nobody gets disconnected
                for _ in range(5):
                    begin = time.monotonic()
                    core("generatetoaddress", 1, payout)
                    old = idle.job[0]
                    while idle.job[0] == old or not idle.job[8]:
                        idle.read()
                    print(f"New job {time.monotonic() - begin:.2f} s after a block of someone else")
                stats = figures(http)
                assert stats["pool"]["workers"] == 3 and stats["pool"]["miners"] == 1, stats
                assert [b["height"] for b in stats["blocks"]] == [134, 133, 132, 131], stats
                assert len(list(Path(kept).glob("*.hex"))) == 4
                print("OK", json.dumps(stats["pool"]))
            finally:
                for process in (door, pool):
                    process.terminate()
                    process.wait(30)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("florestad", type=Path)
    parser.add_argument("utreexod", type=Path)
    args = parser.parse_args()
    run(args.florestad.resolve(), args.utreexod.resolve())
