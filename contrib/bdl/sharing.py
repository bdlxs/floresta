"""Splits a block between the miners of a pool, inside the block itself: the pool never holds their money.

PPLNS: according to the last shares, worth twice the work of a block, whoever finds it.
PROP: according to the shares since the last block of the pool.
"""
import json
import os
import time

SCHEMES = ("SOLO", "PPLNS", "PROP")
WINDOW = 2  # PPLNS, in blocks' worth of work
SPARE = 4  # Windows kept, in case the difficulty rises
SLICES = 200  # Parts of a window: shares are only counted by part
MINIMUM = 1_000  # Smallest payment, in the smallest unit of the coin
ROOM = 700  # Bytes of the block for the payments: about 20 miners
DEPTH = 100  # Blocks after which a block can't be replaced any more
KEPT = 2_000  # Blocks whose payments are remembered


def split(amount, payees):
    """[(address, script, weight)] -> [(address, script, value)], biggest first, worth exactly amount."""
    total = sum(weight for *_, weight in payees)
    kept, room = [], ROOM
    for address, script, weight in sorted(payees, key=lambda p: (-p[2], p[0])):
        room -= 9 + len(script)
        if kept and (room < 0 or amount * weight / total < MINIMUM):
            break
        kept.append((address, script, weight))
    total = sum(weight for *_, weight in kept) or 1  # Nobody has worked yet
    paid = [[address, script, int(amount * (weight / total))] for address, script, weight in kept]
    paid[0][2] += amount - sum(value for *_, value in paid)
    return [tuple(p) for p in paid]


def same(address):
    """One form for the addresses that can be written in several ways: with or without prefix, in capitals."""
    address = address.rsplit(":", 1)[-1]
    return address.lower() if address == address.upper() else address


class Rewards:
    """Remembers what each block of the pool has paid to each miner, for them to see."""

    def __init__(self, file, mature=DEPTH):
        self.file, self.mature, self.tip = file, mature, None
        self.blocks = json.loads(file.read_text()) if file.exists() else []

    def save(self):
        draft = self.file.with_suffix(".tmp")
        with draft.open("w") as out:
            json.dump(self.blocks, out)
            out.flush()
            os.fsync(out.fileno())
        os.replace(draft, self.file)

    def add(self, height, block_hash, paid):
        self.blocks.append(dict(height=height, hash=block_hash, time=int(time.time()), paid=paid, lost=False, done=False))
        del self.blocks[:-KEPT]
        self.save()

    async def follow(self, node, tip):
        """Another block may still replace ours, until its reward can be spent."""
        if tip == self.tip:
            return
        changed = False
        for block in [b for b in self.blocks if not b["done"] and b["height"] <= tip]:
            lost = await node.call("getblockhash", block["height"]) != block["hash"]
            done = tip - block["height"] + 1 >= self.mature
            changed |= (lost, done) != (block["lost"], block["done"])
            block["lost"], block["done"] = lost, done
        if changed:
            self.save()
        self.tip = tip

    def of(self, address, tip):
        """The payments of a miner, newest first."""
        out = []
        for block in reversed(self.blocks):
            if amount := sum(v for a, v in block["paid"].items() if same(a) == address):
                confirmations = self.mature if block["done"] else max(0, min(self.mature, tip - block["height"] + 1))
                out.append(dict(height=block["height"], hash=block["hash"], time=block["time"], amount=amount,
                                confirmations=confirmations,
                                state="lost" if block["lost"] else "paid" if block["done"] else "growing"))
        return out


class Shares:
    def __init__(self, scheme, file):
        self.scheme, self.file = scheme, file
        self.parts, self.scripts, self.rounds = [{}], {}, []
        self.round, self.dirty, self.cache = 0, False, None
        if file.exists():
            kept = json.loads(file.read_text())
            if kept["scheme"] != scheme:
                raise ValueError(f"{file} belongs to a {kept['scheme']} pool")
            self.parts, self.scripts, self.rounds = kept["parts"], kept["scripts"], kept["rounds"]

    def save(self):
        used = set().union(*self.parts, *(r["weights"] for r in self.rounds))
        self.scripts = {address: script for address, script in self.scripts.items() if address in used}
        draft = self.file.with_suffix(".tmp")
        with draft.open("w") as out:
            json.dump(dict(scheme=self.scheme, parts=self.parts, scripts=self.scripts, rounds=self.rounds), out)
            out.flush()
            os.fsync(out.fileno())
        os.replace(draft, self.file)
        self.dirty = False

    def add(self, address, script, weight, difficulty):
        """Counts a share. Both the weight and the difficulty of a block are in units of difficulty 1."""
        self.scripts[address], self.dirty = script.hex(), True
        if self.scheme == "PPLNS" and sum(self.parts[-1].values()) >= WINDOW * difficulty / SLICES:
            self.parts.append({})
            sums = [sum(part.values()) for part in self.parts]
            total = sum(sums)
            while total - sums[0] >= SPARE * WINDOW * difficulty:
                total -= sums.pop(0)
                self.parts.pop(0)
        self.parts[-1][address] = self.parts[-1].get(address, 0) + weight

    def weights(self, difficulty):
        """What each miner has done, for the next block. Refreshed every second."""
        key = self.round, difficulty
        if self.cache and self.cache[0] == key and time.monotonic() - self.cache[1] < 1:
            return self.cache[2]
        left = WINDOW * difficulty if self.scheme == "PPLNS" else float("inf")
        out = {}
        for part in reversed(self.parts):
            work = sum(part.values())
            if not work:
                continue
            scale = min(1, left / work)
            for address, weight in part.items():
                out[address] = out.get(address, 0) + weight * scale
            left -= work
            if left <= 0:
                break
        self.cache = key, time.monotonic(), out
        return out

    def payees(self, difficulty):
        return [(address, bytes.fromhex(self.scripts[address]), weight)
                for address, weight in self.weights(difficulty).items() if weight > 0]

    def close(self, height, block_hash, paid):
        """PROP: a block has paid this work. The later shares and the unpaid miners go on to the next one."""
        if self.scheme == "PROP":
            work = self.parts[0]
            for address, weight in paid.items():
                left = work.get(address, 0) - weight
                if left > 1e-9 * weight:
                    work[address] = left
                else:
                    work.pop(address, None)
            self.rounds.append(dict(height=height, hash=block_hash, weights=paid))
        self.cache = None
        self.save()

    async def settle(self, node, tip):
        """PROP: when another block has replaced ours, its work counts again."""
        for old in [r for r in self.rounds if r["height"] + DEPTH <= tip]:
            if await node.call("getblockhash", old["height"]) != old["hash"]:
                print(node.symbol, "block", old["height"], "was replaced: its shares count again", flush=True)
                for address, weight in old["weights"].items():
                    self.parts[0][address] = self.parts[0].get(address, 0) + weight
                self.round += 1
            self.rounds.remove(old)
            self.save()
