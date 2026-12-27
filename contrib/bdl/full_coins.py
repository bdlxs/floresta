"""Regtest: a node that keeps every coin, imported once from Core, and has no Utreexo peer.

Random traffic, blocks from both sides, reorganizations, clean restarts and kills. The set of
coins must keep the hash that Core computes for its own.
"""
import argparse
import os
import random
import re
import signal
import subprocess
import tempfile
import time
from pathlib import Path

from autonomy import follow, wait
from endurance import Local
from mining_pool import coins, send, template
from mining_soak import settle, step
from native_test import ROOT, daemon, port, regtest

WINDOW = 12


def imported(core, path):
    """Environment of the first start. A wrong hash must be refused."""
    dump = core("dumptxoutset", str(path / "utxo.dat"), "latest")
    env = {"FLORESTA_COIN_SNAPSHOT": dump["path"], "FLORESTA_COIN_HASH": dump["txoutset_hash"],
           "FLORESTA_COIN_HEIGHT": str(dump["base_height"])}
    print(f"Snapshot of {dump['coins_written']} coins at {dump['base_height']}")
    return env


def refuses(florestad, env, change):
    with tempfile.TemporaryDirectory() as tmp:
        done = subprocess.run(
            [florestad, "--network", "regtest", "--data-dir", tmp, "--disable-dns-seeds",
             "--rpc-address", f"127.0.0.1:{port()}", "--no-cfilters", "--disable-electrum",
             "--no-log-file"], env={**os.environ, **env, **change}, capture_output=True, text=True,
            timeout=30)
        assert done.returncode, done.stdout[-500:]


def check_set(florestad, path, core):
    """Restart with the hash of the whole set logged, and compare it with Core."""
    model = core("gettxoutsetinfo", "hash_serialized_3")
    env = {**os.environ, "FLORESTA_COIN_CHECK": "1"}
    args = [florestad, "--network", "regtest", "--data-dir", path, "--disable-dns-seeds",
            "--connect", "127.0.0.1:1", "--rpc-address", f"127.0.0.1:{port()}", "--no-cfilters",
            "--disable-electrum", "--no-log-file", "--no-assume-utreexo", "--assume-valid", "0"]
    with subprocess.Popen(args, env=env, stdout=subprocess.PIPE, text=True) as proc:
        for line in proc.stdout:
            if found := re.search(r"Coin set at (\d+) (\w+): (\d+) coins, hash (\w+)", line):
                break
        proc.send_signal(signal.SIGKILL)
    height, block, count, digest = found.groups()
    assert (int(height), block) == (model["height"], model["bestblock"]), (found[0], model)
    assert int(count) == model["txouts"] and digest == model["hash_serialized_3"], (found[0], model)
    return count


def run(florestad, seconds, seed):
    print("Seed", seed, flush=True)
    rng, count, begin = random.Random(seed), {}, time.monotonic()
    os.environ.update(FLORESTA_RECENT_BLOCKS=str(WINDOW))
    with regtest(ROOT / "coins-v1", "BTC") as (ref, p2p), tempfile.TemporaryDirectory() as tmp, \
            tempfile.TemporaryDirectory() as side:
        core, path = Local(ref), Path(tmp)
        core("createwallet", "traffic")
        payout = core("getnewaddress", "", "bech32")
        script = bytes.fromhex(core("getaddressinfo", payout)["scriptPubKey"])
        core("generatetoaddress", 130, payout)
        # Every kind of output that a snapshot compresses
        kinds = [core("getnewaddress", "", k) for k in ("legacy", "p2sh-segwit", "bech32", "bech32m")]
        core("sendmany", "", {k: 1 for k in kinds}, 1, "", [], True, None, "unset", 5)
        for coin in coins(core, 1, 8):
            send(core, [coin], 50_000, 40)
        core("generatetoaddress", 1, payout)
        env = imported(core, Path(side))
        refuses(florestad, env, {"FLORESTA_COIN_HASH": "11" * 32})
        os.environ.update(env)
        # Blocks to validate alone after the import, more than two windows
        core("generatetoaddress", 40, payout)
        starts, end = 0, begin + seconds
        while time.monotonic() < end or starts < 3:
            with daemon(florestad, path, p2p) as node:
                rpc = Local(node)
                for name in env:
                    os.environ.pop(name, None)
                follow(core, rpc, "start")
                assert not [p for p in rpc("getpeerinfo") if "utreexo" in str(p).lower()]
                if not starts:
                    # Enough mature coins for every kind of traffic
                    for coin in coins(core, 31, 45):
                        send(core, [coin], 50_000, 12)
                    settle(core, rpc, "spread")
                    core("generatetoaddress", 1, payout)
                    follow(core, rpc, "spread block")
                    # Coins older than the window can be mined now
                    send(core, coins(core, 1, 30)[:1], 5_000)
                    wait(lambda: len(template(rpc)["transactions"]) == 1, "old coin", 45)
                core("generatetoaddress", 1, payout)
                settle(core, rpc, "restart")
                starts += 1
                stop = time.monotonic() + max(12, seconds / 20)
                while time.monotonic() < stop:
                    step(rng, core, rpc, payout, script, count)
                rpc.conn.close()
                if starts % 2:
                    node.process.send_signal(signal.SIGKILL)
                    node.process.wait()
            size = check_set(florestad, path, core)
            print(f"{time.monotonic() - begin:.0f} s", count, "same", size, "coins as Core after",
                  "a kill" if starts % 2 else "a clean stop", flush=True)
        core.conn.close()
    print("OK, no Utreexo peer, same coins and templates as Core:", count)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("florestad", type=Path)
    parser.add_argument("--seconds", type=int, default=60)
    parser.add_argument("--seed", type=int, default=random.randrange(10**6))
    args = parser.parse_args()
    if not __debug__:
        raise RuntimeError("Assertions required")
    run(args.florestad, args.seconds, args.seed)
