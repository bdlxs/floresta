"""Solo Bitcoin pool on top of Floresta: Stratum V1 for miners, public figures over HTTP.

Reuses the coinbase and block code of the BDL pool. Compared with its server, miners learn about
a new block at once and stay connected while the next template is being prepared. Only listens on
the loopback: a relay makes it public.
"""
import argparse
import asyncio
import collections
import json
import os
import secrets
import signal
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path.home() / ".local/lib/bdl-multipool/solo-v3/pool"))
from bitcoin_solo import DIFF_ONE, Core, Job, validate_template, word  # noqa: E402

MAX_MINERS = 500
IDLE = 600  # Without a share for that long, a miner gives its place when the pool is full
MAX_SEEN = 100_000
WINDOW = 600  # Seconds of shares used to estimate the hashrate
MASK = 0x1fffe000


def iso(at):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(at))


class Node(Core):
    """Keeps a fresh template ready for every miner."""
    ready = None

    async def fetch(self):
        state = await self.call("getblockchaininfo")
        if state["chain"] != self.network or state.get("initialblockdownload", True) and self.network == "main":
            raise ValueError("The node is not synced")
        template = await self.call("getblocktemplate", {"rules": ["segwit"]})
        if template.get("dryrun"):
            raise ValueError("The node is in dry run")
        validate_template(template, "BTC", self.network)
        self.cached, self.updated = template, time.monotonic()

    async def follow(self):
        failing = None
        while True:
            try:
                tip = await self.call("getbestblockhash")
                old = self.cached
                if not old or old["previousblockhash"] != tip or time.monotonic() - self.updated > 10:
                    await self.fetch()
                failing = None
            except Exception as e:  # Never stop following the node
                # Each new block has to be validated first, which is normal
                if failing is None:
                    failing = time.monotonic()
                elif failing and time.monotonic() - failing > 10:
                    print("No template:", repr(e)[:200], flush=True)
                    failing = 0
            await asyncio.sleep(.2)

    async def template(self):
        """The last template, unless it is so old that miners should go to their fallback pool."""
        for _ in range(100):
            if self.cached and time.monotonic() - self.updated < 60:
                return self.cached
            await asyncio.sleep(.1)
        raise ValueError("No template")


class Miner:
    def __init__(self, writer):
        self.writer, self.active = writer, time.monotonic()


