# bdl-light

A small mining node for Bitcoin Cash, DigiByte and eCash, for machines that cannot run their full nodes.
It uses about 4 MB of memory and is ready a few seconds after its start.

It keeps the last 3000 headers and mines empty blocks. It checks the difficulty, the time and the
proof of work of every header itself, for the five algorithms of DigiByte too. It does not check
transactions: a block becomes the tip once 3 full nodes on different networks (4 for DigiByte)
have it in the chain that they checked. Without that many nodes, it gives no work.

On eCash, 32 % of each block goes to a fixed address and 10 % to a staker that changes with every
block. The node collects the proofs of stake from its peers and computes this winner. Over 250 real
blocks in December 2026 it was the paid one 240 times. It needs the proofs of 6 nodes first. Some proofs are only known by part of the nodes, and the network pays them or not for hours: the node reads the last block where such a proof came first, and does the same. Replayed on 500 blocks, this is right for 472 instead of 465. A block that pays someone else is likely to
be refused by the network, so about one block in 25 may be lost.

What it cannot do: collect fees (0.04 % of the reward on Bitcoin Cash and 0.002 % on DigiByte when
measured in December 2026), serve wallets, or resist someone who controls enough of the nodes that
it talks to. New consensus rules of a coin may need a new version.

`start/` holds trusted recent headers, checked from the last checkpoint of each official node.

    cargo test --release
    bdl-light --coin DGB --check headers.json      # {"height": first, "headers": [hex]}
    python3 ../light_test.py target/release/bdl-light   # regtest, needs the official nodes
