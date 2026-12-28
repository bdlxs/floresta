# bdl-light

A small mining node for Bitcoin Cash and DigiByte, for machines that cannot run their full nodes.
It uses about 4 MB of memory and is ready a few seconds after its start.

It keeps the last 3000 headers and mines empty blocks. It checks the difficulty, the time and the
proof of work of every header itself, for the five algorithms of DigiByte too. It does not check
transactions: a block becomes the tip once 3 full nodes on different networks (4 for DigiByte)
have it in the chain that they checked. Without that many nodes, it gives no work.

What it cannot do: collect fees (0.04 % of the reward on Bitcoin Cash and 0.002 % on DigiByte when
measured in December 2026), serve wallets, or resist someone who controls enough of the nodes that
it talks to. New consensus rules of a coin may need a new version.

`start/` holds trusted recent headers, checked from the last checkpoint of each official node.

    cargo test --release
    bdl-light --coin DGB --check headers.json      # {"height": first, "headers": [hex]}
    python3 ../light_test.py target/release/bdl-light   # regtest, needs the official nodes
