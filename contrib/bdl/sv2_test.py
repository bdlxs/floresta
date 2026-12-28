"""Regtest: Stratum V2 and TLS through the door, on the shared pool and on the node's solo pool.

sv2_test.py NODE_BINARY BDL_SV2 TEST_MINER. Every share is a block there: the node judges the work.
"""
import http.client
import json
import re
import socket
import ssl
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import miner_probe
from miner_probe import Miner
from sharing_pool_test import port, wait

HERE = Path(__file__).parent


def main(node_binary, gateway, miner):
    with tempfile.TemporaryDirectory() as folder:
        data, routes = Path(folder, "node"), Path(folder, "routes.json")
        rpc_port, solo, relay, shared, web, front, v2 = (port() for _ in range(7))
        cert, key = (str(Path(folder, name)) for name in ("cert.pem", "key.pem"))
        subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-days",
                        "2", "-subj", "/CN=pool.test", "-addext", "subjectAltName=DNS:pool.test", "-out", cert, "-keyout", key],
                       check=True, capture_output=True)
        routes.write_text(json.dumps({"default": "BXL", "routes": {"BXL": {"SOLO": relay, "PPLNS": shared}},
                                      "sv2": v2, "tls": {"cert": cert, "key": key}}))

        def rpc(method, *params):
            conn = http.client.HTTPConnection("127.0.0.1", rpc_port, timeout=10)
            conn.request("POST", "/", json.dumps(dict(id=1, method=method, params=params)))
            reply = json.load(conn.getresponse())
            conn.close()
            assert not reply.get("error"), reply
            return reply["result"]

        def wallet(*args):
            return subprocess.run([node_binary, "wallet", *args, "--regtest", "--datadir", data], capture_output=True,
                                  text=True, check=True).stdout.strip()

        def mine(kind, user, count=4, to=front, known=None):
            return subprocess.run([miner, f"127.0.0.1:{to}", known or public, kind, user, str(count)],
                                  capture_output=True, text=True, timeout=60)

        def follow():
            """On regtest blocks come faster than the pool asks for them."""
            conn = http.client.HTTPConnection("127.0.0.1", web, timeout=5)
            conn.request("GET", "/api/v1/miningboard/BXL")
            return json.load(conn.getresponse())["network"]["height"] == rpc("getblockcount")

        wallet("new")
        house, me = wallet("address"), wallet("address")
        log = Path(folder, "sv2.log")
        python = [sys.executable, "-EBu"]
        started = [subprocess.Popen(command, stdout=out, stderr=subprocess.STDOUT) for command, out in (
            ([node_binary, "--node", "--regtest", "--datadir", data, "--rpc-listen", f"127.0.0.1:{rpc_port}",
              "--stratum", f"127.0.0.1:{solo}", "--stratum-relay", f"127.0.0.1:{relay}"], subprocess.DEVNULL),
            ([*python, HERE / "door.py", routes, "--port", str(front)], None),
            ([gateway, Path(folder, "sv2.key"), "--listen", f"127.0.0.1:{v2}", "--pool", f"127.0.0.1:{front}"], log.open("w")))]
        try:
            wait(lambda: rpc("getblockcount") == 0, "node")
            rpc("generate", 3, house)
            started.append(subprocess.Popen([
                *python, HERE / "solo_pool.py", "--coin", "BXL", "--scheme", "PPLNS", "--chain", "regtest", "--rpc", str(rpc_port),
                "--fee-address", house, "--folder", Path(folder, "pool"), "--port", str(shared), "--http", str(web), "--door"]))
            wait(lambda: (c := http.client.HTTPConnection("127.0.0.1", web)).request("GET", "/") or c.getresponse(), "pool")
            public = wait(lambda: re.search(r"key (\w+)", log.read_text()), "key")[1]
            for mode in ("SOLO", "PPLNS"):
                for kind in ("standard", "extended"):
                    wait(follow, "shared pool")
                    height = rpc("getblockcount")
                    done = mine(kind, f"{me}.rig/c=BXL,m={mode}")
                    assert done.returncode == 0, done
                    found = [rpc("getblock", str(h)) for h in range(height + 1, rpc("getblockcount") + 1)]
                    assert len(found) >= 4, found
                    paid = {b["txs"][0]["outputs"][0]["address"] for b in found}
                    assert paid == {me}, paid
                    print(mode, done.stdout.strip(), "-", len(found), "blocks accepted by the node, paid to the miner")
            other = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72"
            assert "another key" in mine("standard", me, known=other).stderr
            for user in ("nobody.rig/c=BXL", me + ".rig/c=DOGE"):
                refused = mine("extended", user)
                assert refused.returncode == 3 and "unknown-user" in refused.stdout, refused
            print("Wrong key, wrong address and closed coin are refused")

            # Stratum V1 over TLS, with a certificate that the miner checks
            context, plain = ssl.create_default_context(cafile=cert), socket.create_connection

            def secure(*args):
                return context.wrap_socket(plain(*args), server_hostname="pool.test")

            for name, connect in (("V1 over TLS", secure), ("V1", plain)):
                for password in ("c=BXL", "c=BXL,m=PPLNS"):
                    wait(follow, "shared pool")
                    miner_probe.socket.create_connection = connect
                    try:
                        client = Miner("127.0.0.1", front, me + ".rig", password)
                    finally:
                        miner_probe.socket.create_connection = plain
                    height = rpc("getblockcount")
                    tip = bytes.fromhex(rpc("getblock", str(height))["hash"])[::-1]
                    # The solo pool may not know yet the blocks that the other one has just found
                    while b"".join(bytes.fromhex(client.job[1])[i:i + 4][::-1] for i in range(0, 32, 4)) != tip:
                        client.read()
                    answer = client.call("mining.submit", *client.share("00000000", 1 << 13))
                    assert answer["result"] is True, answer
                    wait(lambda: rpc("getblockcount") == height + 1, "block")
                    assert rpc("getblock", str(height + 1))["txs"][0]["outputs"][0]["address"] == me
                    client.file.close()
                    print(name, password, "block accepted by the node, paid to the miner")
            assert all(p.poll() is None for p in started)
            print("OK")
        finally:
            for process in reversed(started):
                process.terminate()
                process.wait(40)


if __name__ == "__main__":
    main(*(str(Path(a).resolve()) for a in sys.argv[1:4]))
