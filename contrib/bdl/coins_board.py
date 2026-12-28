"""Public figures of every coin of the pool, open or still syncing, on /api/v1/coins (loopback)."""
import base64
import http.client
import json
import os
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

DATA = Path.home() / ".local/share/bdl-multipool"
LIGHT = Path.home() / ".local/state"
FLORESTA = Path(os.environ.get("XDG_RUNTIME_DIR", "/run")) / "bdl-floresta-coins/cookie"
# Coin: node, cookie, HTTP port of its solo_pool.py. In the order they are synced.
COINS = {
    "BTC": (38332, FLORESTA, 39751),
    "NMC": (39907, DATA / "nmc/.cookie", 39751),
    "PPC": (39902, DATA / "ppc/.cookie", 3371),
    "DGB": (3386, LIGHT / "bdl-light-dgb/.cookie", 3372),
    "BCH": (3384, LIGHT / "bdl-light-bch/.cookie", 3373),
    "XEC": (3385, LIGHT / "bdl-light-xec/.cookie", 3374),
}
# HTTP ports of the PPLNS and PROP pools of each coin. Namecoin is merged with Bitcoin, in solo only.
SHARED = {"BXL": (3351, 3352), "BTC": (3353, 3354), "PPC": (3355, 3356),
          "DGB": (3357, 3358), "BCH": (3359, 3360), "XEC": (3361, 3362)}
BARS, AVERAGE, PERIOD, KEEP = 20, 100, 10, 90
board = {coin: {"coin": coin, "state": "waiting"} for coin in COINS}
modes = {coin: [] for coin in [*COINS, "BXL"]}


def ask(port, method, path, body=None, headers=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=8)
    try:
        conn.request(method, path, body, headers or {})
        response = conn.getresponse()
        return response.status, json.loads(response.read() or b"null")
    finally:
        conn.close()


class Coin:
    def __init__(self, coin):
        self.coin, (self.port, self.cookie, self.pool) = coin, COINS[coin]
        self.recent, self.spacing = [], None

    def call(self, method, *params):
        auth = base64.b64encode(self.cookie.read_bytes().strip()).decode("ascii")
        _, data = ask(self.port, "POST", "/", json.dumps(dict(id=1, method=method, params=params)),
                      {"Authorization": "Basic " + auth, "Content-Type": "application/json"})
        if data.get("error"):
            raise RuntimeError(data["error"])
        return data["result"]

    def header(self, block_hash):
        """Time and previous block. The raw header is local, Floresta fetches the block for the full one."""
        raw = bytes.fromhex(self.call("getblockheader", block_hash, False))
        return int.from_bytes(raw[68:72], "little"), raw[4:36][::-1].hex()

    def blocks(self):
        """Height and time of the last blocks, newest first. Asks only for the unknown ones."""
        height, tip = self.call("getblockcount"), self.call("getbestblockhash")
        known = {b["hash"]: i for i, b in enumerate(self.recent)}
        if tip in known or self.call("getblockhash", height) != tip:
            return
        fresh, block_hash = [], tip
        while block_hash not in known and len(fresh) < BARS:
            stamp, previous = self.header(block_hash)
            fresh.append(dict(hash=block_hash, height=height - len(fresh), time=stamp))
            block_hash = previous
        recent = (fresh + self.recent[known.get(block_hash, len(self.recent)):])[:BARS]
        old, _ = self.header(self.call("getblockhash", height - AVERAGE))
        self.recent, self.spacing = recent, max(0, recent[0]["time"] - old) / AVERAGE

    def read(self):
        out = {"coin": self.coin}
        info = self.call("getblockchaininfo")
        if info.get("initialblockdownload"):
            progress = min(info["verificationprogress"], .9999)
            return out | {"state": "syncing", "height": info["blocks"], "progress": round(progress, 4)}
        self.blocks()
        out |= {"state": "ready", "height": self.recent[0]["height"], "spacing": self.spacing,
                "blocks": [{k: b[k] for k in ("height", "time")} for b in self.recent]}
        try:
            status, pool = ask(self.pool, "GET", f"/api/v1/miningboard/{self.coin}")
        except OSError:  # Not open yet
            return out
        if status == 200:
            out |= {"state": "open", "pool": pool["pool"], "network": pool["network"]}
        return out

    def follow(self):
        good = 0
        while True:
            try:
                board[self.coin], good = self.read(), time.monotonic()
            except Exception as e:  # Stopped, or busy for a moment
                if good and time.monotonic() - good > KEEP:
                    print(self.coin, repr(e)[:200], flush=True)
                    board[self.coin], good = {"coin": self.coin, "state": "down"}, 0
            time.sleep(PERIOD)


def pool_mode(port, coin, scheme):
    """A pool without a public address is not open yet."""
    out = {"scheme": scheme, "state": "soon"}
    try:
        status, pool = ask(port, "GET", f"/api/v1/miningboard/{coin}")
    except (OSError, ValueError, http.client.HTTPException):
        return out
    if status == 200 and pool["pool"]["payout_scheme"] == scheme:
        out |= {k: pool["pool"][k] for k in ("workers", "hashrate", "blocks_found")}
        if pool.get("stratum"):
            out |= {"state": "open", "stratum": pool["stratum"][0]["url"]}
    return out


def follow_modes():
    while True:
        for coin in modes:
            solo = [pool_mode(COINS[coin][2], coin, "SOLO")] if coin in COINS else []
            modes[coin] = solo + [pool_mode(port, coin, scheme)
                                  for port, scheme in zip(SHARED.get(coin, ()), ("PPLNS", "PROP"))]
        time.sleep(PERIOD)


class Handler(BaseHTTPRequestHandler):
    timeout = 5

    def do_GET(self):
        known = self.path.split("?")[0] == "/api/v1/coins"
        body = json.dumps({"coins": list(board.values()), "modes": modes} if known else {"error": "not found"}).encode()
        self.send_response(200 if known else 404)
        self.send_header("Content-Type", "application/json")
        self.send_header("Cache-Control", "public, max-age=10" if known else "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    for name in COINS:
        threading.Thread(target=Coin(name).follow, daemon=True).start()
    threading.Thread(target=follow_modes, daemon=True).start()
    ThreadingHTTPServer(("127.0.0.1", 39752), Handler).serve_forever()
