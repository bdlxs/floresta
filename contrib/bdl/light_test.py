"""Regtest: the pool on our light node, judged by the official node of each coin."""
import argparse
import asyncio
import contextlib
import http.client
import random
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from miner_probe import Miner
from native_test import ROOT
from solo_pool_coins_test import figures, ready
from test_multi import DAEMONS, prepare

from bitcoin_solo import Core, Job, digest
from chains import validate_template

ONLY = {"DGB": ["-algo=sha256d"], "XEC": ["-simplegbt=1", "-enablertt=0", "-enableminerfund=1"]}
SAME = ("height", "previousblockhash", "bits", "target", "coinbasevalue", "mintime")


def until(check, name, seconds=30):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        with contextlib.suppress(OSError, ValueError, http.client.HTTPException):
            if found := check():
                return found
        time.sleep(.1)
    raise TimeoutError(name)


def port():
    """Two free ports, away from those that the system gives to outgoing connections."""
    while True:
        first = random.randrange(20000, 30000, 2)
        with contextlib.suppress(OSError), socket.socket() as a, socket.socket() as b:
            a.bind(("127.0.0.1", first))
            b.bind(("127.0.0.1", first + 1))
            return first


@contextlib.contextmanager
def official(coin):
    """The node of the coin on a chain of its own, and its P2P port."""
    with tempfile.TemporaryDirectory() as folder:
        p2p = port()
        args = [ROOT / "coins-v1" / coin.lower() / DAEMONS[coin], "-regtest", "-listen=1", f"-bind=127.0.0.1:{p2p}",
                "-connect=0", "-dnsseed=0", "-dbcache=64", "-par=1", f"-datadir={folder}", f"-rpcport={p2p + 1}"]
        process = subprocess.Popen(args + ONLY.get(coin, []), stdout=subprocess.DEVNULL)
        try:
            node = Core(p2p + 1, Path(folder) / "regtest/.cookie", coin, "regtest")
            until(lambda: node.request("getblockhash", [0]), "official node")
            yield node, p2p
        finally:
            process.terminate()
            process.wait(30)


@contextlib.contextmanager
def light(binary, coin, folder, p2p, first):
    rpc = port()
    process = subprocess.Popen([binary, "--coin", coin, "--chain", "regtest", "--folder", folder, "--rpc", str(rpc),
                                "--start", first, "--peer", f"127.0.0.1:{p2p}"])
    try:
        yield Core(rpc, Path(folder) / ".cookie", coin, "regtest"), process
    finally:
        process.kill()
        process.wait(10)


def same_template(node, ours):
    """Our template is the official one without its transactions."""
    until(lambda: ours.request("getbestblockhash", []) == node.request("getbestblockhash", []), "follow")
    theirs, mine = (n.request("getblocktemplate", [{"rules": ["segwit"]}]) for n in (node, ours))
    assert not theirs["transactions"]
    for key in SAME:
        assert mine[key] == theirs[key], (key, mine[key], theirs[key])
    assert mine["version"] & 0xf00 == theirs["version"] & 0xf00
    assert mine.get("minerfund") == theirs.get("minerfund")
    validate_template(mine, node.symbol, "regtest")
    return mine


def solved(template, script, **change):
    job = Job(template | change, script, script, bytes(4))
    for nonce in range(5000):
        _, block, _ = job.candidate(bytes(4), template["curtime"], nonce, template["version"])
        if block:
            return block
    raise AssertionError("No solution")


def refusals(node, ours, script):
    """Nothing invalid leaves for the network."""
    template = same_template(node, ours)
    submit = lambda raw: ours.request("submitblock", [raw.hex()])
    good = solved(template, script)
    assert submit(solved(template, script, coinbasevalue=template["coinbasevalue"] + 1)) == "bad-cb-amount"
    if node.symbol == "XEC":
        assert submit(solved(template, script, required_outputs=[])) == "policy-bad-miner-fund"
    assert submit(solved(template, script, height=template["height"] + 1)) == "bad-cb-height"
    assert submit(good[:-1] + b"\1") == "bad-txnmrklroot"
    assert submit(good[:4] + bytes(32) + good[36:]) == "prev-blk-not-found"
    wrong = next(good[:76] + n.to_bytes(4, "little") + good[80:] for n in range(9**9)
                 if digest(good[:76] + n.to_bytes(4, "little"))[-1] >= 128)
    assert submit(wrong) == "proof of work"
    assert ours.request("getbestblockhash", []) == template["previousblockhash"]
    assert submit(good) is None and submit(good) == "duplicate"
    assert node.request("getbestblockhash", []) == digest(good[:80])[::-1].hex()


