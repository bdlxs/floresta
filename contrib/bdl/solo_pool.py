"""Solo pool: Stratum V1 for miners, public figures over HTTP.

Bitcoin runs on Floresta, the other coins on their own node. With Namecoin as a second node, a
Bitcoin or BXL miner who logs in with ADDRESS+NMC_ADDRESS.name mines both at the same time.

Reuses the coinbase and block code of the BDL pool. Compared with its server, miners learn about
a new block at once and stay connected while the next template is being prepared. Only listens on
the loopback: a relay makes it public.
"""
import argparse
import asyncio
import collections
import http.client
import json
import os
import secrets
import signal
import sys
import time
from pathlib import Path
from urllib.parse import unquote

OURS = Path(__file__).resolve().with_name("pool")
sys.path.insert(0, str(OURS if OURS.is_dir() else Path.home() / ".local/lib/bdl-multipool/solo-v3/pool"))
from bitcoin_solo import DIFF_ONE, Core, Job, digest, output, validate_template, word  # noqa: E402

from chains import target_for  # noqa: E402
from sharing import DEPTH, SCHEMES, Rewards, Shares, same, split  # noqa: E402

MAX_MINERS = 500
IDLE = 600  # Without a share for that long, a miner gives its place when the pool is full
MAX_SEEN = 100_000
REFRESH = 20  # Seconds between two jobs on the same block
GRACE = 5  # Shared blocks: how long the job before the last one is still accepted
WINDOW = 600  # Seconds of shares used to estimate the hashrate
MASK = 0x1fffe000
LCC_MASK = 0x0000e000
UNITS = {"XEC": 100, "PPC": 10**6}
MATURE = {"PPC": 500}  # Blocks before a reward can be spent, 100 on the other coins
SHOWN = 50  # Payments listed for a miner
# Seconds between SHA-256d blocks on coins with a fixed pace.
SPACING = {"BTC": 600, "NMC": 600, "BCH": 600, "XEC": 600, "DGB": 75, "BXL": 60}
HRP = {"main": "bxl", "regtest": "rbxl"}
CHARSET = "qpzry9x8gf2tvdw0s3jn54khce6mua7l"


def iso(at):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(at))


class Node(Core):
    """Keeps a fresh template ready for every miner."""

    def usable(self):
        """The last template, unless it is so old that the node must be stuck."""
        return self.cached if self.cached and time.monotonic() - self.updated < 60 else None

    async def fetch(self):
        state = await self.call("getblockchaininfo")
        if state["chain"] != self.network or state.get("initialblockdownload", True) and self.network == "main":
            raise ValueError("The node is not synced")
        options = {"rules": ["segwit"]}
        if self.symbol == "LCC":
            options["powalgo"] = "sha256d"
        template = await self.call("getblocktemplate", options)
        if template.get("dryrun"):
            raise ValueError("The node is in dry run")
        validate_template(template, self.symbol, self.network)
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
                    print(self.symbol, "no template:", repr(e)[:200], flush=True)
                    failing = 0
            await asyncio.sleep(.2)

    async def template(self):
        """The last template, unless it is so old that miners should go to their fallback pool."""
        for _ in range(100):
            if self.usable():
                return self.cached
            await asyncio.sleep(.1)
        raise ValueError("No template")


class Bxl(Node):
    """The node of BDLXS: no cookie, and it leaves addresses to its users."""

    def request(self, method, params):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        try:
            conn.request("POST", "/", json.dumps(dict(method=method, params=params, id=1)))
            reply = json.load(conn.getresponse())
        finally:
            conn.close()
        if reply.get("error"):
            if method == "submitblock" and "duplicate" in str(reply["error"]):
                return "duplicate"
            raise ValueError(f"{method}: {reply['error']}")
        return reply["result"]

    async def check(self):
        if (await self.call("getblockchaininfo"))["chain"] != self.network:
            raise ValueError("Unexpected network")

    async def script(self, address):
        return segwit(address, HRP[self.network])


