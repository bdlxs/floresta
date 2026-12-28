"""One public port for every pool: door.py ROUTES.json --port PORT

The miner picks its coin and payout mode in the password, "c=PPC,m=PPLNS". Any other password means
solo, on the coin named in "default". ROUTES.json is read for each miner:
{"default": "BTC", "routes": {"BTC": {"SOLO": 3334}, "PPC": {"SOLO": 3343, "PPLNS": 3344}}}

The choice comes last in the handshake, so the door answers the beginning itself, then replays it
to the pool (started with --door, and reachable through the door only).

XMRig speaks another protocol, that starts with "login": it always goes to BXL RANDOMX.
"""
import argparse
import asyncio
import json
import re
import secrets
from pathlib import Path

from solo_pool import MASK, word

MAX_WAITING, MAX_MINERS = 100, 1000
MAX_CPUS = 10  # The public relay has few places: keep most of them for the other miners
HELLO = 20  # Seconds to log in
SILENCE = 3600  # Seconds without a word from the miner before it is dropped
LINE = 4096


def choose(password, table):
    """The port of the pool that the password asks for."""
    text = password if isinstance(password, str) else ""
    asked = {k.lower(): v.upper() for k, v in re.findall(r"(?:^|[,;\s])([cCmM])=([A-Za-z0-9]{1,8})(?=$|[,;\s])", text)}
    coin, mode = asked.get("c", table["default"]), asked.get("m", "SOLO")
    port = table["routes"].get(coin, {}).get(mode)
    if not port:
        raise ValueError(f"{coin} {mode} is not open")
    return port


class Door:
    def __init__(self, file):
        self.file, self.waiting, self.miners, self.cpus = file, 0, 0, 0

    async def session(self, reader, writer):
        if self.waiting >= MAX_WAITING or self.miners >= MAX_MINERS:
            writer.close()
            return
        self.waiting += 1
        pool = None
        try:
            try:
                pool = await asyncio.wait_for(self.hello(reader, writer), HELLO)
            finally:
                self.waiting -= 1
            if pool:
                self.miners += 1
                self.cpus += pool[2]
                try:
                    copies = [asyncio.create_task(copy(reader, pool[1], SILENCE)),
                              asyncio.create_task(copy(pool[0], writer, None))]
                    _, left = await asyncio.wait(copies, return_when=asyncio.FIRST_COMPLETED)
                    for task in left:
                        task.cancel()
                    await asyncio.gather(*copies, return_exceptions=True)
                finally:
                    self.miners -= 1
                    self.cpus -= pool[2]
        except (OSError, ValueError, TypeError, KeyError, AttributeError, IndexError, TimeoutError):
            pass
        finally:
            writer.close()
            if pool:
                pool[1].close()

    async def hello(self, reader, writer):
        """Returns the connection to the pool once the miner has logged in."""
        extra, agent, configure = secrets.token_hex(4), None, None

        async def answer(message, result=None, error=None):
            writer.write(json.dumps({"id": message.get("id"), "result": result, "error": error}).encode() + b"\n")
            await writer.drain()

        while line := await reader.readline():
            message = json.loads(line)
            method, params = message["method"], message.get("params") or []
            if method == "login" and agent is None:
                try:
                    if self.cpus >= MAX_CPUS:
                        raise ValueError("Too many processors here, try again later")
                    port = choose("c=BXL,m=RANDOMX", json.loads(self.file.read_text()))
                    pool = await asyncio.open_connection("127.0.0.1", port, limit=65536)
                except (ValueError, OSError) as e:
                    await answer(message, error={"code": -1, "message": str(e) if type(e) is ValueError else "Pool unavailable"})
                    return None
                pool[1].write(line)
                return *pool, True
            if method == "mining.subscribe":
                agent = str(params[0])[:64] if params else ""
                await answer(message, [[["mining.notify", extra]], extra, 4])
            elif method == "mining.configure":
                mask = 0
                if "version-rolling" in params[0]:
                    mask = word(params[1].get("version-rolling.mask", "ffffffff")) & MASK
                configure = [["version-rolling"], {"version-rolling.mask": f"{mask:08x}"}] if mask else None
                await answer(message, {"version-rolling": bool(mask), "version-rolling.mask": f"{mask:08x}"})
            elif method == "mining.authorize" and agent is not None:
                try:
                    port = choose(params[1] if params[1:] else "", json.loads(self.file.read_text()))
                    pool = await asyncio.open_connection("127.0.0.1", port, limit=65536)
                except (ValueError, OSError) as e:
                    await answer(message, error=[24, str(e) if type(e) is ValueError else "Pool unavailable", None])
                    return None
                try:
                    replay = [("mining.subscribe", [agent, extra])] + [("mining.configure", configure)] * bool(configure)
                    for method, params in replay:
                        pool[1].write(json.dumps({"id": 0, "method": method, "params": params}).encode() + b"\n")
                        reply = json.loads(await pool[0].readline())
                        if reply["error"] or method == "mining.subscribe" and reply["result"][1] != extra:
                            raise ValueError("The pool did not follow the door")
                    pool[1].write(line)
                    return *pool, False
                except BaseException:
                    pool[1].close()
                    raise
            else:
                await answer(message, error=[20, "Unsupported request", None])
        return None


async def copy(reader, writer, silence):
    while data := await asyncio.wait_for(reader.read(65536), silence):
        writer.write(data)
        await asyncio.wait_for(writer.drain(), 10)


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("routes", type=Path)
    parser.add_argument("--port", type=int, required=True)
    args = parser.parse_args()
    choose("", json.loads(args.routes.read_text()))
    server = await asyncio.start_server(Door(args.routes).session, "127.0.0.1", args.port, limit=LINE)
    print("Door open on port", args.port, flush=True)
    async with server:
        await server.serve_forever()


if __name__ == "__main__":
    asyncio.run(main())
