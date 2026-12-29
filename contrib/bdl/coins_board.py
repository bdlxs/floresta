"""Public figures of every coin of the pool, open or still syncing, on /api/v1/coins (loopback).

/api/v1/rewards/ADDRESS gathers what a miner has earned in the PPLNS and PROP pools."""
import base64
import http.client
import json
import os
import re
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import quote, unquote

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
    "LCC": (39903, DATA / "lcc/.cookie", 3375),
}
# HTTP ports of the PPLNS and PROP pools of each coin. Namecoin is merged with Bitcoin, in solo only.
SHARED = {"BXL": (3351, 3352), "BTC": (3353, 3354), "PPC": (3355, 3356),
          "DGB": (3357, 3358), "BCH": (3359, 3360), "XEC": (3361, 3362), "LCC": (3363, 3364)}
BARS, AVERAGE, PERIOD, KEEP = 20, 100, 10, 90
board = {coin: {"coin": coin, "state": "waiting"} for coin in COINS}
modes = {coin: [] for coin in [*COINS, "BXL"]}


def ask(port, method, path, body=None, headers=None, timeout=8):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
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


# What the address looks like tells which coins to ask
SHAPES = [(re.compile(shape), coins) for shape, coins in (
    (r"bxl1[a-z0-9]{39,59}", ["BXL"]), (r"bc1[a-z0-9]{39,59}", ["BTC"]), (r"dgb1[a-z0-9]{39,59}", ["DGB"]),
    (r"pc1[a-z0-9]{39,59}", ["PPC"]), (r"(bitcoincash:)?[qp][a-z0-9]{41}", ["BCH"]), (r"(ecash:)?[qp][a-z0-9]{41}", ["XEC"]),
    (r"[13][1-9A-HJ-NP-Za-km-z]{25,34}", ["BTC", "BCH", "XEC"]), (r"[DS][1-9A-HJ-NP-Za-km-z]{25,34}", ["DGB"]),
    (r"[Pp][1-9A-HJ-NP-Za-km-z]{25,34}", ["PPC"]), (r"C[1-9A-HJ-NP-Za-km-z]{25,34}", ["LCC"]),
    (r"lcc1[a-z0-9]{39,59}", ["LCC"]))]
EACH, ALL, FRESH = 30, 600, 10  # Questions a minute for a visitor and for everyone, seconds an answer is kept
busy, lock, answers, asked = threading.Semaphore(4), threading.Lock(), {}, {"minute": 0}


def allowed(visitor):
    """The pools come first: visitors can't take their time."""
    with lock:
        minute = int(time.monotonic() // 60)
        if asked["minute"] != minute:
            asked.clear()
            asked["minute"] = minute
        for who, most in ((visitor, EACH), (None, ALL)):
            asked[who] = asked.get(who, 0) + 1
            if asked[who] > most:
                return False
        return True


def rewards(address, visitor):
    """HTTP status and body."""
    if not address.startswith("C") and address == address.upper():
        address = address.lower()
    coins = [coin for shape, known in SHAPES if shape.fullmatch(address) for coin in known]
    if not coins:
        return 404, {"error": "unknown address"}
    now = time.monotonic()
    with lock:
        for old in [a for a, (at, _) in answers.items() if now - at > FRESH]:
            del answers[old]
        if address in answers:
            return 200, answers[address][1]
    if not allowed(visitor) or not busy.acquire(timeout=2):
        return 429, {"error": "busy"}
    try:
        out = {"address": address, "pools": [], "unavailable": []}
        for coin in coins:
            for port, scheme in zip(SHARED[coin], ("PPLNS", "PROP")):
                try:
                    status, part = ask(port, "GET", "/api/v1/shares/" + quote(address, safe=""), timeout=3)
                except (OSError, ValueError, http.client.HTTPException):
                    status = 503
                if status == 200:
                    out["pools"].append(part)
                elif status != 404:
                    out["unavailable"].append(f"{coin} {scheme}")
    finally:
        busy.release()
    with lock:
        answers[address] = time.monotonic(), out
    return 200, out


class Handler(BaseHTTPRequestHandler):
    timeout = 5

    def do_GET(self):
        path, status, out = self.path.split("?")[0], 404, {"error": "not found"}
        if path == "/api/v1/coins":
            status, out = 200, {"coins": list(board.values()), "modes": modes}
        elif path.startswith("/api/v1/rewards/"):
            status, out = rewards(unquote(path.rsplit("/", 1)[1]), self.headers.get("CF-Connecting-IP", ""))
        known, body = status == 200, json.dumps(out).encode()
        self.send_response(status)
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
