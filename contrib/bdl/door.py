"""One public port for every pool: door.py ROUTES.json --port PORT

The miner picks its coin and payout mode in the password, "c=PPC,m=PPLNS". Any other password means
solo, on the coin named in "default". ROUTES.json is read for each miner:
{"default": "BTC", "routes": {"BTC": {"SOLO": 3334}, "PPC": {"SOLO": 3343, "PPLNS": 3344}}}

The choice comes last in the handshake, so the door answers the beginning itself, then replays it
to the pool (started with --door, and reachable through the door only).

XMRig speaks another protocol, that starts with "login": it always goes to BXL RANDOMX.

The same port also takes, when ROUTES.json has them:
- "tls": {"cert": "FILE", "key": "FILE"}: Stratum V1 over TLS. A renewed certificate is used at once.
- "sv2": PORT of bdl-sv2, which translates Stratum V2 and comes back here;
- "electrum": PORT of the BXL Electrum server, for wallets: they start with "server.version".
"""
import argparse
import asyncio
import json
import re
import secrets
import socket
import ssl
from pathlib import Path

from solo_pool import MASK, word

MAX_WAITING, MAX_MINERS = 100, 1000
MAX_CPUS = 10  # The public relay has few places: keep most of them for the other miners
MAX_WALLETS = 8  # Same reason
HELLO = 20  # Seconds to log in
SILENCE = 3600  # Seconds without a word from the miner before it is dropped
LINE = 4096


def choose(password, table):
    """The port of the pool that the password asks for."""
    text = password if isinstance(password, str) else ""
    asked = {k.lower(): v.upper() for k, v in re.findall(r"(?:^|[,;\s])([cCmM])=([A-Za-z0-9]{1,8})(?=$|[,;\s])", text)}
    coin, mode = asked.get("c", table["default"]), asked.get("m", "SOLO")
    port = table["routes"].get(coin, {}).get(mode)
    if not port or mode == "RANDOMX":  # Processors come in with "login", where they are counted
        raise ValueError(f"{coin} {mode} is not open")
    return port


async def first_bytes(sock):
    """What a new miner says first, left in place for whoever reads the connection."""
    loop = asyncio.get_running_loop()
    while True:
        ready = loop.create_future()
        loop.add_reader(sock, lambda: ready.done() or ready.set_result(None))
        try:
            await ready
        finally:
            loop.remove_reader(sock)
        start = sock.recv(2, socket.MSG_PEEK)
        if len(start) != 1:
            return start
        await asyncio.sleep(.05)


def protocol(start):
    if start == b"\x16\x03":
        return "tls"
    # The start of Stratum V2 is random. One time in 10,000 it looks like something else: the miner tries again
    return "v1" if start[:1].isspace() or start[:1] == b"{" and start[1:] in (b'"', b" ") else "sv2"


