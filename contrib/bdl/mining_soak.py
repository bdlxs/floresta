"""Regtest endurance: random traffic, blocks from both sides, reorganizations and restarts.

After every step the template must be identical to the one of Core. Prints the seed to replay.
"""
import argparse
import os
import random
import tempfile
import time
from pathlib import Path

from autonomy import follow, wait
from bridge import bridge
from endurance import Local, mine
from mining_pool import RULES, STATUS, coins, publish, send, template
from native_test import ROOT, daemon, port, regtest

WINDOW = 100


def same(core, rpc):
    """Core caches its template for five seconds, so ask its mempool and its validation."""
    ours, model = template(rpc), core("getrawmempool", True)
    fees = {tx["txid"]: tx["fee"] for tx in ours["transactions"]}
    assert fees == {k: round(v["fees"]["base"] * 1e8) for k, v in model.items()}
    raw = mine(ours, bytes.fromhex("0014" + "11" * 20))[0]
    verdict = core("getblocktemplate", dict(RULES, mode="proposal", data=raw))
    assert verdict is None, verdict
    return ours


def settle(core, rpc, what):
    """Wait until both pools hold the same transactions, then compare the templates."""
    follow(core, rpc, what)

    def differ():
        return {t["txid"] for t in template(rpc)["transactions"]} ^ set(core("getrawmempool"))

    try:
        wait(lambda: rpc(STATUS)["ready"] and not differ(), what, 45)
    except TimeoutError:
        theirs = set(core("getrawmempool"))
        raise AssertionError(what, rpc(STATUS), [
            (txid, "missing" if txid in theirs else "extra") for txid in differ()][:6]) from None
    return same(core, rpc)


def step(rng, core, rpc, payout, script, count):
    tip = core("getblockcount")
    action = rng.choices(("pay", "chain", "replace", "ours", "theirs", "reorg"),
                         (6, 3, 3, 4, 2, 1))[0]
    ready = [c for c in coins(core, tip - 40, tip) if c["amount"] > .0001]
    if action in ("pay", "chain", "replace") and len(ready) < 5:
        action = "ours"
    if action == "pay":
        rng.shuffle(ready)
        for _ in range(min(rng.randint(1, 12), len(ready) // 3)):
            send(core, [ready.pop() for _ in range(rng.randint(1, 3))],
                 rng.randint(1_500, 9_000), rng.randint(1, 5))
    elif action == "chain":
        link = [rng.choice(ready)]
        for _ in range(rng.randint(2, 8)):
            raw, txid = send(core, link, rng.randint(1_000, 9_000), rng.randint(1, 2))
            out = core("decoderawtransaction", raw)["vout"][0]
            link = [{"txid": txid, "vout": 0, "amount": out["value"]}]
    elif action == "replace":
        coin = [rng.choice(ready)]
        send(core, coin, 1_000)
        settle(core, rpc, "before the replacement")
        send(core, coin, rng.randint(8_000, 20_000))
    elif action == "ours":
        publish(core, rpc, settle(core, rpc, "before our block"), script)
    elif action == "theirs":
        core("generatetoaddress", rng.randint(1, 2), payout)
    else:
        depth = rng.randint(1, 3)
        core("invalidateblock", core("getblockhash", tip - depth + 1))
        for _ in range(depth + 1):
            core("generateblock", core("getnewaddress"), [])
    settle(core, rpc, action)
    count[action] = count.get(action, 0) + 1


def run(florestad, utreexod, seconds, seed):
    print("Seed", seed, flush=True)
    rng, count = random.Random(seed), {}
    os.environ.update(FLORESTA_PROOF_COINS="2", FLORESTA_RECENT_BLOCKS=str(WINDOW))
    end, begin = time.monotonic() + seconds, time.monotonic()
    with regtest(ROOT / "coins-v1", "BTC") as (ref, p2p), \
            tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory() as side:
        core, listen = Local(ref), port()
        core("createwallet", "traffic")
        payout = core("getnewaddress", "", "bech32")
        script = bytes.fromhex(core("getaddressinfo", payout)["scriptPubKey"])
        core("generatetoaddress", 110, payout)
        for coin in coins(core, 1, 8):
            send(core, [coin], 50_000, 40)
        core("generatetoaddress", 1, payout)
        with bridge(utreexod, Path(side), p2p, listen):
            while time.monotonic() < end:
                with daemon(florestad, Path(tmp), (p2p, listen)) as node:
                    rpc = Local(node)
                    follow(core, rpc, "start")
                    wait(lambda: len(rpc("getpeerinfo")) == 2, "peers")
                    # Peers don't announce their old transactions to a new node
                    wait(lambda: rpc(STATUS)["ready"], "coins")
                    core("generatetoaddress", 1, payout)
                    settle(core, rpc, "restart")
                    count["restart"] = count.get("restart", 0) + 1
                    stop = min(end, time.monotonic() + max(25, seconds / 20))
                    while time.monotonic() < stop:
                        step(rng, core, rpc, payout, script, count)
                    memory = Path(f"/proc/{node.process.pid}/status").read_text()
                    rss = next(s for s in memory.splitlines() if s.startswith("VmRSS"))
                    print(f"{time.monotonic() - begin:.0f} s", count, rpc(STATUS)["invalid"],
                          "invalid,", rss.split(None, 1)[1], flush=True)
                    rpc.conn.close()
        core.conn.close()
    print("OK, every template identical to Core:", count)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("florestad", type=Path)
    parser.add_argument("utreexod", type=Path)
    parser.add_argument("--seconds", type=int, default=60)
    parser.add_argument("--seed", type=int, default=random.randrange(10**6))
    args = parser.parse_args()
    if not __debug__:
        raise RuntimeError("Assertions required")
    run(args.florestad, args.utreexod, args.seconds, args.seed)
