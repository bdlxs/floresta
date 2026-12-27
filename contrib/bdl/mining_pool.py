"""Regtest: templates filled from the P2P network, blocks published to it, Core as the judge.

Floresta gets transactions, blocks and proofs from its peers alone. Core checks every block.
"""
import argparse
import os
import statistics
import tempfile
import time
from pathlib import Path

from autonomy import follow, wait
from bridge import bridge
from endurance import Local, mine
from native_test import ROOT, daemon, port, regtest
from bitcoin_solo import digest

WINDOW = 60
STATUS = "gettxpoolstatus"
RULES = {"rules": ["segwit"]}


def coins(core, low, high):
    """Mature coins created by blocks `low` to `high`, the newest first."""
    tip = core("getblockcount")
    found = core("listunspent", tip - high + 1, tip - low + 1)
    return sorted((c for c in found if c["spendable"]), key=lambda c: c["confirmations"])


def send(core, inputs, fee, outputs=1, relay=True):
    """A signed transaction in Core's mempool. Fees are in satoshis."""
    left = sum(round(c["amount"] * 1e8) for c in inputs) - fee
    pays = [{core("getnewaddress", "", "bech32m"): f"{left // outputs / 1e8:.8f}"}
            for _ in range(outputs)]
    refs = [{"txid": c["txid"], "vout": c["vout"], "sequence": 0xfffffffd} for c in inputs]
    raw = core("signrawtransactionwithwallet", core("createrawtransaction", refs, pays))
    assert raw["complete"]
    txid = core("sendrawtransaction", raw["hex"]) if relay else None
    return raw["hex"], txid


def template(rpc):
    return rpc("getblocktemplate", RULES)


def ids(t):
    return {tx["txid"] for tx in t["transactions"]}


def holds(rpc, count):
    wait(lambda: rpc(STATUS)["transactions"] == count, f"{count} pooled transactions, "
         f"not {rpc(STATUS)}", 40)


def same(core, rpc):
    """Our template holds what Core has, at the same fees, and Core accepts the block.

    Core caches its own template for five seconds, so ask its mempool and its validation.
    """
    ours, model = template(rpc), core("getrawmempool", True)
    fees = {tx["txid"]: tx["fee"] for tx in ours["transactions"]}
    assert fees == {k: round(v["fees"]["base"] * 1e8) for k, v in model.items()}
    assert all(d < n for n, tx in enumerate(ours["transactions"], 1) for d in tx["depends"])
    raw = mine(ours, bytes.fromhex("0014" + "11" * 20))[0]
    verdict = core("getblocktemplate", dict(RULES, mode="proposal", data=raw))
    assert verdict is None, verdict
    parent = template(core)
    for field in ("height", "previousblockhash", "bits", "target", "mintime"):
        assert ours[field] == parent[field], field
    return ours


def commit(t):
    """The witness commitment that matches the transactions, so that only the defect is wrong."""
    level = [bytes(32)] + [bytes.fromhex(tx["hash"])[::-1] for tx in t["transactions"]]
    while len(level) > 1:
        level += level[-1:] * (len(level) % 2)
        level = [digest(level[i] + level[i + 1]) for i in range(0, len(level), 2)]
    root = digest(level[0] + bytes(32)).hex()
    return dict(t, default_witness_commitment="6a24aa21a9ed" + root)


def publish(core, rpc, t, script):
    raw, block, _ = mine(t, script)
    begin = time.monotonic()
    assert rpc("submitblock", raw) is None
    answered = time.monotonic() - begin
    wait(lambda: core("getbestblockhash") == block, "Core gets our block by P2P")
    spread = time.monotonic() - begin
    follow(core, rpc, "our own block, proved by the bridge")
    return raw, answered, spread


def rejects(core, rpc, script, good, old_tx):
    """Nothing wrong may be published, whatever the pool software sends."""
    tip = core("getbestblockhash")
    bad = {
        "excess reward": dict(good, coinbasevalue=good["coinbasevalue"] + 1),
        "wrong difficulty": dict(good, bits="207ffffe"),
        "too old": dict(good, curtime=good["mintime"] - 1),
        "too new": dict(good, curtime=int(time.time()) + 8000),
        "stale parent": dict(good, previousblockhash=core("getblockhash", good["height"] - 2)),
        "unknown coin": dict(good, transactions=good["transactions"] + [old_tx]),
        "double spend": dict(good, transactions=good["transactions"] + good["transactions"][-1:]),
    }
    altered = bytearray.fromhex(good["transactions"][0]["data"])
    altered[-40] ^= 1
    first = dict(good["transactions"][0], data=altered.hex(), hash=digest(altered)[::-1].hex())
    assert commit(good)["default_witness_commitment"] == good["default_witness_commitment"]
    bad["altered signature"] = dict(good, transactions=[first, *good["transactions"][1:]])
    for name, t in bad.items():
        raw = mine(commit(t), script)[0]
        reason = rpc("submitblock", raw)
        judge = core("getblocktemplate", dict(RULES, mode="proposal", data=raw))
        # Core knows every coin. We refuse what we can't check, even if it is valid
        assert (judge is None) == (name == "unknown coin"), (name, judge)
        assert isinstance(reason, str) and reason, name
        print(f"  refused, {name}: {reason} (Core: {judge})")
    time.sleep(1)
    assert core("getbestblockhash") == rpc("getbestblockhash") == tip


