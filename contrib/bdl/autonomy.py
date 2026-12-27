"""Regtest: follow Core over P2P alone, without any Utreexo peer or submitblock."""
import argparse
import os
import tempfile
import time
from pathlib import Path

from endurance import Local
from native_test import ROOT, daemon, regtest

STATUS = "getutreexoproofstatus"


def wait(check, what, seconds=60):
    limit = time.monotonic() + seconds
    while time.monotonic() < limit:
        if check():
            return
        time.sleep(.1)
    raise TimeoutError(what)


def follow(core, rpc, what):
    tip = core("getbestblockhash")
    wait(lambda: rpc("getbestblockhash") == tip
         and rpc("getblockchaininfo")["blocks"] == core("getblockcount"), what)


def validated(rpc):
    return rpc("getblockchaininfo")["blocks"]


def pay(core, address, amount):
    # An explicit rate in sat/vB: Regtest Core has no fee estimate.
    core("sendtoaddress", address, amount, "", "", False, True, None, "unset", False, 10)


def traffic(core, payout, count):
    """Confirm `count` wallet payments, chained ones included, in one block."""
    for i in range(count):
        pay(core, core("getnewaddress", "", "bech32m"), round(.5 + i / 100, 2))
    h = core("generatetoaddress", 1, payout)[0]
    assert len(core("getblock", h, 1)["tx"]) == count + 1


def independent(binary):
    with regtest(ROOT / "coins-v1", "BTC") as (ref, p2p), tempfile.TemporaryDirectory() as tmp:
        path, core = Path(tmp), Local(ref)
        core("createwallet", "traffic")
        payout = core("getnewaddress", "", "bech32")
        core("generatetoaddress", 110, payout)
        with daemon(binary, path, p2p) as node:
            rpc = Local(node)
            follow(core, rpc, "initial sync from Core")
            assert not [p for p in rpc("getpeerinfo") if "utreexo" in str(p).lower()]
            for round_ in range(8):
                traffic(core, payout, 1 + round_ * 3)
                follow(core, rpc, f"spending block {round_}")
            s = rpc(STATUS)
            assert s["local_blocks"] == s["provable_blocks"] == 8, s
            assert s["txs"] == s["provable_txs"] == 92 and s["failures"] == 0, s
            assert s["shadow_txs"] == s["shadow_selected"] == 92, s
            print("Eight spending blocks, 92 transactions, no Utreexo peer:", s)
            tip, roots = rpc("getbestblockhash"), rpc("getroots")
            rpc.conn.close()
        with daemon(binary, path, p2p) as node:
            rpc = Local(node)
            assert rpc("getbestblockhash") == tip and rpc("getroots") == roots
            traffic(core, payout, 5)
            follow(core, rpc, "spend after restart")
            assert rpc(STATUS)["local_blocks"] == 1
            print("Persisted coins prove a block after restart")
            # Replace three blocks. The payments return to the mempool and are mined again.
            old = core("getbestblockhash")
            core("invalidateblock", core("getblockhash", core("getblockcount") - 2))
            core("generatetoaddress", 4, core("getnewaddress"))
            assert core("getbestblockhash") != old
            follow(core, rpc, "P2P reorganization")
            traffic(core, payout, 4)
            follow(core, rpc, "spend after reorganization")
            s = rpc(STATUS)
            assert s["synced"] and s["failures"] == 0, s
            print("P2P reorganization of three spending blocks:", s)
            rpc.conn.close()
        core.conn.close()


def missing(binary):
    """An untracked coin must stop validation, never be accepted or blamed on a peer."""
    with regtest(ROOT / "coins-v1", "BTC") as (ref, p2p), tempfile.TemporaryDirectory() as tmp:
        core = Local(ref)
        core("createwallet", "traffic")
        payout = core("getnewaddress", "", "bech32")
        core("generatetoaddress", 110, payout)
        os.environ["FLORESTA_PROOF_COINS"] = "2"
        with daemon(binary, Path(tmp), p2p) as node:
            rpc = Local(node)
            follow(core, rpc, "initial sync from Core")
            roots = rpc("getroots")
            pay(core, core("getnewaddress"), 60)
            core("generatetoaddress", 1, payout)
            wait(lambda: rpc("getblockchaininfo")["headers"] == 111, "new header")
            time.sleep(12)
            assert validated(rpc) == 110 and rpc("getroots") == roots
            assert rpc("getconnectioncount") == 1
            s = rpc(STATUS)
            assert s["local_blocks"] == s["failures"] == 0, s
            print("Unprovable block left unvalidated, peer kept")
            rpc.conn.close()
        core.conn.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("cases", nargs="*", default=["independent", "missing"])
    args = parser.parse_args()
    if not __debug__:
        raise RuntimeError("Assertions required")
    for case in args.cases:
        os.environ.update(FLORESTA_PROOF_COINS="2048", FLORESTA_PROOF_SHADOW="1")
        {"independent": independent, "missing": missing}[case](args.binary)
