"""One auxiliary Namecoin chain. The miner and pool are paid on each chain."""
import struct


def commitment(child_header, digest):
    # Height zero in the auxiliary Merkle tree: one chain and nonce zero.
    return bytes.fromhex("fabe6d6d") + digest(child_header)[::-1] + struct.pack("<II", 1, 0)


def auxpow(header, coinbase, branch, compact):
    # Legacy CMerkleTx hashBlock and index, no chain siblings, index 0.
    return (coinbase + bytes(32) + compact(len(branch)) + b"".join(branch)
            + bytes(4) + b"\x00" + bytes(4) + header)