class Pool:
    def __init__(self, node, fee, args):
        self.node, self.fee, self.difficulty, self.folder = node, fee, args.difficulty, args.folder
        self.public = args.public
        self.miners, self.shares, self.rejected = {}, collections.deque(), 0
        self.folder.mkdir(parents=True, exist_ok=True, mode=0o700)
        self.found = self.folder / "found.json"
        self.blocks = json.loads(self.found.read_text()) if self.found.exists() else []

    async def publish(self, job, raw, block_hash):
        """Sends a block to the node. Its bytes go to the disk first, whatever happens next."""
        height = job.template["height"]
        (self.folder / f"{height}-{block_hash}.hex").write_text(raw.hex())
        for attempt in range(5):
            try:
                answer = await self.node.call("submitblock", raw.hex())
                if answer in (None, "duplicate"):
                    break
            except Exception as e:  # The node may be restarting
                answer = repr(e)[:200]
            print(f"BLOCK {height} {block_hash} attempt {attempt + 1}: {answer}", flush=True)
            await asyncio.sleep(attempt)
        accepted = answer in (None, "duplicate")
        print(f"BLOCK {height} {block_hash}", "accepted" if accepted else "REFUSED", flush=True)
        if accepted:
            self.blocks.append(dict(height=height, hash=block_hash, time=int(time.time())))
            draft = self.found.with_suffix(".tmp")
            draft.write_text(json.dumps(self.blocks))
            os.replace(draft, self.found)
        return accepted

    def make_room(self):
        """Disconnects the miner that has been idle for the longest time, if there is one."""
        oldest = min(self.miners, key=lambda miner: miner.active)
        if time.monotonic() - oldest.active < IDLE:
            return False
        del self.miners[oldest]
        oldest.writer.close()
        return True

    async def session(self, reader, writer):
        if len(self.miners) >= MAX_MINERS and not self.make_room():
            writer.close()
            return
        key, extra, previous = Miner(writer), secrets.token_bytes(4), None
        self.miners[key] = None
        jobs, seen = collections.OrderedDict(), set()
        subscribed, user, script, mask = False, None, None, 0
        share_target = DIFF_ONE // self.difficulty

        def write(**message):
            writer.write(json.dumps(message).encode() + b"\n")

        async def refresh():
            nonlocal previous
            template = await self.node.template()
            job = Job(template, script, self.fee, extra)
            clean, previous = previous != job.previous, job.previous
            if clean:
                jobs.clear()
                seen.clear()
            elif len(jobs) >= 8:
                jobs.popitem(last=False)
            jobs[job.id] = job
            if clean:
                write(id=None, method="mining.set_difficulty", params=[min(self.difficulty, DIFF_ONE / job.target)])
            write(id=None, method="mining.notify", params=job.notify(clean))
            return job

        async def submit(params):
            if len(params) not in (5, 6) or user is None or params[0] != user:
                raise ValueError("Unauthorized worker")
            job = jobs.get(params[1])
            if job is None:
                raise ValueError("Stale job")
            extra2, timestamp, nonce = map(word, params[2:5])
            version = job.template["version"]
            if len(params) == 6:
                bits = word(params[5])
                if bits & ~mask:
                    raise ValueError("Invalid version mask")
                version = version & ~mask | bits
            if not job.template["mintime"] <= timestamp <= time.time() + 7200:
                raise ValueError("Invalid timestamp")
            work, block, _ = job.candidate(extra2.to_bytes(4, "big"), timestamp, nonce, version)
            if work > max(share_target, job.target):
                raise ValueError("Low difficulty")
            if work in seen:
                raise ValueError("Duplicate share")
            seen.add(work)
            key.active = time.monotonic()
            self.shares.append(key.active)
            if block:
                # Finish even if the miner disconnects right after
                task = asyncio.create_task(self.publish(job, block, f"{work:064x}"))
                running.add(task)
                task.add_done_callback(running.discard)
                if not await asyncio.shield(task):
                    raise ValueError("Rejected block")
            return True

        try:
            current, started, sent = None, time.monotonic(), 0
            while True:
                now, cached = time.monotonic(), self.node.cached
                if user is None and now - started > 20:
                    break
                if user and (current is None or cached and cached is not current.template
                             and (cached["previousblockhash"] != current.template["previousblockhash"]
                                  or now - sent >= 20)):
                    current, sent = await refresh(), now
                    await asyncio.wait_for(writer.drain(), 5)
                if user and now - self.node.updated > 60:
                    await self.node.template()
                try:
                    line = await asyncio.wait_for(reader.readline(), .25)
                except TimeoutError:
                    continue
                if not line:
                    break
                message = json.loads(line)
                method, params = message["method"], message.get("params") or []
                result = error = None
                try:
                    if method == "mining.subscribe":
                        subscribed = True
                        result = [[["mining.notify", extra.hex()]], extra.hex(), 4]
                    elif method == "mining.configure" and user is None:
                        if "version-rolling" in params[0]:
                            mask = word(params[1].get("version-rolling.mask", "ffffffff")) & MASK
                        result = {"version-rolling": bool(mask), "version-rolling.mask": f"{mask:08x}"}
                    elif method == "mining.authorize" and subscribed and user is None:
                        name = params[0]
                        if not isinstance(name, str) or len(name) > 128:
                            raise ValueError("Invalid worker")
                        script = await self.node.script(name.split(".", 1)[0])
                        user, result = name, True
                        self.miners[key] = name
                    elif method == "mining.submit":
                        result = await submit(params)
                    else:
                        error = [20, "Unsupported request", None]
                except (ValueError, KeyError, TypeError, IndexError) as e:
                    self.rejected += method == "mining.submit"
                    reason = str(e) if type(e) is ValueError else "Invalid request"
                    code = {"Stale job": 21, "Duplicate share": 22, "Low difficulty": 23, "Unauthorized worker": 24}
                    error = [code.get(reason, 20), reason[:80], None]
                write(id=message.get("id"), result=result, error=error)
                await asyncio.wait_for(writer.drain(), 5)
                if len(seen) >= MAX_SEEN:
                    break  # It comes back with another extranonce, so old shares can't be reused
        except (OSError, ValueError, TypeError, KeyError, AttributeError, TimeoutError):
            pass
        finally:
            self.miners.pop(key, None)
            writer.close()

    def stats(self):
        now, template = time.monotonic(), self.node.cached
        while self.shares and now - self.shares[0] > WINDOW:
            self.shares.popleft()
        if not template or now - self.node.updated > 60:
            return None
        names = [name for name in self.miners.values() if name]
        difficulty = DIFF_ONE / int(template["target"], 16)
        span = max(60, min(WINDOW, now - BEGIN))
        out = {
            "spec": "miningboard-pool-v1", "coin": "BTC", "algorithm": "SHA-256d", "updated_at": iso(time.time()),
            "pool": {"hashrate": len(self.shares) * self.difficulty * 2**32 / span,
                     "miners": len({name.split(".", 1)[0] for name in names}), "workers": len(names),
                     "fee_percent": 2, "payout_scheme": "SOLO", "blocks_found": len(self.blocks)},
            "network": {"hashrate": difficulty * 2**32 / 600, "difficulty": difficulty,
                        "height": template["height"] - 1, "block_time": 600,
                        "block_reward": (50 * 10**8 >> (template["height"] // 210_000)) / 1e8},
            "blocks": self.blocks[-20:][::-1],
        }
        if self.blocks:
            out["pool"]["last_block_at"] = iso(self.blocks[-1]["time"])
        if self.public:
            out["stratum"] = [{"url": f"stratum+tcp://{self.public}", "region": "eu", "tls": False}]
        return out

    async def http(self, reader, writer):
        try:
            head = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), 5)
            method, path = head.split(b" ", 2)[:2]
            stats = self.stats() if method in (b"GET", b"HEAD") and path.split(b"?")[0] == PATH else None
            known = path.split(b"?")[0] == PATH
            status = "200 OK" if stats else "503 Service Unavailable" if known else "404 Not Found"
            body = json.dumps(stats or {"error": "unavailable" if known else "not found"}).encode()
            writer.write(f"HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {len(body)}\r\n"
                         "Cache-Control: public, max-age=10\r\nAccess-Control-Allow-Origin: *\r\n"
                         "X-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n".encode()
                         + (b"" if method == b"HEAD" else body))
            await asyncio.wait_for(writer.drain(), 5)
        except (OSError, ValueError, TimeoutError, asyncio.IncompleteReadError, asyncio.LimitOverrunError):
            pass
        finally:
            writer.close()


PATH = b"/api/v1/miningboard/BTC"
BEGIN = time.monotonic()
running = set()


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--chain", choices=["main", "regtest"], default="main")
    parser.add_argument("--rpc", required=True, type=int)
    parser.add_argument("--cookie", required=True, type=Path)
    parser.add_argument("--fee-address", required=True)
    parser.add_argument("--folder", required=True, type=Path, help="keeps the blocks found")
    parser.add_argument("--port", type=int, default=3334)
    parser.add_argument("--http", type=int, default=39751)
    parser.add_argument("--public", help="host:port shown to miners")
    parser.add_argument("--difficulty", type=int, default=2048)
    args = parser.parse_args()
    node = Node(args.rpc, args.cookie, "BTC", args.chain)
    follow = asyncio.create_task(node.follow())
    pool = Pool(node, await node.script(args.fee_address), args)
    await node.template()
    stratum = await asyncio.start_server(pool.session, "127.0.0.1", args.port, limit=4096)
    http = await asyncio.start_server(pool.http, "127.0.0.1", args.http, limit=8192)
    print("Ready at height", node.cached["height"], flush=True)
    stop = asyncio.Event()
    for name in (signal.SIGTERM, signal.SIGINT):
        asyncio.get_running_loop().add_signal_handler(name, stop.set)
    while not stop.is_set():
        try:
            await asyncio.wait_for(stop.wait(), 600)
        except TimeoutError:
            stats = pool.stats()
            print(json.dumps(stats and stats["pool"]), "rejected", pool.rejected, flush=True)
    stratum.close()
    http.close()
    if running:
        await asyncio.wait(running, timeout=30)
    follow.cancel()


if __name__ == "__main__":
    asyncio.run(main())
