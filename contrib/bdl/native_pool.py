"""Loopback-only BDL solo-v3 adapter for native Floresta regtest."""
import argparse
import asyncio
import sys
from pathlib import Path

ROOT = Path.home() / ".local/lib/bdl-multipool"
sys.path.insert(0, str(ROOT / "solo-v3/pool"))
from bitcoin_solo import Core, session


class Floresta(Core):
    async def template(self):
        if self.cached and self.cached["previousblockhash"] != await self.call("getbestblockhash"):
            self.cached = None
        return await super().template()

    async def check(self):
        node = await self.call("getnetworkinfo")
        state = await self.call("getblockchaininfo")
        if (self.symbol != "BTC" or self.network != "regtest"
                or state["chain"] != "regtest"
                or not node["subversion"].startswith("/Floresta:")):
            raise ValueError("Expected Floresta BTC regtest")
        # A standalone regtest with no peers remains in IBD even at genesis.
        # Only the native template RPC can authorize mining on a validated tip.
        template = await self.template()
        if (state["headers"] != state["blocks"]
                or template["height"] != state["blocks"] + 1
                or template["previousblockhash"] != state["bestblockhash"]):
            raise ValueError("No current validated template")


async def listener(btc, fee, port, difficulty, aux=None, aux_fee=None):
    if not 1 <= difficulty <= 2**32:
        raise ValueError("Invalid difficulty")
    await btc.check()
    script = await btc.script(fee)
    child = None
    if aux:
        await aux.check()
        child = await aux.script(aux_fee)
        await aux.template()
    return await asyncio.start_server(
        lambda r, w: session(r, w, btc, script, difficulty, aux, child),
        "127.0.0.1", port, limit=4096,
    )


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rpc", required=True, type=int)
    parser.add_argument("--cookie", required=True, type=Path)
    parser.add_argument("--fee-address", required=True)
    parser.add_argument("--port", required=True, type=int)
    parser.add_argument("--difficulty", type=int, default=1)
    parser.add_argument("--nmc-rpc", type=int)
    parser.add_argument("--nmc-cookie", type=Path)
    parser.add_argument("--nmc-fee-address")
    args = parser.parse_args()
    btc = Floresta(args.rpc, args.cookie, "BTC", "regtest")
    aux = None
    fields = (args.nmc_rpc, args.nmc_cookie, args.nmc_fee_address)
    if any(fields):
        if not all(fields):
            parser.error("All three Namecoin arguments are required")
        aux = Core(args.nmc_rpc, args.nmc_cookie, "NMC", "regtest")
    async with await listener(btc, args.fee_address, args.port, args.difficulty,
                              aux, args.nmc_fee_address) as server:
        await server.serve_forever()


if __name__ == "__main__":
    asyncio.run(main())
