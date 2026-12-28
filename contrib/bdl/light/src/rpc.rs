//! The part of the JSON-RPC interface of full nodes that the pool uses. Loopback only.
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::chain::{Chain, Header, Refusal, check_body, parent};
use crate::coin::{Kind, block_hash, real_time_bits};
use crate::num::{Wide, hex, read_hash, show, unhex};
use crate::p2p::{Net, lock, unix};

const MAX_BODY: usize = 2_000_000;
/// The pool waits 10 seconds for an answer
const CONFIRM: Duration = Duration::from_secs(7);

type Answer = Result<Value, (i32, String)>;

fn error(code: i32, text: impl Into<String>) -> Answer {
    Err((code, text.into()))
}

fn base64(data: &[u8]) -> String {
    const SET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for part in data.chunks(3) {
        let word = part.iter().chain(&[0, 0]).take(3).fold(0u32, |n, &b| n << 8 | u32::from(b));
        for i in 0..4 {
            out.push(if i <= part.len() { SET[(word >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

pub fn serve(net: Arc<Net>, port: u16, folder: &Path) -> io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let mut secret = [0; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut secret)?;
    let cookie = format!("__cookie__:{}", hex(&secret));
    let (path, draft) = (folder.join(".cookie"), folder.join(".cookie.tmp"));
    let _ = fs::remove_file(&draft);
    fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&draft)?.write_all(cookie.as_bytes())?;
    fs::rename(draft, path)?;
    let expected = Arc::new(format!("Basic {}", base64(cookie.as_bytes())));
    let busy = Arc::new(AtomicUsize::new(0));
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if busy.load(Ordering::Relaxed) >= 64 {
                continue;
            }
            busy.fetch_add(1, Ordering::Relaxed);
            let (net, expected, busy) = (net.clone(), expected.clone(), busy.clone());
            thread::spawn(move || {
                let _ = session(&net, stream, &expected);
                busy.fetch_sub(1, Ordering::Relaxed);
            });
        }
    });
    Ok(())
}

fn session(net: &Net, stream: TcpStream, expected: &str) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(20)))?;
    stream.set_write_timeout(Some(Duration::from_secs(20)))?;
    let (mut input, mut out) = (BufReader::new(stream.try_clone()?), stream);
    loop {
        let (mut line, mut size, mut allowed, mut close) = (String::new(), 0, false, false);
        if input.by_ref().take(8192).read_line(&mut line)? == 0 {
            return Ok(());
        }
        for _ in 0..64 {
            line.clear();
            input.by_ref().take(8192).read_line(&mut line)?;
            let Some((name, value)) = line.trim_end().split_once(':') else { break };
            let value = value.trim();
            match name.to_ascii_lowercase().as_str() {
                "content-length" => size = value.parse().unwrap_or(usize::MAX),
                "authorization" => allowed = value == expected,
                "connection" => close = value.eq_ignore_ascii_case("close"),
                _ => {}
            }
        }
        if !allowed || size > MAX_BODY {
            let status = if allowed { "413 Payload Too Large" } else { "401 Unauthorized" };
            return write!(out, "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
        let mut body = vec![0; size];
        input.read_exact(&mut body)?;
        let request: Value = serde_json::from_slice(&body).unwrap_or_default();
        let list = request["params"].as_array().cloned().unwrap_or_default();
        let answer = call(net, request["method"].as_str().unwrap_or(""), &list);
        let (result, error) = match answer {
            Ok(value) => (value, Value::Null),
            Err((code, message)) => (Value::Null, json!({"code": code, "message": message})),
        };
        let status = if error.is_null() { "200 OK" } else { "500 Internal Server Error" };
        let text = json!({"result": result, "error": error, "id": request["id"]}).to_string();
        write!(out, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}", text.len())?;
        if close {
            return Ok(());
        }
    }
}

fn call(net: &Net, method: &str, params: &[Value]) -> Answer {
    let text = |i: usize| params.get(i).and_then(Value::as_str);
    match method {
        "getblockchaininfo" => {
            let synced = net.synced();
            let chain = lock(&net.chain);
            let (top, past) = (chain.top().past(), chain.past(&chain.tip));
            Ok(json!({
                "chain": if chain.coin.test { "regtest" } else { "main" },
                "blocks": top.height, "headers": top.height, "bestblockhash": show(&chain.tip),
                "difficulty": difficulty(top.bits), "mediantime": Chain::min_time(&past) - 1, "time": top.time,
                "verificationprogress": if synced { 1.0 } else { 0.0 }, "initialblockdownload": !synced, "pruned": true,
            }))
        }
        "getbestblockhash" => Ok(show(&lock(&net.chain).tip).into()),
        "getblockcount" => Ok(lock(&net.chain).top().height.into()),
        "getconnectioncount" => Ok(net.connections().into()),
        "getnetworkinfo" => Ok(json!({"version": 100, "subversion": "/BDL-light:0.1.0/", "connections": net.connections()})),
        "help" => Ok("A header-only node for miners".into()),
        "getblockhash" => {
            let height = params.first().and_then(Value::as_u64).and_then(|h| u32::try_from(h).ok());
            match height.and_then(|h| lock(&net.chain).at_height(h)) {
                Some(hash) => Ok(show(&hash).into()),
                None => error(-8, "Block height out of range"),
            }
        }
        "getblockheader" => {
            let chain = lock(&net.chain);
            let Some(entry) = text(0).and_then(read_hash).and_then(|h| chain.get(&h)) else {
                return error(-5, "Block not found");
            };
            if params.get(1) == Some(&Value::Bool(false)) {
                return Ok(hex(&entry.header).into());
            }
            let past = entry.past();
            Ok(json!({"height": past.height, "version": past.version, "time": past.time, "bits": format!("{:08x}", past.bits),
                "difficulty": difficulty(past.bits), "previousblockhash": show(&parent(&entry.header))}))
        }
        "validateaddress" => {
            let address = text(0).unwrap_or("");
            Ok(match lock(&net.chain).coin.script(address) {
                Some(script) => json!({"isvalid": true, "address": address, "scriptPubKey": hex(&script)}),
                None => json!({"isvalid": false}),
            })
        }
        "getstakingreward" => {
            let (chain, stakes) = (lock(&net.chain), lock(&net.stakes));
            let Some((hash, entry)) = text(0).and_then(read_hash).and_then(|h| Some((h, chain.get(&h)?))) else {
                return error(-5, "Block not found");
            };
            match stakes.winner(&hash, entry.past().time, chain.coin.quorum) {
                Some(script) => Ok(json!({"script": hex(script), "proofs": stakes.len()})),
                None => error(-32603, "Unable to retrieve the staking reward winner"),
            }
        }
        "getblocktemplate" => template(net),
        "submitblock" => match text(0).and_then(unhex) {
            Some(raw) => submit(net, raw),
            None => error(-22, "Block decode failed"),
        },
        _ => error(-32601, "Method not found"),
    }
}

fn difficulty(bits: u32) -> f64 {
    let one = Wide::from_bits(0x1d00_ffff).map_or(0.0, Wide::to_f64);
    Wide::from_bits(bits).map_or(0.0, |target| one / target.to_f64())
}

fn template(net: &Net) -> Answer {
    if !net.synced() {
        return error(-10, "Not enough nodes confirm the last block");
    }
    let chain = lock(&net.chain);
    let past = chain.past(&chain.tip);
    let (height, min) = (past[0].height + 1, Chain::min_time(&past));
    let Some(bits) = chain.next_bits() else { return error(-1, "Unknown difficulty") };
    let target = Wide::from_bits(bits).expect("our own rules");
    let mut out = json!({
        "version": chain.coin.version(), "previousblockhash": show(&chain.tip), "transactions": [], "coinbaseaux": {},
        "coinbasevalue": chain.coin.subsidy(height), "target": target.show(), "mintime": min, "curtime": min.max(unix()),
        "mutable": ["time", "transactions", "prevblock"], "noncerange": "00000000ffffffff", "bits": format!("{bits:08x}"),
        "height": height, "sigoplimit": 80000, "sizelimit": 1_000_000,
    });
    if chain.coin.kind == Kind::Dgb {
        out["pow_algo"] = "sha256d".into();
    }
    if let Some((amount, script)) = chain.coin.fund(height) {
        out["minerfund"] = json!({"script": hex(&script), "amount": amount});
    }
    if chain.coin.stakes() {
        let stakes = lock(&net.stakes);
        let Some(script) = stakes.winner(&chain.tip, past[0].time, chain.coin.quorum) else {
            return error(-10, "The staking winner is not known yet");
        };
        out["stakingrewards"] = json!({"script": hex(script), "amount": chain.coin.subsidy(height) / 10});
        let seen: Vec<u32> = chain.back(&chain.tip, 17).iter().map(|e| e.seen).collect();
        let next = real_time_bits(past[0].bits, &seen, unix()).unwrap_or(bits);
        out["rtt"] = json!({"nexttarget": format!("{next:08x}")});
    }
    Ok(out)
}

/// Null once enough nodes have our block in their chain.
fn submit(net: &Net, raw: Vec<u8>) -> Answer {
    let Some(header) = raw.get(..80).and_then(|h| Header::try_from(h).ok()) else {
        return error(-22, "Block decode failed");
    };
    let hash = block_hash(&header);
    let symbol = {
        let mut chain = lock(&net.chain);
        if chain.confirmed(&hash) {
            return Ok("duplicate".into());
        }
        let Some(height) = chain.get(&parent(&header)).map(|e| e.height + 1) else {
            return Ok("prev-blk-not-found".into());
        };
        if !chain.coin.is_sha256d(crate::chain::le32(&header)) {
            return Ok("bad-algo".into());
        }
        if let Err(why) = check_body(&chain.coin, height, &raw) {
            return Ok(why.into());
        }
        match chain.add(&header, unix()) {
            Ok(_) => {}
            Err(Refusal::Invalid(why)) => return Ok(why.into()),
            Err(other) => return Ok(format!("{other:?}").into()),
        }
        if lock(&net.mined).get(&hash).is_none() {
            chain.own(&hash);
        }
        chain.select();
        chain.coin.symbol
    };
    lock(&net.mined).add(hash, raw.clone());
    let sent = net.publish(&raw);
    eprintln!("{symbol} block {} sent to {sent} nodes", show(&hash));
    let start = Instant::now();
    while start.elapsed() < CONFIRM {
        thread::sleep(Duration::from_millis(300));
        net.survey();
        thread::sleep(Duration::from_millis(200));
        if lock(&net.chain).confirmed(&hash) {
            eprintln!("{symbol} block {} confirmed by the network", show(&hash));
            return Ok(Value::Null);
        }
    }
    error(-25, "Not confirmed by enough nodes yet")
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_padding() {
        for (raw, text) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg==")] {
            assert_eq!(super::base64(raw.as_bytes()), text);
        }
    }
}
