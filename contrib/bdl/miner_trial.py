"""Real miners on dry-run mainnet templates. Shares are checked, a block can't be published.

The node must run with FLORESTA_TEMPLATE_DRY_RUN=1 and without FLORESTA_MAINNET_MINING. The
miner earns nothing here: point it back to its pool after the trial.
"""
import argparse
import asyncio
import json
import statistics
import time
from pathlib import Path

from native_pool import ROOT  # Also puts the pool in the import path
from bitcoin_solo import Core, session

assert ROOT


class DryRun(Core):
    """Follows the node like the pool does, and refuses a node that could publish a block."""
    delays = []

    async def template(self):
        if self.cached and self.cached["previousblockhash"] != await self.call("getbestblockhash"):
            self.cached = None
        fresh = self.cached
        begin = time.monotonic()
        template = await super().template()
        if template is not fresh:
            self.delays.append(time.monotonic() - begin)
        return template

    async def check(self):
        node = await self.call("getnetworkinfo")
        if self.network != "main" or not node["subversion"].startswith("/Floresta:"):
            raise ValueError("Expected Floresta on mainnet")
        raw = await asyncio.to_thread(self.request, "getblocktemplate", [{"rules": ["segwit"]}])
        if raw.get("dryrun") is not True:
            raise ValueError("The node must be in dry run")
        try:
            await self.call("submitblock", "00")
        except ValueError:
            return
        raise ValueError("submitblock must stay unavailable")


class Difficulty(float):
    """The pool only takes integers. A slow test miner needs less than one."""

    def __rfloordiv__(self, target):
        return (target << 32) // round(self * 2**32)


class Tap:
    """Counts the answers of the pool to one miner, without changing them."""

    def __init__(self, writer, stats):
        self.writer, self.stats, self.jobs = writer, stats, {}

    def write(self, data):
        message = json.loads(data)
        if message.get("method") == "mining.notify":
            self.stats["jobs"] += 1
            self.stats["clean"] += message["params"][8]
        elif message.get("id") is not None and message["id"] in self.jobs:
            sent = self.jobs.pop(message["id"])
            self.stats["accepted" if message.get("result") is True else "rejected"] += 1
            self.stats["answers"].append(time.monotonic() - sent)
        self.writer.write(data)

    def __getattr__(self, name):
        return getattr(self.writer, name)


class Ear:
    def __init__(self, reader, tap):
        self.reader, self.tap = reader, tap

    async def readline(self):
        line = await self.reader.readline()
        try:
            message = json.loads(line)
            if message["method"] == "mining.submit":
                self.tap.jobs[message["id"]] = time.monotonic()
        except (ValueError, KeyError, TypeError):
            pass
        return line


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rpc", required=True, type=int)
    parser.add_argument("--cookie", required=True, type=Path)
    parser.add_argument("--address", required=True, help="fee address, never paid in a dry run")
    parser.add_argument("--listen", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=3335)
    parser.add_argument("--difficulty", type=Difficulty, default=2048)
    args = parser.parse_args()
    core = DryRun(args.rpc, args.cookie, "BTC", "main")
    await core.check()
    fee = await core.script(args.address)
    stats = dict(miners=0, jobs=0, clean=0, accepted=0, rejected=0, answers=[])

    async def serve(reader, writer):
        stats["miners"] += 1
        print("Miner connected", flush=True)
        tap = Tap(writer, stats)
        await session(Ear(reader, tap), tap, core, fee, args.difficulty)
        print("Miner disconnected", flush=True)

    async with await asyncio.start_server(serve, args.listen, args.port, limit=4096):
        print("Listening on", args.listen, args.port, flush=True)
        while True:
            await asyncio.sleep(60)
            answers, delays = stats["answers"][-500:], core.delays[-500:]
            shown = {k: v for k, v in stats.items() if k != "answers"}
            if answers:
                shown["answer_ms"] = round(statistics.median(answers) * 1e3, 1)
            if delays:
                shown["template_ms"] = [round(f(delays) * 1e3) for f in (statistics.median, max)]
            print(time.strftime("%H:%M"), json.dumps(shown), flush=True)


if __name__ == "__main__":
    asyncio.run(main())
