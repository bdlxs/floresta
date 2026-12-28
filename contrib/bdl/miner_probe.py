"""A tiny CPU miner for miner_trial.py, written from the Stratum protocol, not from the pool.

Start the trial with --difficulty 0.0001: a real miner uses 2048 or more.
"""
import argparse
import hashlib
import json
import socket
import struct
import time

DIFF_ONE = 0xffff << 208


def sha256d(data):
    return hashlib.sha256(hashlib.sha256(data).digest()).digest()


class Miner:
    def __init__(self, host, port, user, password="x"):
        self.file = socket.create_connection((host, port), 30).makefile("rwb")
        self.last, self.job, self.jobs, self.difficulty = 0, None, 0, 1
        self.extra1 = self.call("mining.subscribe", "probe")["result"][1]
        options = {"version-rolling.mask": "1fffe000"}
        assert self.call("mining.configure", ["version-rolling"], options)["result"]["version-rolling"]
        assert self.call("mining.authorize", user, password)["result"] is True
        self.user = user
        while self.job is None:
            self.read()

    def read(self):
        message = json.loads(self.file.readline())
        if message.get("method") == "mining.notify":
            self.job, self.jobs = message["params"], self.jobs + 1
        elif message.get("method") == "mining.set_difficulty":
            self.difficulty = message["params"][0]
        return message

    def call(self, method, *params):
        self.last += 1
        request = dict(id=self.last, method=method, params=params)
        self.file.write(json.dumps(request).encode() + b"\n")
        self.file.flush()
        while (message := self.read()).get("id") != self.last:
            pass
        return message

    def share(self, extra2, rolled=0):
        """Returns the parameters of a share that meets the difficulty."""
        job, previous, left, right, branch, version, bits, now, _ = self.job
        root = sha256d(bytes.fromhex(left + self.extra1 + extra2 + right))
        for node in branch:
            root = sha256d(root + bytes.fromhex(node))
        swapped = b"".join(bytes.fromhex(previous)[i:i + 4][::-1] for i in range(0, 32, 4))
        header = struct.pack("<I", int(version, 16) | rolled) + swapped + root
        header += struct.pack("<II", int(now, 16), int(bits, 16))
        start, target = hashlib.sha256(header), DIFF_ONE / self.difficulty
        for nonce in range(2**32):
            state = start.copy()
            state.update(struct.pack("<I", nonce))
            if int.from_bytes(hashlib.sha256(state.digest()).digest(), "little") <= target:
                share = [self.user, job, extra2, now, f"{nonce:08x}"]
                return share + ([f"{rolled:08x}"] if rolled else [])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=3335)
    parser.add_argument("--address", required=True)
    parser.add_argument("--seconds", type=int, default=45)
    args = parser.parse_args()
    miner = Miner("127.0.0.1", args.port, args.address + ".probe")
    end, count, delays, stale = time.monotonic() + args.seconds, 0, [], 0
    while time.monotonic() < end or count < 3:
        share = miner.share(f"{count:08x}", (count % 2) << 13)
        begin = time.monotonic()
        answer = miner.call("mining.submit", *share)
        delays.append(time.monotonic() - begin)
        if answer["result"] is not True:
            assert miner.job[0] != share[1], ("fresh share refused", answer)
            stale += 1
            continue
        count += 1
        if count == 1:
            assert miner.call("mining.submit", *share)["error"], "duplicate accepted"
            wrong = share[:4] + [f"{int(share[4], 16) ^ 1:08x}"]
            assert miner.call("mining.submit", *wrong)["error"], "weak share accepted"
    delays.sort()
    print(f"OK, {count} shares accepted, {stale} stale, {miner.jobs} jobs,",
          f"answers: median {delays[len(delays) // 2] * 1e3:.1f} ms, max {delays[-1] * 1e3:.0f} ms")


if __name__ == "__main__":
    main()
