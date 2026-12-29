# bdl-sv2

Lets Stratum V2 miners (Bitaxe, NerdAxe...) use a Stratum V1 pool. One V2 connection becomes one V1
connection, so the pool keeps its own rules, limits and accounts.

    bdl-sv2 KEY_FILE [--listen 127.0.0.1:3336] [--pool 127.0.0.1:3334]

- KEY_FILE is made at the first start, readable by its owner only. Keep a copy: miners know the pool by
  this key. The public key to give them is printed at the start.
- Standard and extended channels, one per connection.
- V2 has no password. The choice for `door.py` follows the user name: `ADDRESS.name/c=BXL,m=PPLNS`.
  Without it, the address tells the coin (`bxl1`, `dgb1`, `pc1`, `ecash:`, `bitcoincash:`), or else the
  pool chooses.
- The link to the pool is not encrypted: keep both on the same machine.
- Litecoin Cash (`lcc1`) is Stratum V1 only because V2 cannot signal its narrower version-rolling mask.

With `"sv2": PORT` in its settings, `door.py` recognises V2 on the common port and sends it here.

Trials: `cargo test`, and `../sv2_test.py` on regtest (`cargo build --release --examples` makes its miner).