def run(binary, coin):
    with contextlib.ExitStack() as stack:
        node, p2p = stack.enter_context(official(coin))
        call = node.request
        if coin == "BCH":
            # The official node only builds templates with a peer
            peer, _ = stack.enter_context(official(coin))
            peer.request("addnode", [f"127.0.0.1:{p2p}", "onetry"])
            until(lambda: call("getconnectioncount", []), "peer")
        miner, fee = asyncio.run(prepare(node))
        folder, kept = (stack.enter_context(tempfile.TemporaryDirectory()) for _ in range(2))
        first = Path(kept) / "start.json"
        first.write_text('{"height": 0, "headers": ["%s"]}' % call("getblockheader", [call("getblockhash", [0]), False]))
        with light(binary, coin, folder, p2p, str(first)) as (ours, process):
            until(lambda: not ours.request("getblockchaininfo", [])["initialblockdownload"], "sync")
            script = asyncio.run(ours.script(miner))
            assert script == asyncio.run(node.script(miner))
            stratum, web = port(), port()
            pool = subprocess.Popen([
                sys.executable, "-EBu", str(Path(__file__).with_name("solo_pool.py")), "--coin", coin,
                "--chain", "regtest", "--rpc", str(ours.port), "--cookie", str(ours.cookie), "--fee-address", fee,
                "--folder", kept, "--port", str(stratum), "--http", str(web)])
            try:
                ready(web, coin)
                worker = Miner("127.0.0.1", stratum, miner + ".rig")
                for height in (102, 103):
                    share = worker.share("00000001", 0)
                    answer = worker.call("mining.submit", *share)
                    assert answer["result"] is True, answer
                    until(lambda: call("getblockcount", []) == height, "block")
                    outs = call("getblock", [call("getbestblockhash", []), 2])["tx"][0]["vout"]
                    paid = {o["scriptPubKey"]["hex"]: round(o["value"] * 10**8) for o in outs}
                    mine, share_ = (paid[asyncio.run(node.script(a)).hex()] for a in (miner, fee))
                    assert share_ > 0 and (mine + share_) // 50 == share_, outs
                    while worker.job[0] == share[1] or not worker.job[8]:
                        worker.read()
                until(lambda: [b["height"] for b in figures(web, coin)["blocks"]] == [103, 102], "figures")
            finally:
                pool.terminate()
                pool.wait(40)
            refusals(node, ours, script)
            print(coin, "pool blocks accepted, bad blocks refused", flush=True)
            # Rewards and difficulty at many heights, through every period of DigiByte
            extra = [10**6, "sha256d"] if coin == "DGB" else []
            for step in (1, 1, 40, 50, 90, 51, 1, 20, 80, 160):
                call("generatetoaddress", [step, miner, *extra])
                same_template(node, ours)
            # A longer branch replaces the last blocks
            old = call("getbestblockhash", [])
            call("invalidateblock", [call("getblockhash", [call("getblockcount", []) - 2])])
            call("generatetoaddress", [5, fee, *extra])
            assert same_template(node, ours)["previousblockhash"] != old
            print(coin, "same templates up to", call("getblockcount", []), "and after a reorganization", flush=True)
        # Without its saved headers it starts again, with a new cookie
        with light(binary, coin, folder, p2p, str(first)) as (ours, process):
            until(lambda: not ours.request("getblockchaininfo", [])["initialblockdownload"], "restart")
            same_template(node, ours)
            memory = next(line for line in Path(f"/proc/{process.pid}/status").read_text().splitlines() if "VmRSS" in line)
            call("stop", [])
            until(lambda: ours.request("getblockchaininfo", [])["initialblockdownload"], "no node left")
            with contextlib.suppress(ValueError):
                ours.request("getblocktemplate", [])
                raise AssertionError("A template without any node")
        print("OK", coin, memory.split(":")[1].strip(), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("coins", nargs="*", default=["BCH", "DGB", "XEC"])
    args = parser.parse_args()
    if not __debug__:
        raise RuntimeError("Assertions required")
    for name in args.coins:
        run(args.binary, name)
