"""Test SHA-256d Litecoin Cash mining without sockets or coin nodes."""

import asyncio
import json
import tempfile
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import coins_board
import door
from solo_pool import Ledger, Node, Pool


class FakeNode(Node):
    def __init__(self, symbol):
        super().__init__(0, None, symbol, "main")
        self.calls = []
        self.reply = dict(version=0x20000000, previousblockhash="11" * 32, transactions=[],
                          height=1500000, coinbasevalue=50 * 10**8, bits="1d00ffff",
                          curtime=int(time.time()), mintime=0, target=f"{1:064x}")

    async def call(self, method, *params):
        self.calls.append((method, params))
        return {
            "getblockchaininfo": {"chain": "main", "initialblockdownload": False},
            "getblocktemplate": self.reply.copy(),
            "validateaddress": {"isvalid": True, "scriptPubKey": "0014" + "11" * 20},
        }[method]


class Writer:
    def __init__(self, reader):
        self.reader = reader

    def write(self, data):
        self.reader.feed_data(data)

    async def drain(self):
        pass

    def close(self):
        self.reader.feed_eof()


def streams():
    incoming, outgoing = asyncio.StreamReader(), asyncio.StreamReader()
    return (incoming, Writer(outgoing)), (outgoing, Writer(incoming))


class LccTest(unittest.IsolatedAsyncioTestCase):
    async def test_templates(self):
        for coin in ("LCC", "BTC"):
            node = FakeNode(coin)
            await node.fetch()
            options = {"rules": ["segwit"]}
            if coin == "LCC":
                options["powalgo"] = "sha256d"
            self.assertEqual(node.calls[-1], ("getblocktemplate", (options,)))
            node.reply["version"] |= 0x00ff0000
            if coin == "LCC":
                with self.assertRaisesRegex(ValueError, "not SHA256d"):
                    await node.fetch()
                self.assertEqual(node.cached["version"], 0x20000000)
            else:
                await node.fetch()
                self.assertEqual(node.cached["version"], 0x20ff0000)

    async def test_version_rolling(self):
        for coin, mask in (("LCC", "0000e000"), ("BTC", "1fffe000")):
            for through_door in (False, True):
                for early in (False, True):
                    with self.subTest(coin=coin, through_door=through_door, early=early):
                        await self.session(coin, mask, through_door, early)

    async def test_modes_without_version_rolling(self):
        for scheme in ("SOLO", "PPLNS", "PROP"):
            with self.subTest(scheme=scheme):
                await self.session("LCC", None, True, True, scheme)

    async def session(self, coin, mask, through_door, early, scheme="SOLO"):
        with tempfile.TemporaryDirectory() as root:
            folder, node = Path(root), FakeNode(coin)
            await node.fetch()
            args = SimpleNamespace(door=through_door, scheme=scheme, difficulty=1e-10, public=None, folder=folder)
            pool = Pool(Ledger(node, b"\x51", folder), None, args)
            routes = folder / "routes.json"
            routes.write_text(json.dumps({"default": "BTC", "routes": {"BTC": {"SOLO": 1}, coin: {scheme: 2}}}))
            upstream = []

            async def connect(host, port, **kwargs):
                self.assertEqual((host, port), ("127.0.0.1", 2))
                client, server = streams()
                upstream.append(asyncio.create_task(pool.session(*server)))
                return client

            (reader, writer), server = streams()
            number, messages = 0, []

            async def receive():
                message = json.loads(await asyncio.wait_for(reader.readline(), 2))
                messages.append(message)
                return message

            async def call(method, *params):
                nonlocal number
                number += 1
                writer.write(json.dumps(dict(id=number, method=method, params=params)).encode() + b"\n")
                while (reply := await receive())["id"] != number:
                    self.assertIsNone(reply["id"])
                return reply

            async def configure():
                reply = await call("mining.configure", ["version-rolling"], {"version-rolling.mask": "ffffffff"})
                self.assertIsNone(reply["error"])
                return reply["result"]

            session = door.Door(routes).session if through_door else pool.session
            with patch.object(door.asyncio, "open_connection", connect):
                task = asyncio.create_task(session(*server))
                try:
                    if mask and early:
                        expected = "1fffe000" if through_door else mask
                        self.assertEqual(await configure(), {"version-rolling": True, "version-rolling.mask": expected})
                    self.assertIsNone((await call("mining.subscribe", "test"))["error"])
                    user = "payout.rig"
                    self.assertIs((await call("mining.authorize", user, f"c={coin},m={scheme}"))["result"], True)
                    if mask and not early:
                        self.assertEqual(await configure(), {"version-rolling": True, "version-rolling.mask": mask})
                    while not any(m.get("method") == "mining.notify" for m in messages):
                        await receive()
                    notices = [m for m in messages if "method" in m]
                    expected = ["mining.set_difficulty", "mining.notify"]
                    if coin == "LCC" and through_door and early and mask:
                        expected.insert(0, "mining.set_version_mask")
                        self.assertEqual(notices[0], {"id": None, "method": "mining.set_version_mask", "params": [mask]})
                    self.assertEqual([m["method"] for m in notices], expected)
                    job = notices[-1]["params"]

                    async def submit(nonce, *bits):
                        return await call("mining.submit", user, job[0], "00000000", job[7], f"{nonce:08x}", *bits)

                    if mask:
                        forbidden = await submit(1, "00010000")
                        if coin == "LCC":
                            self.assertEqual(forbidden["error"], [20, "Invalid version mask", None])
                        else:
                            self.assertIs(forbidden["result"], True)
                        self.assertIs((await submit(2, "0000e000"))["result"], True)
                    hive = await submit(192)
                    if coin == "LCC":
                        self.assertEqual(hive["error"], [20, "Nonce reserved for Hive", None])
                    else:
                        self.assertIs(hive["result"], True)
                    if not mask:
                        self.assertIs((await submit(2))["result"], True)
                finally:
                    writer.close()
                    await asyncio.wait_for(task, 2)
                    await asyncio.wait_for(asyncio.gather(*upstream), 2)

    def test_rewards_addresses(self):
        for address in ("lcc1" + "q" * 38 + "a", "C" + "A" * 33, "C" + "a" * 33):
            with self.subTest(address=address), patch.object(coins_board, "ask", return_value=(404, None)) as ask:
                status, result = coins_board.rewards(address, "test")
                self.assertEqual((status, result["address"]), (200, address))
                self.assertEqual([call.args[0] for call in ask.call_args_list], [3363, 3364])


if __name__ == "__main__":
    unittest.main()