def run(florestad, utreexod):
    os.environ.update(FLORESTA_PROOF_COINS="2", FLORESTA_RECENT_BLOCKS=str(WINDOW))
    with regtest(ROOT / "coins-v1", "BTC") as (ref, p2p), \
            tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory() as side:
        core, listen = Local(ref), port()
        core("createwallet", "traffic")
        payout = core("getnewaddress", "", "bech32")
        script = bytes.fromhex(core("getaddressinfo", payout)["scriptPubKey"])
        core("generatetoaddress", 130, payout)
        with bridge(utreexod, Path(side), p2p, listen):
            with daemon(florestad, Path(tmp), (p2p, listen)) as node:
                rpc = Local(node)
                follow(core, rpc, "initial sync")
                wait(lambda: any("utreexod" in p["user_agent"] for p in rpc("getpeerinfo")),
                     "bridge connection")
                assert rpc(STATUS)["first_block"] == 130 - WINDOW + 1, rpc(STATUS)
                assert not template(rpc)["transactions"]

                # The mature coins are all older than the window: spread them into new ones
                for batch in range(3):
                    send(core, coins(core, 1, 30)[batch:batch + 1], 50_000, 150)
                wait(lambda: rpc(STATUS)["unknown_coin"] >= 3, "refused old coins")
                assert template(core)["transactions"] and not template(rpc)["transactions"]
                core("generatetoaddress", 1, payout)
                follow(core, rpc, "spread")

                # Independent spends, a chain of ten, and a child that pays for its parent
                fresh = coins(core, 131, 131)
                for n in range(60):
                    send(core, [fresh.pop() for _ in range(1 + n % 3)], 1_000 + 100 * n, 1 + n % 4)
                link = [fresh.pop()]
                for n in range(10):
                    raw, txid = send(core, link, 2_000 + n)
                    out = core("decoderawtransaction", raw)["vout"][0]
                    link = [{"txid": txid, "vout": 0, "amount": out["value"]}]
                holds(rpc, 70)
                same(core, rpc)
                print("Template identical to Core: 70 transactions, one chain of ten")

                # Replacement by fee, then a transaction that only Core can check
                coin = [fresh.pop()]
                _, low = send(core, coin, 1_000)
                holds(rpc, 71)
                _, high = send(core, coin, 9_000)
                wait(lambda: high in ids(template(rpc)), "replacement")
                assert low not in ids(template(rpc))
                good = same(core, rpc)
                print("Replacement by fee followed")
                raw, _ = send(core, coins(core, 1, 30)[:1], 5_000, relay=False)
                info = core("decoderawtransaction", raw)
                rejects(core, rpc, script, good, dict(data=raw, txid=info["txid"], hash=info["hash"]))

                timing = [publish(core, rpc, good, script)[1:]]
                print("Our block with 71 transactions reached Core by P2P alone")
                assert rpc(STATUS)["transactions"] == 0
                raw = core("getblock", core("getbestblockhash"), 0)
                assert rpc("submitblock", raw) == "duplicate"

                for n in range(8):
                    fresh = coins(core, core("getblockcount") - 20, core("getblockcount"))
                    count = len(fresh[:20])
                    for coin in fresh[:20]:
                        send(core, [coin], 1_000 + n, 2)
                    holds(rpc, count)
                    timing.append(publish(core, rpc, same(core, rpc), script)[1:])
                for name, values in zip(("answer", "reaches Core"), zip(*timing)):
                    print(f"Nine blocks, {name}: median {statistics.median(values) * 1e3:.0f} ms, "
                          f"max {max(values) * 1e3:.0f} ms")

                # Three blocks are replaced. Their transactions can be mined again.
                spent = coins(core, core("getblockcount") - 20, core("getblockcount"))[:15]
                for coin in spent:
                    send(core, [coin], 3_000)
                holds(rpc, 15)
                core("invalidateblock", core("getblockhash", core("getblockcount") - 2))
                other = core("getnewaddress")
                for _ in range(4):
                    core("generateblock", other, [])
                follow(core, rpc, "P2P reorganization")
                wait(lambda: rpc(STATUS)["ready"], "coins after the reorganization")
                ours = same(core, rpc)
                assert len(ids(ours)) > 15, "the replaced blocks had transactions too"
                publish(core, rpc, ours, script)
                print(f"Reorganization of three blocks, then a block of {len(ids(ours))}")
                before = rpc(STATUS)
                rpc.conn.close()

            with daemon(florestad, Path(tmp), (p2p, listen)) as node:
                rpc = Local(node)
                after = rpc(STATUS)
                # A running node lets a few extra blocks pile up before it forgets them
                assert after["ready"] and after["last_block"] == before["last_block"]
                assert 0 <= after["first_block"] - before["first_block"] <= WINDOW // 16
                wait(lambda: any("Satoshi" in p["user_agent"] for p in rpc("getpeerinfo")), "Core")
                core("generatetoaddress", 1, payout)
                follow(core, rpc, "block after restart")
                fresh = coins(core, core("getblockcount") - 20, core("getblockcount"))[:5]
                for coin in fresh:
                    send(core, [coin], 4_000)
                holds(rpc, 5)
                publish(core, rpc, same(core, rpc), script)
                print("Coins restored after restart, five more transactions mined")
                print(rpc(STATUS))
                rpc.conn.close()
        core.conn.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("florestad", type=Path)
    parser.add_argument("utreexod", type=Path)
    args = parser.parse_args()
    if not __debug__:
        raise RuntimeError("Assertions required")
    run(args.florestad, args.utreexod)
