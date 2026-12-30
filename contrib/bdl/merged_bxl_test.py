"""Regtest: BXL and Namecoin mined together. The BDLXS node and namecoind judge the blocks and payouts."""
import argparse
import json
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from miner_probe import Miner
from native_test import ROOT, regtest
from sharing_pool_test import port, wait
from solo_pool_test import figures
from solo_pool import Bxl


def run(binary):
    with (tempfile.TemporaryDirectory() as data, tempfile.TemporaryDirectory() as kept,
          regtest(ROOT / "coins-v1", "NMC") as (other, _)):
        rpc_port, stratum, web, behind = port(), port(), port(), port()
        node = Bxl(rpc_port, None, "BXL", "regtest")

        def rpc(method, *params):
            return node.request(method, params)

        def names(method, *params):
            return other.request(method, params)

        def wallet(*args):
            command = [binary, "wallet", *args, "--regtest", "--datadir", data]
            return subprocess.run(command, capture_output=True, text=True, check=True).stdout.strip()

        def paid_by_names():
            block = names("getblock", names("getbestblockhash"), 2)
            return {o["scriptPubKey"].get("address"): round(o["value"] * 1e8)
                    for o in block["tx"][0]["vout"] if o["value"]}

        def shared(paid, miner, house):
            total = sum(paid.values())
            assert total and paid == {miner: total - total // 50, house: total // 50}, paid

        def fresh(miner, old):
            while miner.job[0] == old or not miner.job[8]:
                miner.read()

        def mine(miner):
            """Finds one BXL block and returns its hash. A newer job may arrive while the share is made."""
            height = rpc("getblockcount") + 1
            for _ in range(5):
                share = miner.share("00000001", 1 << 13)
                answer = miner.call("mining.submit", *share)
                if answer["result"]:
                    break
                assert answer["error"][0] == 21, answer
            assert answer["result"] is True, answer
            assert rpc("getblockcount") == height
            outputs = rpc("getblock", str(height))["txs"][0]["outputs"]
            shared({o["address"]: o["value"] for o in outputs if o["value"]}, mine_bxl, house)
            for each in miners:
                fresh(each, share[1])
            return share

        wallet("new")
        house, mine_bxl = wallet("address"), wallet("address")
        names("createwallet", "names")
        mine_nmc, house_nmc = (names("getnewaddress", "", "bech32") for _ in range(2))
        names("generatetoaddress", 101, mine_nmc)
        routes = Path(kept, "routes.json")  # Miners come through the door, as on the real pool
        routes.write_text(json.dumps({"default": "BXL", "routes": {"BXL": {"SOLO": 1, "NMC": behind}}}))
        here = Path(__file__).parent
        started = [
            subprocess.Popen([binary, "--node", "--regtest", "--datadir", data,
                              "--rpc-listen", f"127.0.0.1:{rpc_port}"], stderr=subprocess.DEVNULL),
            subprocess.Popen([sys.executable, "-EBu", str(here / "door.py"), str(routes), "--port", str(stratum)])]
        try:
            wait(lambda: rpc("getblockcount") == 0, "node")
            rpc("generate", 3, house)
            started.append(subprocess.Popen([
                sys.executable, "-EBu", str(here / "solo_pool.py"), "--coin", "BXL", "--chain", "regtest",
                "--rpc", str(rpc_port), "--fee-address", house, "--folder", kept, "--port", str(behind),
                "--http", str(web), "--door", "--nmc-rpc", str(other.port), "--nmc-cookie", str(other.cookie),
                "--nmc-fee-address", house_nmc]))
            wait(lambda: figures(web, "BXL") and figures(web, "NMC"), "pool")
            choice = "c=BXL,m=NMC"
            both = Miner("127.0.0.1", stratum, f"{mine_bxl}+{mine_nmc}.both", choice)
            alone = Miner("127.0.0.1", stratum, f"{mine_bxl}.alone", choice)
            miners = [both, alone]

            for count in range(1, 4):
                mine(both)
                assert names("getblockcount") == 101 + count
                shared(paid_by_names(), mine_nmc, house_nmc)
            print("3 shares, 6 blocks: accepted by BDLXS and by Namecoin, 98 % and 2 % on both")
            mine(alone)
            assert names("getblockcount") == 104
            print("Without a Namecoin address: BXL alone")

            time.sleep(1)
            both.call("mining.ping")  # Reads the jobs already sent
            old = both.job[0]
            names("generatetoaddress", 1, mine_nmc)
            fresh(both, old)
            mine(both)
            assert names("getblockcount") == 106
            print("New job after a Namecoin block of someone else, and it is good on both chains")

            stats = figures(web, "BXL"), figures(web, "NMC")
            assert [s["pool"]["blocks_found"] for s in stats] == [5, 4], stats
            assert [s["pool"]["workers"] for s in stats] == [2, 1], stats
            assert stats[0]["blocks"][0]["hash"] == rpc("getbestblockhash"), stats
            assert stats[1]["blocks"][0]["hash"] == names("getbestblockhash"), stats

            for bad in (f"{mine_bxl}+{mine_bxl}", f"{mine_nmc}+{mine_nmc}", f"{mine_bxl}+{mine_nmc}+{mine_nmc}"):
                try:
                    Miner("127.0.0.1", stratum, bad, choice)
                except AssertionError:
                    continue
                raise ValueError("wrong addresses accepted")
            print("Wrong addresses refused")

            names("stop")
            mine(both)
            print("OK, and BXL goes on when Namecoin stops")
        finally:
            for process in started[::-1]:
                process.terminate()
                process.wait(40)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    run(parser.parse_args().binary.resolve())
