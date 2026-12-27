"""Read-only BTC comparison. Never log credentials, RPC responses or exceptions."""
import base64
import http.client
import json
import os
from pathlib import Path


class RpcError(RuntimeError):
    """Only propagate the numeric code, never the server's response body."""


def rpc(port, cookie, method, *args):
    auth = base64.b64encode(cookie.read_bytes().strip()).decode("ascii")
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        conn.request("POST", "/", json.dumps(dict(method=method, params=args, id=1)),
                     {"Authorization": "Basic " + auth, "Content-Type": "application/json"})
        response = conn.getresponse()
        data = json.load(response)
        if data.get("error"):
            raise RpcError(data["error"]["code"])
        if response.status != 200 or data["id"] != 1:
            raise RuntimeError(method)
        return data["result"]
    finally:
        conn.close()


def compare(core, floresta, chain="main"):
    tips = []
    for node in (core, floresta):
        info = node("getblockchaininfo")
        if info["chain"] != chain or info["initialblockdownload"] is not False:
            raise SystemExit("Unexpected chain or initial sync")
        if info["headers"] != info["blocks"]:
            raise SystemExit("Validation behind headers")
        tip = info["bestblockhash"]
        if len(tip) != 64 or node("getblockhash", info["blocks"]) != tip:
            raise SystemExit("Chain changed during check")
        tips.append((info["blocks"], tip))
    if tips[0] != tips[1]:
        raise SystemExit("Different BTC tips, check sync and reorgs")
    return tips[0][0]


if __name__ == "__main__":
    from functools import partial

    try:
        core = partial(rpc, 8332, Path.home() / "bitcoin-mainnet/.cookie")
        observer = partial(rpc, 38332, Path(os.environ["XDG_RUNTIME_DIR"]) / "bdl-floresta/cookie")
        height = compare(core, observer)
        if min(core("getconnectioncount"), observer("getconnectioncount")) < 1:
            raise SystemExit("Missing peers")
        print("BTC tips agree at height", height)
    except Exception:
        raise SystemExit("Local RPC, cookie or response unavailable") from None
