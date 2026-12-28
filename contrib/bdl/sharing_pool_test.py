"""Regtest: PPLNS and PROP on BXL. The BDLXS node judges the blocks, and the pool restarts in the middle."""
import argparse
import http.client
import json
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

from miner_probe import Miner

COIN = 10**8


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def wait(check, what):
    for _ in range(150):
        try:
            if result := check():
                return result
        except OSError:
            pass
        time.sleep(.1)
    raise TimeoutError(what)


def run(binary, scheme):
    with tempfile.TemporaryDirectory() as data, tempfile.TemporaryDirectory() as kept:
        rpc_port, stratum, web, behind = port(), port(), port(), port()
        routes = Path(kept, "routes.json")  # Miners come through the door, as on the real pool
        routes.write_text(json.dumps({"default": "BXL", "routes": {"BXL": {"SOLO": 1, scheme: behind}}}))
        password = f"c=BXL,m={scheme}"

        def rpc(method, *params):
            conn = http.client.HTTPConnection("127.0.0.1", rpc_port, timeout=10)
            conn.request("POST", "/", json.dumps(dict(id=1, method=method, params=params)))
            reply = json.load(conn.getresponse())
            conn.close()
            assert not reply.get("error"), reply
            return reply["result"]

        def figures(path):
            return json.load(urllib.request.urlopen(f"http://127.0.0.1:{web}/api/v1/{path}", timeout=5))

        def wallet(*args):
            command = [binary, "wallet", *args, "--regtest", "--datadir", data]
            return subprocess.run(command, capture_output=True, text=True, check=True).stdout.strip()

        def start():
            pool = subprocess.Popen([
                sys.executable, "-EBu", str(Path(__file__).with_name("solo_pool.py")), "--coin", "BXL",
                "--scheme", scheme, "--chain", "regtest", "--rpc", str(rpc_port), "--fee-address", house,
                "--folder", kept, "--port", str(behind), "--http", str(web), "--door"])
            wait(lambda: figures("miningboard/BXL"), "pool")
            return pool

        def mine(miner):
            """Finds one block, and returns what it pays."""
            height = rpc("getblockcount") + 1
            for _ in range(5):
                answer = miner.call("mining.submit", *miner.share("00000001", 1 << 13))
                if answer["result"]:
                    break
                assert answer["error"][0] == 21, answer  # A newer job has just been sent
            assert answer["result"] is True, answer
            assert rpc("getblockcount") == height
            for other in miners:
                old = other.job[0]
                while other.job[0] == old or not other.job[8]:
                    other.read()
            outputs = rpc("getblock", str(height))["txs"][0]["outputs"]
            return {names[o["address"]]: o["value"] for o in outputs if o["value"]}

        wallet("new")
        house, *addresses = (wallet("address") for _ in range(4))
        names = dict(zip([house, *addresses], ["house", "a", "b", "c"]))
        node = subprocess.Popen([binary, "--node", "--regtest", "--datadir", data,
                                 "--rpc-listen", f"127.0.0.1:{rpc_port}"], stderr=subprocess.DEVNULL)
        door = subprocess.Popen([sys.executable, "-EBu", str(Path(__file__).with_name("door.py")),
                                 str(routes), "--port", str(stratum)])
        pool = None
        try:
            wait(lambda: rpc("getblockcount") == 0, "node")
            rpc("generate", 3, house)
            pool = start()
            miners = [Miner("127.0.0.1", stratum, address + ".rig", password) for address in addresses]
            a, b, c = miners
            pot = 49 * COIN
            seen = [mine(miner) for miner in (a, a, a, b, c, b)]
            assert all(paid["house"] == COIN and sum(paid.values()) == 50 * COIN for paid in seen), seen
            shares = [{name: round(value / pot, 3) for name, value in paid.items() if name != "house"} for paid in seen]
            print(scheme, shares)
            assert shares[0] == shares[1] == shares[2] == {"a": 1}
            # On regtest every share is a block. It counts from the next template on: PROP then has one
            # share to pay, and PPLNS the last two
            expected = [{"a": 1}, {"b": 1}, {"c": 1}] if scheme == "PROP" else [
                {"a": 1}, {"a": .5, "b": .5}, {"b": .5, "c": .5}]
            assert shares[3:] == expected, shares
            stats = figures("miningboard/BXL")
            assert stats["pool"]["payout_scheme"] == scheme and stats["pool"]["blocks_found"] == 6, stats
            wait(lambda: all(figures("shares/" + x)["payments"][0]["confirmations"] for x in addresses), "payments")
            for name, address in zip("abc", addresses):
                part, got = figures("shares/" + address), [paid[name] for paid in seen if name in paid][::-1]
                assert [round(p["amount"] * COIN) for p in part["payments"]] == got, (part, got)
                assert (part["paid"], round(part["growing"] * COIN)) == (0, sum(got)), part
                assert {p["state"] for p in part["payments"]} == {"growing"} and part["workers"] == 1, part
                assert part["hashrate"] > 0 and part["count"] == len(got), part
            assert figures("shares/" + addresses[0].upper())["count"] == 3 + (scheme == "PPLNS") + 1
            before = [figures("shares/" + address)["share"] for address in addresses]
            assert abs(sum(before) - 1) < 1e-9, before
            pool.terminate()
            assert pool.wait(40) == 0
            pool = start()
            assert [figures("shares/" + address)["share"] for address in addresses] == before
            try:
                figures("shares/" + house)
                raise AssertionError("unknown address")
            except urllib.error.HTTPError as e:
                assert e.code == 404
            kept_payments = figures("shares/" + addresses[1])["payments"]
            assert [p["amount"] for p in kept_payments] == [seen_b / COIN for seen_b in (
                paid["b"] for paid in seen[::-1] if "b" in paid)], kept_payments
            miners = [Miner("127.0.0.1", stratum, addresses[0] + ".rig", password)]
            paid = mine(miners[0])
            assert all(abs(paid.get(name, 0) / pot - part) < 1e-6 for name, part in zip("abc", before)), (paid, before)
            rpc("generate", 100, house)
            done = wait(lambda: (p := figures("shares/" + addresses[1])) and not p["growing"] and p, "maturity")
            assert done["paid"] > 0 and {p["state"] for p in done["payments"]} == {"paid"}, done
            print("OK", scheme, "payments accepted by the node, same shares after a restart", before)
        finally:
            for process in (door, pool, node):
                if process:
                    process.terminate()
                    process.wait(40)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    for name in ("PPLNS", "PROP"):
        run(parser.parse_args().binary.resolve(), name)
