"""Regtest: Floresta validates old and new spends with proofs from a local full forest."""
import argparse
import os
import shutil
import subprocess
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

from autonomy import STATUS, follow, traffic, validated, wait
from endurance import Local
from native_test import ROOT, daemon, port, regtest


def spend_old(core, payout):
    """Three coinbases, while Floresta tracks two coins at most: only the forest can prove it."""
    coins = [u for u in core("listunspent", 101) if u["amount"] == 50][:3]
    assert len(coins) == 3
    raw = core("createrawtransaction", [{k: u[k] for k in ("txid", "vout")} for u in coins],
               {payout: 149.999})
    core("sendrawtransaction", core("signrawtransactionwithwallet", raw)["hex"])


@contextmanager
def bridge(binary, path, core_port, listen):
    """A utreexod that keeps every leaf and serves proofs on the loopback only.

    With pruning, utreexod 0.6.0 ignores proof requests for its last 288 blocks. On regtest it
    also drops its blocks at every start but keeps the forest, which corrupts it. Start empty.
    """
    shutil.rmtree(path / "data", ignore_errors=True)
    args = [binary, "--regtest", "--utreexoproofindex", "--noassumeutreexo", "--v2transport",
            "--nobdkwallet", "--norpc", "--nodnsseed", "--noonion", f"--datadir={path / 'data'}",
            f"--logdir={path / 'logs'}", f"--configfile={path / 'none.conf'}",
            f"--connect=127.0.0.1:{core_port}", f"--listen=127.0.0.1:{listen}",
            "--prune=0", "--utxocachemaxsize=50", "--utreexoproofindexmaxmemory=250"]
    (path / "none.conf").touch()
    with open(path / "out.log", "a") as log, subprocess.Popen(
            args, stdout=log, stderr=log, env={"HOME": str(path)}) as proc:
        try:
            yield proc
        finally:
            proc.terminate()
            proc.wait(timeout=30)


def run(florestad, utreexod):
    os.environ.update(FLORESTA_PROOF_COINS="2", FLORESTA_PROOF_SHADOW="0")
    with regtest(ROOT / "coins-v1", "BTC") as (ref, p2p), \
            tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory() as side:
        core, listen = Local(ref), port()
        core("createwallet", "traffic")
        payout = core("getnewaddress", "", "bech32")
        core("generatetoaddress", 130, payout)
        try:
            with bridge(utreexod, Path(side), p2p, listen):
                with daemon(florestad, Path(tmp), (p2p, listen)) as node:
                    rpc = Local(node)
                    follow(core, rpc, "initial sync")
                    wait(lambda: any("utreexod" in p["user_agent"] for p in rpc("getpeerinfo")),
                         "bridge connection")
                    for round_ in range(4):
                        spend_old(core, payout)
                        traffic(core, payout, 1 + round_ * 5)
                        follow(core, rpc, f"spending block {round_}")
                    s = rpc(STATUS)
                    assert s["txs"] == 38 and s["local_blocks"] == 0 and s["failures"] == 0, s
                    print("Four spending blocks proved by the local forest:", s)
                    core("invalidateblock", core("getblockhash", core("getblockcount") - 2))
                    core("generatetoaddress", 4, core("getnewaddress"))
                    follow(core, rpc, "P2P reorganization")
                    traffic(core, payout, 3)
                    follow(core, rpc, "spend after reorganization")
                    print("P2P reorganization of three spending blocks")
                    tip, height, roots = rpc("getbestblockhash"), validated(rpc), rpc("getroots")
                    rpc.conn.close()
            # The bridge is down. A spend must wait for it, and nothing invalid is accepted.
            with daemon(florestad, Path(tmp), (p2p, listen)) as node:
                rpc = Local(node)
                assert rpc("getbestblockhash") == tip and rpc("getroots") == roots
                spend_old(core, payout)
                core("generatetoaddress", 1, payout)
                wait(lambda: rpc("getblockchaininfo")["headers"] == height + 1, "new header")
                assert validated(rpc) == height and rpc("getroots") == roots
                print("Without the bridge, the block waits")
                with bridge(utreexod, Path(side), p2p, listen):
                    start = time.monotonic()
                    follow(core, rpc, "recovery once the bridge is back")
                    print(f"New bridge, block validated after {time.monotonic() - start:.1f} s")
                rpc.conn.close()
        except BaseException:
            print((Path(side) / "out.log").read_text()[-3000:])
            raise
        core.conn.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("florestad", type=Path)
    parser.add_argument("utreexod", type=Path)
    args = parser.parse_args()
    if not __debug__:
        raise RuntimeError("Assertions required")
    run(args.florestad, args.utreexod)
