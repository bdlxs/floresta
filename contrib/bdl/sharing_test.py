"""Unit tests of sharing.py, and the addresses of BDLXS."""
import argparse
import asyncio
import random
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

from sharing import DEPTH, MINIMUM, ROOM, Rewards, Shares, split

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

    def test_rewards(self):
        """What each block has paid, until it is final or replaced."""
        class Chain:
            symbol, hashes = "BXL", {5: "x", 7: "y"}

            async def call(self, method, height):
                return self.hashes[height]

        rewards = Rewards(self.file)
        rewards.add(5, "x", {"ecash:qa": 60, "qa": 1, "b": 39})
        rewards.add(7, "y", {"QA": 10})
        self.assertEqual([(p["amount"], p["confirmations"], p["state"]) for p in rewards.of("qa", 7)],
                         [(10, 1, "growing"), (61, 3, "growing")])
        Chain.hashes[7] = "z"
        asyncio.run(rewards.follow(Chain(), 8))
        self.assertEqual([p["state"] for p in rewards.of("qa", 8)], ["lost", "growing"])
        Chain.hashes[7] = "y"  # The chain comes back to our block
        asyncio.run(rewards.follow(Chain(), 9))
        self.assertEqual([p["state"] for p in rewards.of("qa", 9)], ["growing", "growing"])
        asyncio.run(rewards.follow(Chain(), 5 + DEPTH - 1))
        again = Rewards(self.file)
        self.assertEqual([p["state"] for p in again.of("qa", 5 + DEPTH)], ["growing", "paid"])
        self.assertEqual(again.of("c", 9), [])

    def test_rewards_page(self):
        import coins_board as board
        me, seen = "bxl1q" + "a" * 38, []

        def ask(port, method, path, timeout):
            seen.append(port)
            if port == 3352:
                raise OSError
            return 200, {"coin": "BXL"}

        with mock.patch.object(board, "ask", ask):
            self.assertEqual(board.rewards("../x", "v")[0], 404)
            self.assertEqual(board.rewards(me.upper(), "v"), (200, {
                "address": me, "pools": [{"coin": "BXL"}], "unavailable": ["BXL PROP"]}))
            board.rewards(me, "v")
            self.assertEqual(seen, [3351, 3352])  # The second answer was kept
            codes = [board.rewards(me[:-2] + "qpzry9x8"[i // 8] + "qpzry9x8"[i % 8], "v")[0] for i in range(40)]
            self.assertEqual((codes[0], codes[-1]), (200, 429))
            self.assertEqual(board.rewards("ecash:q" + "a" * 41, "w")[0], 200)
            self.assertEqual(seen[-2:], list(board.SHARED["XEC"]))

    def test_door_knows_what_miners_speak(self):
        """V1, V1 over TLS and V2 on one port, and only what the settings allow."""
        import json
        import ssl
        import subprocess

        import door

        for start, kind in ((b'{"', "v1"), (b"{ ", "v1"), (b"\n{", "v1"), (b"\x16\x03", "tls"), (b"{\x90", "sv2"), (b"\x02\x88", "sv2")):
            self.assertEqual(door.protocol(start), kind, start)
        folder = self.file.parent
        files = [str(folder / name) for name in ("cert.pem", "key.pem")]

        def certificate(name):
            subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes",
                            "-days", "2", "-subj", "/CN=" + name, "-addext", "subjectAltName=DNS:" + name,
                            "-out", files[0], "-keyout", files[1]], check=True, capture_output=True)

        async def run():
            routes, hello = folder / "routes.json", b'{"id":1,"method":"login","params":{}}\n'

            async def pool(reader, writer):
                writer.write(b"pool " + await reader.readline())
                await reader.read()
                writer.close()

            behind = await asyncio.start_server(pool, "127.0.0.1", 0)
            port = behind.sockets[0].getsockname()[1]
            table = {"default": "BTC", "routes": {"BTC": {"SOLO": 1}, "BXL": {"RANDOMX": port}}}
            routes.write_text(json.dumps(table))
            front = door.Door(routes)
            with door.socket.create_server(("127.0.0.1", 0)) as server:
                server.setblocking(False)

                async def accept():
                    while True:
                        sock, _ = await asyncio.get_running_loop().sock_accept(server)
                        sock.setblocking(False)
                        tasks.append(asyncio.create_task(front.welcome(sock)))

                tasks = [asyncio.create_task(accept())]

                async def ask(words, name=None):
                    context = ssl.create_default_context(cafile=files[0]) if name else None
                    reader, writer = await asyncio.open_connection(*server.getsockname(), ssl=context, server_hostname=name)
                    try:
                        for part in words:
                            writer.write(part)
                            await writer.drain()
                            await asyncio.sleep(.1)
                        return await asyncio.wait_for(reader.readline(), 5)
                    except ConnectionError:
                        return b""
                    finally:
                        writer.close()

                certificate("one.test")
                self.assertEqual(await ask([hello]), b"pool " + hello)
                self.assertEqual(await ask([hello[:1], hello[1:]]), b"pool " + hello)  # In two parts
                self.assertEqual(await ask([b"\x88\x01\n"]), b"")  # V2 is not open
                with self.assertRaises(OSError):
                    await ask([hello], "one.test")
                routes.write_text(json.dumps(table | {"sv2": port, "tls": {"cert": files[0], "key": files[1]}}))
                self.assertEqual(await ask([b"\x88\x01\n"]), b"pool \x88\x01\n")
                self.assertEqual(await ask([hello], "one.test"), b"pool " + hello)
                certificate("two.test")  # Renewed, without a restart
                self.assertEqual(await ask([hello], "two.test"), b"pool " + hello)
                Path(files[1]).write_text("damaged")  # The previous one still works
                self.assertEqual(await ask([hello], "two.test"), b"pool " + hello)
                self.assertEqual(await ask([hello]), b"pool " + hello)
                await asyncio.sleep(.3)
                self.assertEqual((front.waiting, front.miners, front.cpus), (0, 0, 0))
                for task in tasks:
                    task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)
            behind.close()

        asyncio.run(run())

    def test_door_for_processors(self):
        """XMRig's own protocol goes to RandomX as it is, for a limited number of miners."""
        import json

        import door

        async def run():
            routes = self.file.parent / "routes.json"
            seen = []

            async def pool(reader, writer):
                seen.append(await reader.readline())
                writer.write(b"work\n")
                await reader.read()
                writer.close()

            async def login():
                reader, writer = await asyncio.open_connection("127.0.0.1", port)
                writer.write(hello)
                return await asyncio.wait_for(reader.readline(), 5), writer

            hello = b'{"id":1,"jsonrpc":"2.0","method":"login","params":{"login":"bxl1q.pc","pass":"x","algo":["rx/0"]}}\n'
            behind = await asyncio.start_server(pool, "127.0.0.1", 0)
            table = {"default": "BTC", "routes": {"BTC": {"SOLO": 1}, "BXL": {}}}
            routes.write_text(json.dumps(table))
            front = door.Door(routes)
            server = await asyncio.start_server(front.session, "127.0.0.1", 0, limit=door.LINE)
            port = server.sockets[0].getsockname()[1]
            closed, writer = await login()
            self.assertEqual(json.loads(closed)["error"], {"code": -1, "message": "BXL RANDOMX is not open"})
            writer.close()
            table["routes"]["BXL"]["RANDOMX"] = behind.sockets[0].getsockname()[1]
            routes.write_text(json.dumps(table))
            for password in ("c=BXL,m=RANDOMX", "m=randomx,c=bxl"):
                with self.assertRaises(ValueError):
                    door.choose(password, table)
            rush = await asyncio.gather(*(login() for _ in range(door.MAX_CPUS + 5)))
            miners = [m for m in rush if m[0] == b"work\n"]
            self.assertEqual(len(miners), door.MAX_CPUS)
            self.assertEqual(seen, [hello] * door.MAX_CPUS)
            refused, writer = await login()
            self.assertIn("Too many processors", json.loads(refused)["error"]["message"])
            writer.close()
            # Wallets have their own places, even when the processors have none left
            hello = b'{"jsonrpc":"2.0","method":"server.version","id":0,"params":["StackWallet","1.4"]}\n'
            closed, writer = await login()
            self.assertEqual(json.loads(closed)["error"]["message"], "Electrum is not open")
            writer.close()
            table["electrum"] = table["routes"]["BXL"]["RANDOMX"]
            routes.write_text(json.dumps(table))
            rush = await asyncio.gather(*(login() for _ in range(door.MAX_WALLETS + 3)))
            wallets = [m for m in rush if m[0] == b"work\n"]
            self.assertEqual((len(wallets), front.wallets, front.cpus), (door.MAX_WALLETS,) * 2 + (door.MAX_CPUS,))
            self.assertEqual(seen[door.MAX_CPUS:], [hello] * door.MAX_WALLETS)
            refused, writer = await login()
            self.assertIn("Too many wallets", json.loads(refused)["error"]["message"])
            writer.close()
            for _, w in wallets:
                w.close()
            await asyncio.sleep(.3)
            self.assertEqual((front.wallets, front.miners), (0, door.MAX_CPUS))
            hello = seen[0]
            miners[0][1].close()
            await asyncio.sleep(.3)
            self.assertEqual((front.cpus, front.miners), (door.MAX_CPUS - 1,) * 2)
            again, writer = await login()
            self.assertEqual(again, b"work\n")
            for _, w in miners + [(None, writer)]:
                w.close()
            await asyncio.sleep(.3)
            self.assertEqual((front.cpus, front.miners, front.waiting), (0, 0, 0))
            behind.close()
            closed, writer = await login()
            self.assertEqual(json.loads(closed)["error"]["message"], "Pool unavailable")
            self.assertEqual(front.cpus, 0)
            writer.close()
            server.close()

        asyncio.run(run())

    def test_door(self):
        """The password picks the pool, which gives work and counts shares as if there was no door."""
        import json

        import door
        import solo_pool
        from miner_probe import Miner

        table = {"default": "BTC", "routes": {"BTC": {"SOLO": 1}, "PPC": {"SOLO": 2, "PROP": 3}}}
        for password, port in (("x", 1), ("", 1), (None, 1), ("c=BTC", 1), ("c=ppc", 2), ("c=PPC,m=prop", 3),
                               ("m=PROP;c=PPC", 3), ("d=5,c=PPC", 2), ("abc=PPC", 1)):
            self.assertEqual(door.choose(password, table), port, password)
        for password in ("c=DOGE", "m=PPLNS", "c=PPC,m=PPLNS", "c=default"):
            with self.assertRaises(ValueError, msg=password):
                door.choose(password, table)

        def scenario(port):
            for password, name, pool in (("x", "a.x", 0), ("c=BXL,m=PROP", "b.x", 1)):
                miner = Miner("127.0.0.1", port, name, password)
                self.assertIsNone(miner.call("mining.submit", *miner.share("00000001"))["error"])
                self.assertEqual([len(p.miners) for p in pools], [pool == 0, pool == 1])
                self.assertEqual(len(pools[pool].shares), 1)
                miner.file.close()
                time.sleep(.6)
                self.assertEqual([len(p.miners) for p in pools], [0, 0])
            with self.assertRaises((AssertionError, OSError, ValueError)):
                Miner("127.0.0.1", port, "a.x", "c=PPC")

        async def run():
            folder = self.file.parent
            pools.extend(solo_pool.Pool(self.ledger(), None, argparse.Namespace(
                difficulty=1e-5, public=None, door=True, scheme=scheme, folder=folder)) for scheme in ("SOLO", "PROP"))
            servers = [await asyncio.start_server(pool.session, "127.0.0.1", 0) for pool in pools]
            solo, prop = (server.sockets[0].getsockname()[1] for server in servers)
            routes = folder / "routes.json"
            routes.write_text(json.dumps({"default": "BTC", "routes": {"BTC": {"SOLO": solo}, "BXL": {"PROP": prop}}}))
            entry = await asyncio.start_server(door.Door(routes).session, "127.0.0.1", 0, limit=door.LINE)
            await asyncio.to_thread(scenario, entry.sockets[0].getsockname()[1])
            for server in (entry, *servers):
                server.close()

        pools = []
        asyncio.run(asyncio.wait_for(run(), 40))

    @staticmethod
    def ledger():
        class Node:
            symbol, network = "BXL", "regtest"
            cached = dict(version=0x20000000, previousblockhash="11" * 32, transactions=[], height=500,
                          coinbasevalue=50 * 10**8, bits="1b00ffff", curtime=int(time.time()), mintime=0,
                          target=f"{0xffff << 192:064x}")

            def usable(self):
                return self.cached

            async def template(self):
                return self.cached

            async def script(self, address):
                return bytes([0, 20]) + address[:1].encode() * 20

        class Fee:
            node, fee, blocks = Node(), bytes(22), []

        return Fee()

    def test_old_splits_are_refused(self):
        """A miner can't stay on a job that pays it better while it earns new shares."""
        import solo_pool
        from miner_probe import Miner

        def scenario(port):
            def fresh(miner):
                old = miner.job[0]
                while miner.job[0] == old:
                    miner.read()

            def answer(miner, share):
                return (miner.call("mining.submit", *share)["error"] or [0])[0]

            a, b = (Miner("127.0.0.1", port, name) for name in ("a.x", "b.x"))
            alone, other = b.share("00000001"), a.share("00000001")  # b's job pays only b
            self.assertIn("62" * 20, b.job[3])
            self.assertEqual(answer(a, other), 0)
            fresh(a)  # The same work under another name: it only counts once
            self.assertEqual(answer(a, [other[0], a.job[0], *other[2:]]), 22)
            fresh(b)
            self.assertTrue(b.job[8])
            self.assertNotIn("62" * 20, b.job[3])  # Only a has worked
            self.assertEqual(answer(b, alone), 21)
            first, second = b.share("00000002"), b.share("00000003")
            fresh(b)
            self.assertFalse(b.job[8])
            self.assertEqual(answer(b, first), 0)  # It has just been replaced
            time.sleep(solo_pool.GRACE + .1)
            self.assertEqual(answer(b, second), 21)
            self.assertEqual(answer(b, b.share("00000004")), 0)

        async def run():
            args = argparse.Namespace(difficulty=1e-5, public=None, door=False, scheme="PROP", folder=self.file.parent)
            pool = solo_pool.Pool(self.ledger(), None, args)
            server = await asyncio.start_server(pool.session, "127.0.0.1", 0)
            async with server:
                await asyncio.to_thread(scenario, server.sockets[0].getsockname()[1])
                self.assertEqual(set(pool.shared.parts[0]), {"a", "b"})
                self.assertAlmostEqual(pool.shared.parts[0]["b"] / pool.shared.parts[0]["a"], 2)

        with mock.patch.multiple(solo_pool, REFRESH=2, GRACE=.5):
            asyncio.run(asyncio.wait_for(run(), 40))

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
