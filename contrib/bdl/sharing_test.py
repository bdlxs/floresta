"""Unit tests of sharing.py, and the addresses of BDLXS."""
import asyncio
import random
import tempfile
import unittest
from pathlib import Path

from sharing import DEPTH, MINIMUM, ROOM, Shares, split

A, B, C = ((name, bytes([0, 20]) + bytes([i]) * 20) for i, name in enumerate("abc"))


class Sharing(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.file = Path(folder.name) / "shares.json"

    def test_split_is_exact(self):
        rng = random.Random(1)
        for _ in range(300):
            amount = rng.choice([50_000, 4_900_000_000, 61_250_000_000_000])
            payees = [(str(n), bytes(rng.choice([22, 25, 34])), rng.random() ** 5 * 1e6 + 1e-9)
                      for n in range(rng.randint(1, 60))]
            paid = split(amount, payees)
            self.assertEqual(sum(value for *_, value in paid), amount)
            self.assertLessEqual(sum(9 + len(script) for _, script, _ in paid), ROOM)
            self.assertTrue(len(paid) == 1 or min(value for *_, value in paid) >= MINIMUM)
        self.assertEqual([p[2] for p in split(100_000, [(*A, 3.0), (*B, 1.0)])], [75_000, 25_000])

    def test_pplns_pays_the_last_window(self):
        shares = Shares("PPLNS", self.file)
        for _ in range(2000):
            shares.add(*A, 1, 1000)
        for _ in range(500):
            shares.add(*B, 1, 1000)
        work = shares.weights(1000)
        self.assertAlmostEqual(sum(work.values()), 2000)
        self.assertAlmostEqual(work["a"], 1500)
        shares.close(5, "x", work)  # A block changes nothing
        self.assertEqual(shares.weights(1000), work)
        self.assertGreater(sum(shares.weights(1200).values()), 2300)  # Harder blocks: older shares are back
        for _ in range(30_000):
            shares.add(*C, 1, 1000)
        self.assertEqual(set(shares.weights(1000)), {"c"})
        self.assertLess(len(shares.parts), 900)
        self.assertLess(sum(sum(part.values()) for part in shares.parts), 8100)
        shares.save()
        self.assertEqual(set(shares.scripts), {"c"})

    def test_prop_restarts_after_a_block(self):
        shares = Shares("PROP", self.file)
        shares.add(*A, 30, 1000)
        shares.add(*B, 10, 1000)
        shares.add(*C, 1, 1000)
        work = shares.weights(1000)
        self.assertEqual(work, {"a": 30, "b": 10, "c": 1})
        shares.add(*A, 5, 1000)  # After the template of the block
        shares.close(7, "ours", {"a": 30, "b": 10})
        self.assertEqual(shares.weights(1000), {"a": 5, "c": 1})  # c was too small to be paid
        again = Shares("PROP", self.file)
        self.assertEqual(again.weights(1000), {"a": 5, "c": 1})
        with self.assertRaises(ValueError):
            Shares("PPLNS", self.file)

        class Chain:
            symbol = "TEST"

            async def call(self, _, height):
                return "other"

        asyncio.run(again.settle(Chain(), 7 + DEPTH - 1))
        self.assertEqual(again.weights(1000), {"a": 5, "c": 1})
        asyncio.run(again.settle(Chain(), 7 + DEPTH))
        self.assertEqual(again.weights(1000), {"a": 35, "b": 10, "c": 1})
        self.assertEqual(again.rounds, [])

    def test_addresses(self):
        from solo_pool import segwit
        good = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4"
        self.assertEqual(segwit(good, "bc").hex(), "0014751e76e8199196d454941c45d1b3a323f1433bd6")
        self.assertEqual(segwit(good.upper(), "bc"), segwit(good, "bc"))
        for bad in (good[:-1] + "5", good.replace("w5", "W5"), good[:-3], "bc1", "", "tb" + good[2:], good + "é"):
            with self.assertRaises(ValueError, msg=bad):
                segwit(bad, "bc")


if __name__ == "__main__":
    unittest.main()
