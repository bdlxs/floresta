//! A light node for solo miners: it only keeps the last headers, and mines empty blocks.
//!
//! It checks the difficulty, the time and the proof of work of each header itself, and leaves the
//! transactions to full nodes: a block counts once several independent ones have it in their chain.
mod address;
mod chain;
mod coin;
mod num;
mod p2p;
mod pow;
mod qubit;
mod rpc;
mod stake;

use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;
use std::{env, fs, process};

use coin::Coin;
use serde_json::Value;

const USAGE: &str = "bdl-light --coin BCH|DGB|XEC --folder DIR --rpc PORT [--chain main|regtest] [--start FILE] [--peer HOST:PORT]...
bdl-light --coin BCH|DGB|XEC --check FILE";

fn main() {
    if let Err(why) = start() {
        eprintln!("{why}");
        process::exit(1);
    }
}

fn start() -> Result<(), String> {
    let (mut symbol, mut test, mut folder, mut port) = (String::new(), false, None, None);
    let (mut first, mut check, mut peers) = (None, None, Vec::<SocketAddr>::new());
    let mut args = env::args().skip(1);
    while let Some(name) = args.next() {
        let value = args.next().ok_or(USAGE)?;
        match name.as_str() {
            "--coin" => symbol = value,
            "--chain" => test = match value.as_str() { "main" => false, "regtest" => true, _ => return Err(USAGE.into()) },
            "--folder" => folder = Some(PathBuf::from(value)),
            "--rpc" => port = Some(value.parse::<u16>().map_err(|_| USAGE)?),
            "--start" => first = Some(value),
            "--check" => check = Some(value),
            "--peer" => peers.extend(value.to_socket_addrs().map_err(|e| format!("{value}: {e}"))?.next()),
            _ => return Err(USAGE.into()),
        }
    }
    let coin = Coin::new(&symbol, test).ok_or(USAGE)?;
    let read = |path: String| fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"));
    let parse = |text: &str| serde_json::from_str::<Value>(text).map_err(|e| e.to_string());
    if let Some(path) = check {
        println!("{}", chain::replay(coin, &parse(&read(path)?)?)?);
        return Ok(());
    }
    let (folder, port) = (folder.ok_or(USAGE)?, port.ok_or(USAGE)?);
    let text = match (first, coin.kind) {
        (Some(path), _) => read(path)?,
        (None, _) if test => return Err("--start is needed on regtest".into()),
        (None, coin::Kind::Bch) => include_str!("../start/bch.json").into(),
        (None, coin::Kind::Dgb) => include_str!("../start/dgb.json").into(),
        (None, coin::Kind::Xec) => include_str!("../start/xec.json").into(),
    };
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let chain = chain::Chain::load(coin, &parse(&text)?, Some(folder.join("headers.json")))?;
    eprintln!("{symbol} starts at block {}", chain.top().height);
    let net = Arc::new(p2p::Net::new(chain, peers));
    rpc::serve(net.clone(), port, &folder).map_err(|e| format!("Port {port}: {e}"))?;
    net.run();
    Ok(())
}