class Door:
    def __init__(self, file):
        self.file, self.waiting, self.miners, self.cpus, self.wallets = file, 0, 0, 0, 0
        self.tls = self.tls_from = None

    def secure(self, files):
        """The TLS settings, read again when the certificate changes."""
        version = files["cert"], files["key"], Path(files["cert"]).stat().st_mtime_ns, Path(files["key"]).stat().st_mtime_ns
        if version != self.tls_from:
            context = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
            try:
                context.load_cert_chain(files["cert"], files["key"])
            except OSError:  # Half written, or damaged: the previous one still works
                if not self.tls:
                    raise
                return self.tls
            self.tls, self.tls_from = context, version
        return self.tls

    async def welcome(self, sock):
        """A new connection: finds out what the miner speaks."""
        writer, loop = None, asyncio.get_running_loop()
        if self.waiting >= MAX_WAITING or self.miners >= MAX_MINERS:
            sock.close()
            return
        self.waiting += 1
        try:
            async with asyncio.timeout(HELLO):
                start = await first_bytes(sock)
                table = json.loads(self.file.read_text())
                kind = protocol(start) if start else None
                if not kind or kind != "v1" and kind not in table:
                    return
                reader = asyncio.StreamReader(limit=LINE)
                context = self.secure(table["tls"]) if kind == "tls" else None
                link = asyncio.StreamReaderProtocol(reader)
                transport, _ = await loop.connect_accepted_socket(lambda: link, sock, ssl=context)
                writer = asyncio.StreamWriter(transport, link, reader, loop)
        except (OSError, ValueError, KeyError, TimeoutError):  # TLS errors are OSErrors
            return
        finally:
            self.waiting -= 1
            if not writer:
                sock.close()
        await self.session(reader, writer, table["sv2"] if kind == "sv2" else None)

    async def session(self, reader, writer, direct=None):
        if self.waiting >= MAX_WAITING or self.miners >= MAX_MINERS:
            writer.close()
            return
        self.waiting += 1
        pool = None
        try:
            try:
                if direct:
                    pool = *await asyncio.open_connection("127.0.0.1", direct, limit=65536), None
                else:
                    pool = await asyncio.wait_for(self.hello(reader, writer), HELLO)
            finally:
                self.waiting -= 1
            if pool:
                self.miners += 1
                try:
                    copies = [asyncio.create_task(copy(reader, pool[1], SILENCE)),
                              asyncio.create_task(copy(pool[0], writer, None))]
                    _, left = await asyncio.wait(copies, return_when=asyncio.FIRST_COMPLETED)
                    for task in left:
                        task.cancel()
                    await asyncio.gather(*copies, return_exceptions=True)
                finally:
                    self.miners -= 1
                    self.leave(pool[2])
        except (OSError, ValueError, TypeError, KeyError, AttributeError, IndexError, TimeoutError):
            pass
        finally:
            writer.close()
            if pool:
                pool[1].close()

    def leave(self, kind):
        if kind:
            setattr(self, kind, getattr(self, kind) - 1)

    async def enter(self, kind, most, port, closed):
        """A guest that takes one of a few places. The session gives it back."""
        if getattr(self, kind) >= most:
            raise ValueError(f"Too many {'processors' if kind == 'cpus' else 'wallets'} here, try again later")
        if not port:
            raise ValueError(closed)
        setattr(self, kind, getattr(self, kind) + 1)  # Before the wait, or many could pass at once
        try:
            return *await asyncio.open_connection("127.0.0.1", port, limit=65536), kind
        except BaseException:
            self.leave(kind)
            raise

    async def hello(self, reader, writer):
        """Returns the connection to the pool once the miner has logged in."""
        extra, agent, configure = secrets.token_hex(4), None, None

        async def answer(message, result=None, error=None):
            writer.write(json.dumps({"id": message.get("id"), "result": result, "error": error}).encode() + b"\n")
            await writer.drain()

        while line := await reader.readline():
            message = json.loads(line)
            method, params = message["method"], message.get("params") or []
            if method in ("login", "server.version") and agent is None:
                table = json.loads(self.file.read_text())
                try:
                    if method == "login":
                        port = table["routes"].get("BXL", {}).get("RANDOMX")
                        pool = await self.enter("cpus", MAX_CPUS, port, "BXL RANDOMX is not open")
                    else:
                        pool = await self.enter("wallets", MAX_WALLETS, table.get("electrum"), "Electrum is not open")
                except (ValueError, OSError) as e:
                    await answer(message, error={"code": -1, "message": str(e) if type(e) is ValueError else "Pool unavailable"})
                    return None
                pool[1].write(line)
                return pool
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
                    return *pool, None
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
    door, sessions = Door(args.routes), set()
    with socket.create_server(("127.0.0.1", args.port), backlog=100) as server:
        server.setblocking(False)
        print("Door open on port", args.port, flush=True)
        while True:
            try:
                sock, _ = await asyncio.get_running_loop().sock_accept(server)
            except OSError as e:  # Too many open files
                print("Door:", repr(e)[:200], flush=True)
                await asyncio.sleep(1)
                continue
            sock.setblocking(False)
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            task = asyncio.create_task(door.welcome(sock))
            sessions.add(task)
            task.add_done_callback(sessions.discard)


if __name__ == "__main__":
    asyncio.run(main())