def segwit(address, prefix):
    """The script of a version 0 segwit address (BIP 173)."""
    if address not in (address.lower(), address.upper()) or not address.lower().startswith(prefix + "1"):
        raise ValueError("Invalid payout address")
    try:
        data = [CHARSET.index(c) for c in address.lower()[len(prefix) + 1:]]
    except ValueError:
        raise ValueError("Invalid payout address") from None
    check = 1
    for value in [ord(c) >> 5 for c in prefix] + [0] + [ord(c) & 31 for c in prefix] + data:
        top = check >> 25
        check = (check & 0x1ffffff) << 5 ^ value
        for i, part in enumerate((0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3)):
            check ^= part if top >> i & 1 else 0
    size = (len(data) - 7) * 5
    number = 0
    for value in data[1:-6]:
        number = number << 5 | value
    if check != 1 or data[0] or size // 8 not in (20, 32) or number & (1 << size % 8) - 1:
        raise ValueError("Invalid payout address")
    program = (number >> size % 8).to_bytes(size // 8, "big")
    return bytes([0, len(program)]) + program


class SharedJob(Job):
    """Pays every miner of the pool."""

    def pay(self, amount, payees):
        paid = split(amount, payees)
        work = {address: weight for address, _, weight in payees}
        self.paid = {address: work[address] for address, *_ in paid}
        self.amounts = {address: value for address, _, value in paid}
        self.paid_for = sum(work.values())  # Nothing when nobody had worked yet
        return [output(value, script) for _, script, value in paid]


class Miner:
    def __init__(self, writer):
        self.writer, self.active = writer, time.monotonic()


class Ledger:
    """Publishes the blocks found on one chain, and remembers them."""

    def __init__(self, node, fee, folder):
        self.node, self.fee, self.folder = node, fee, folder
        folder.mkdir(parents=True, exist_ok=True, mode=0o700)
        self.found = folder / "found.json"
        self.blocks = json.loads(self.found.read_text()) if self.found.exists() else []

    async def publish(self, height, raw, block_hash):
        """Sends a block to the node. Its bytes go to the disk first, whatever happens next."""
        name = f"{self.node.symbol} BLOCK {height} {block_hash}"
        (self.folder / f"{height}-{block_hash}.hex").write_text(raw.hex())
        for attempt in range(5):
            try:
                answer = await self.node.call("submitblock", raw.hex())
                if answer in (None, "duplicate"):
                    break
            except Exception as e:  # The node may be restarting
                answer = repr(e)[:200]
            print(f"{name} attempt {attempt + 1}: {answer}", flush=True)
            await asyncio.sleep(attempt)
        accepted = answer in (None, "duplicate")
        print(name, "accepted" if accepted else "REFUSED", flush=True)
        if accepted:
            self.blocks.append(dict(height=height, hash=block_hash, time=int(time.time())))
            draft = self.found.with_suffix(".tmp")
            draft.write_text(json.dumps(self.blocks))
            os.replace(draft, self.found)
        return accepted


class Pool:
    def __init__(self, main, aux, args):
        self.main, self.aux, self.node = main, aux, main.node
        self.difficulty, self.public, self.door = args.difficulty, args.public, args.door
        self.miners, self.shares, self.rejected = {}, collections.deque(), 0
        self.shared = None if args.scheme == "SOLO" else Shares(args.scheme, args.folder / "shares.json")
        self.rewards = Rewards(args.folder / "rewards.json", MATURE.get(self.node.symbol, DEPTH)) if self.shared else None

    def block_difficulty(self, template):
        # Not the target, which eCash lowers for a while after each block
        return DIFF_ONE / target_for(template["bits"])

    async def keep(self):
        """Writes the shares to the disk, a crash loses a few seconds of them at most."""
        while True:
            await asyncio.sleep(5)
            try:
                if self.shared.dirty:
                    self.shared.save()
                if cached := self.node.usable():
                    await self.shared.settle(self.node, cached["height"] - 1)
                    await self.rewards.follow(self.node, cached["height"] - 1)
            except Exception as e:
                print("Shares:", repr(e)[:200], flush=True)

    async def pay(self, job, block, block_hash):
        height = job.template["height"]
        accepted = await self.main.publish(height, block, block_hash)
        if accepted and self.shared:
            self.shared.close(height, block_hash, job.paid)
            try:
                self.rewards.add(height, block_hash, job.amounts)
            except OSError as e:  # The block has paid them anyway
                print("Rewards:", repr(e)[:200], flush=True)
            print(f"{self.shared.scheme} paid {len(job.paid)} miners", flush=True)
            if self.shared.scheme == "PROP":
                # No job may pay the same work twice. Miners get a new one, but not on the old block
                try:
                    await self.node.fetch()
                except Exception as e:  # follow() will try again
                    print("After our block:", repr(e)[:200], flush=True)
                self.shared.round += 1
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
        subscribed, user, address, script, second, mask = False, None, None, None, None, 0
        lcc = self.node.symbol == "LCC"
        allowed_mask = LCC_MASK if lcc else MASK
        tell_mask = False
        share_target, sent = DIFF_ONE // self.difficulty, 0

        def write(**message):
            writer.write(json.dumps(message).encode() + b"\n")

        async def refresh():
            nonlocal previous
            template = await self.node.template()
            # If the second node is stuck, go on with the first one alone
            other = self.aux.node.usable() if second else None
            child = Job(other, second, self.aux.fee, extra) if other else None
            if self.shared:
                # Nobody has worked yet: the first miner to find a block gets it
                payees = self.shared.payees(self.block_difficulty(template)) or [(address, script, 0.0)]
                job = SharedJob(template, payees, self.main.fee, extra)
            else:
                job = Job(template, script, self.main.fee, extra, child)
            tips = job.previous, child and child.previous, self.shared and self.shared.round
            clean, old, previous = previous != tips, previous, tips
            if clean:
                jobs.clear()
                if not old or old[:2] != tips[:2]:
                    seen.clear()  # On the same block, an old share could fit the new job too
            elif len(jobs) >= (2 if self.shared else 8):
                jobs.popitem(last=False)
            jobs[job.id] = job
            if clean:
                write(id=None, method="mining.set_difficulty", params=[min(self.difficulty, DIFF_ONE / job.threshold())])
            write(id=None, method="mining.notify", params=job.notify(clean))
            return job

        async def submit(params):
            if len(params) not in (5, 6) or user is None or params[0] != user:
                raise ValueError("Unauthorized worker")
            job = jobs.get(params[1])
            if job is None:
                raise ValueError("Stale job")
            if self.shared and job.id != next(reversed(jobs)) and time.monotonic() - sent > GRACE:
                # Otherwise a miner could stay on an old split that pays it better
                raise ValueError("Stale job")
            extra2, timestamp, nonce = map(word, params[2:5])
            if lcc and nonce == 192:
                raise ValueError("Nonce reserved for Hive")
            version = job.template["version"]
            if len(params) == 6:
                bits = word(params[5])
                if bits & ~mask:
                    raise ValueError("Invalid version mask")
                version = version & ~mask | bits
            if not job.template["mintime"] <= timestamp <= min(time.time() + 7200, job.template.get("maxtime", 2**32)):
                raise ValueError("Invalid timestamp")
            work, block, proof = job.candidate(extra2.to_bytes(4, "big"), timestamp, nonce, version)
            if work > max(share_target, job.threshold()):
                raise ValueError("Low difficulty")
            if work in seen:
                raise ValueError("Duplicate share")
            seen.add(work)
            key.active = time.monotonic()
            self.shares.append((key.active, second is not None, address))
            if self.shared:
                if not job.paid_for and not block:
                    self.shared.round += 1  # First share: the jobs that pay a single miner are over
                self.shared.add(address, script, DIFF_ONE / max(share_target, job.threshold()),
                                self.block_difficulty(job.template))
            found = []
            if block:
                found.append(self.pay(job, block, f"{work:064x}"))
            if proof:
                header = job.aux_header
                raw = header[:80] + proof + header[80:]
                found.append(self.aux.publish(job.child.template["height"], raw, digest(header[:80])[::-1].hex()))
            if found:
                # Finish even if the miner disconnects right after
                tasks = [asyncio.create_task(publication) for publication in found]
                for task in tasks:
                    running.add(task)
                    task.add_done_callback(running.discard)
                if not any(await asyncio.shield(asyncio.gather(*tasks))):
                    raise ValueError("Rejected block")
            return True

        try:
            current, started = None, time.monotonic()
            while True:
                now, cached = time.monotonic(), self.node.cached
                if user is None and now - started > 20:
                    break
                other = self.aux.node.cached if second else None
                tips = cached and cached["previousblockhash"], other and other["previousblockhash"]
                tips += (self.shared and self.shared.round,)
                if user and (current is None or cached and (tips != current or now - sent >= REFRESH)):
                    await refresh()
                    current, sent = tips, now
                    await asyncio.wait_for(writer.drain(), 5)
                if user and not self.node.usable():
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
                        if self.door and user is None:
                            # Anyone else could count a share twice, on two connections with the same number
                            extra = bytes.fromhex(params[1])
                            if len(extra) != 4:
                                raise ValueError("Invalid extranonce")
                        subscribed = True
                        result = [[["mining.notify", extra.hex()]], extra.hex(), 4]
                    elif method == "mining.configure" and (user is None or not mask):
                        if "version-rolling" in params[0]:
                            requested = word(params[1].get("version-rolling.mask", "ffffffff")) & MASK
                            mask = requested & allowed_mask
                            # The door has already answered a configure it replays before login.
                            tell_mask = self.door and user is None and mask != requested
                        result = {"version-rolling": bool(mask), "version-rolling.mask": f"{mask:08x}"}
                    elif method == "mining.authorize" and subscribed and user is None:
                        name = params[0]
                        if not isinstance(name, str) or len(name) > 128:
                            raise ValueError("Invalid worker")
                        addresses = name.split(".", 1)[0].split("+")
                        if len(addresses) > 1 + (self.aux is not None):
                            raise ValueError("Too many payout addresses")
                        payout = await self.node.script(addresses[0])
                        second = await self.aux.node.script(addresses[1]) if addresses[1:] else None
                        address, script = addresses[0], payout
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
                if method == "mining.authorize" and result and tell_mask:
                    write(id=None, method="mining.set_version_mask", params=[f"{mask:08x}"])
                await asyncio.wait_for(writer.drain(), 5)
                if len(seen) >= MAX_SEEN:
                    break  # It comes back with another extranonce, so old shares can't be reused
        except (OSError, ValueError, TypeError, KeyError, AttributeError, TimeoutError):
            pass
        finally:
            self.miners.pop(key, None)
            writer.close()

    def stats(self, ledger):
        now, node, template = time.monotonic(), ledger.node, ledger.node.usable()
        while self.shares and now - self.shares[0][0] > WINDOW:
            self.shares.popleft()
        if not template:
            return None
        first = ledger is self.main
        shares = sum(first or merged for _, merged, _ in self.shares)
        names = [name.split(".", 1)[0].split("+") for name in self.miners.values() if name]
        payouts = [name[0 if first else 1] for name in names if first or name[1:]]
        difficulty = self.block_difficulty(template)
        span = max(60, min(WINDOW, now - BEGIN))
        fees = sum(tx["fee"] for tx in template["transactions"])
        network = {"difficulty": difficulty, "height": template["height"] - 1,
                   "block_reward": (template["coinbasevalue"] - fees) / UNITS.get(node.symbol, 10**8)}
        if spacing := SPACING.get(node.symbol):
            network.update(hashrate=difficulty * 2**32 / spacing, block_time=spacing)
        out = {
            "spec": "miningboard-pool-v1", "coin": node.symbol, "algorithm": "SHA-256d",
            "updated_at": iso(time.time()),
            "pool": {"hashrate": shares * self.difficulty * 2**32 / span,
                     "miners": len(set(payouts)), "workers": len(payouts),
                     "fee_percent": 2, "payout_scheme": self.shared.scheme if self.shared else "SOLO",
                     "blocks_found": len(ledger.blocks)},
            "network": network,
            "blocks": ledger.blocks[-20:][::-1],
        }
        if ledger.blocks:
            out["pool"]["last_block_at"] = iso(ledger.blocks[-1]["time"])
        if self.public:
            out["stratum"] = [{"url": f"stratum+tcp://{self.public}", "region": "eu", "tls": False}]
        return out

    def part(self, address):
        """What a miner would get if the pool found the next block now, and what it has already got."""
        template, address = self.node.usable(), same(address)
        if not template:
            return None
        payments = self.rewards.of(address, template["height"] - 1)
        workers = sum(same(name.split(".", 1)[0]) == address for name in self.miners.values() if name)
        if not payments and not workers and address not in map(same, self.shared.scripts):
            return {}
        now, unit = time.monotonic(), UNITS.get(self.node.symbol, 10**8)
        recent = sum(now - at <= WINDOW and same(name) == address for at, _, name in self.shares)
        total = {state: sum(p["amount"] for p in payments if p["state"] == state) / unit for state in ("paid", "growing")}
        reward = template["coinbasevalue"] - sum(amount for amount, _ in template.get("required_outputs", []))
        payees = self.shared.payees(self.block_difficulty(template))
        paid = {a: value for a, _, value in split(reward - reward // 50, payees)} if payees else {}
        work = {a: weight for a, _, weight in payees}
        def mine(table):
            return sum(value for name, value in table.items() if same(name) == address)

        return {"address": address, "scheme": self.shared.scheme, "coin": self.node.symbol,
                "share": mine(work) / (sum(work.values()) or 1), "next_payment": mine(paid) / unit,
                "workers": workers,
                "hashrate": recent * self.difficulty * 2**32 / max(60, min(WINDOW, now - BEGIN)),
                "paid": total["paid"], "growing": total["growing"], "mature": self.rewards.mature,
                "payments": [p | {"amount": p["amount"] / unit} for p in payments[:SHOWN]], "count": len(payments)}

    async def http(self, reader, writer):
        try:
            head = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), 5)
            method, path = head.split(b" ", 2)[:2]
            chains = {PATH + chain.node.symbol.encode(): chain for chain in (self.main, self.aux) if chain}
            known = chains.get(path.split(b"?")[0])
            stats = self.stats(known) if known and method in (b"GET", b"HEAD") else None
            if self.shared and path.startswith(PARTS):
                stats = self.part(unquote(path[len(PARTS):].decode("ascii")))
                known = stats is None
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


async def join(ledger, address):
    """Waits for the second node. The first coin goes on without it."""
    while ledger.fee is None:
        try:
            ledger.fee = await ledger.node.script(address)
        except Exception as e:
            print(ledger.node.symbol, "not ready:", repr(e)[:200], flush=True)
            await asyncio.sleep(10)
    await ledger.node.follow()


PATH = b"/api/v1/miningboard/"
PARTS = b"/api/v1/shares/"
BEGIN = time.monotonic()
running = set()


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--coin", choices=["BTC", "BCH", "XEC", "DGB", "PPC", "BXL", "LCC"], default="BTC")
    parser.add_argument("--scheme", choices=SCHEMES, default="SOLO", help="who a block pays")
    parser.add_argument("--nmc-rpc", type=int, help="Namecoin node, for merged mining with Bitcoin or BXL")
    parser.add_argument("--nmc-cookie", type=Path)
    parser.add_argument("--nmc-fee-address")
    parser.add_argument("--chain", choices=["main", "regtest"], default="main")
    parser.add_argument("--rpc", required=True, type=int)
    parser.add_argument("--cookie", type=Path, help="every coin but BXL")
    parser.add_argument("--fee-address", required=True)
    parser.add_argument("--folder", required=True, type=Path, help="keeps the blocks found")
    parser.add_argument("--port", type=int, default=3334)
    parser.add_argument("--http", type=int, default=39751)
    parser.add_argument("--public", help="host:port shown to miners")
    parser.add_argument("--door", action="store_true", help="miners only come through door.py")
    parser.add_argument("--difficulty", type=int, default=2048)
    args = parser.parse_args()
    if (args.cookie is None) != (args.coin == "BXL"):
        raise ValueError("Every coin but BXL needs a cookie")
    if args.scheme != "SOLO" and args.nmc_rpc:
        raise ValueError("Merged mining is solo only")
    node = (Bxl if args.coin == "BXL" else Node)(args.rpc, args.cookie, args.coin, args.chain)
    if args.coin != "BTC":
        await node.check()
    follow = [asyncio.create_task(node.follow())]
    main_chain, aux = Ledger(node, await node.script(args.fee_address), args.folder), None
    if args.nmc_rpc:
        if args.coin not in ("BTC", "BXL"):
            raise ValueError("Only Bitcoin and BXL are merged with Namecoin")
        other = Node(args.nmc_rpc, args.nmc_cookie, "NMC", args.chain)
        aux = Ledger(other, None, args.folder / "nmc")
        follow.append(asyncio.create_task(join(aux, args.nmc_fee_address)))
    pool = Pool(main_chain, aux, args)
    if pool.shared:
        follow.append(asyncio.create_task(pool.keep()))
    await node.template()
    stratum = await asyncio.start_server(pool.session, "127.0.0.1", args.port, limit=4096)
    http = await asyncio.start_server(pool.http, "127.0.0.1", args.http, limit=8192)
    print(args.coin, "ready at height", node.cached["height"], flush=True)
    stop = asyncio.Event()
    for name in (signal.SIGTERM, signal.SIGINT):
        asyncio.get_running_loop().add_signal_handler(name, stop.set)
    while not stop.is_set():
        try:
            await asyncio.wait_for(stop.wait(), 600)
        except TimeoutError:
            stats = pool.stats(pool.main)
            print(json.dumps(stats and stats["pool"]), "rejected", pool.rejected, flush=True)
    stratum.close()
    http.close()
    if running:
        await asyncio.wait(running, timeout=30)
    for task in follow:
        task.cancel()
    if pool.shared:
        pool.shared.save()


if __name__ == "__main__":
    asyncio.run(main())
