//! bdl-sv2 KEY_FILE [--listen IP:PORT] [--pool IP:PORT]

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bdl_sv2::messages::*;
use bdl_sv2::work::{Job, hex, login, reason, target, unhex};
use bdl_sv2::{key, noise};
use noise_sv2::{NoiseDecryptor, NoiseEncryptor};
use secp256k1::Keypair;
use serde_json::{Value, json};

const MAX_MINERS: usize = 200;
const HELLO: Duration = Duration::from_secs(20); // To log in
const MAX_MESSAGE: usize = 2048; // From a miner
const MASK: u32 = 0x1fff_e000; // Version bits that a miner may change (BIP 320)
const JOBS: usize = 16; // Older ones are refused by the pool anyway
const MAX_WAITING: usize = 1000; // Shares without an answer
// Some miners mistake channel 0 for no channel
const GROUP: u32 = 1;
const ID: u32 = 2;
const REQUIRES_WORK_SELECTION: u32 = 2;

fn bad(what: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, what)
}

/// The connection to the pool, in Stratum V1.
struct Pool {
    lines: BufReader<TcpStream>,
    out: TcpStream,
}

impl Pool {
    fn call(&mut self, id: u64, method: &str, params: Value) -> io::Result<()> {
        writeln!(self.out, "{}", json!({"id": id, "method": method, "params": params}))
    }

    fn read(&mut self) -> io::Result<Value> {
        let mut line = String::new();
        if self.lines.read_line(&mut line)? == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        serde_json::from_str(&line).map_err(io::Error::other)
    }
}

/// What the pool answered to the login.
struct Account {
    prefix: Vec<u8>,
    size: usize,
    mask: u32,
    early: Vec<Value>, // Messages that came with the answers
}

fn narrows_mask(negotiated: u32, announced: &Value) -> bool {
    announced.as_str().and_then(|mask| u32::from_str_radix(mask, 16).ok()).is_some_and(|mask| negotiated & !mask != 0)
}

fn log_in(pool: &mut Pool, agent: &str, user: &str, password: &str) -> io::Result<Account> {
    let mut account = Account { prefix: vec![], size: 0, mask: 0, early: vec![] };
    let options = json!([["version-rolling"], {"version-rolling.mask": hex(&MASK.to_be_bytes())}]);
    let steps = [
        ("mining.configure", options),
        ("mining.subscribe", json!([agent])),
        ("mining.authorize", json!([user, password])),
    ];
    for (id, (method, params)) in (1..).zip(steps) {
        pool.call(id, method, params)?;
        let answer = loop {
            let message = pool.read()?;
            if message["id"] == id && message["method"].is_null() {
                break message;
            }
            account.early.push(message);
        };
        let result = &answer["result"];
        match id {
            1 if result["version-rolling"] == true => {
                let mask = result["version-rolling.mask"].as_str().and_then(|m| u32::from_str_radix(m, 16).ok());
                account.mask = mask.unwrap_or(0) & MASK;
            }
            2 => {
                account.prefix = result[1].as_str().and_then(unhex).ok_or_else(|| bad("subscription"))?;
                account.size =
                    result[2].as_u64().filter(|s| (1..=16).contains(s)).ok_or_else(|| bad("extranonce"))? as usize;
                if account.prefix.len() > 32 {
                    return Err(bad("extranonce"));
                }
            }
            3 if result != true => return Err(bad(answer["error"][1].as_str().unwrap_or("refused"))),
            _ => {}
        }
    }
    Ok(account)
}

/// What the miner knows, and the way to write to it.
struct Miner {
    stream: TcpStream,
    cipher: NoiseEncryptor,
    extended: bool,
    request: u32,
    account: Account,
    difficulty: f64,
    told: Option<f64>, // Difficulty that the miner knows. None: the channel is not open yet
    block: Option<([u8; 32], u32)>,
    jobs: VecDeque<(u32, Job, Vec<u8>)>,
    last: u32,
    waiting: HashMap<u64, u32>, // Shares sent to the pool: V1 number -> V2 number
}

impl Miner {
    fn send(&mut self, frame: Vec<u8>) -> io::Result<()> {
        noise::send(&mut self.stream, &mut self.cipher, &frame)
    }

    fn relay(&mut self, message: &Value) -> io::Result<()> {
        match message["method"].as_str() {
            Some("mining.set_difficulty") => {
                let wanted = message["params"][0].as_f64().filter(|d| *d > 0.0 && d.is_finite());
                self.difficulty = wanted.ok_or_else(|| bad("difficulty"))?;
                Ok(())
            }
            Some("mining.set_version_mask") if narrows_mask(self.account.mask, &message["params"][0]) => {
                let why = "stratum-v1-only";
                if self.told.is_none() {
                    self.send(Out::default().u32(self.request).short(why.as_bytes()).frame(OPEN_ERROR))?;
                }
                Err(bad(why))
            }
            Some("mining.notify") => self.work(Job::read(&message["params"]).ok_or_else(|| bad("job"))?),
            Some(_) => Ok(()),
            None => match message["id"].as_u64().and_then(|id| self.waiting.remove(&id)) {
                Some(share) if message["result"] == true => {
                    let worth = self.told.unwrap_or(1.0).max(1.0) as u64;
                    self.send(Out::default().u32(ID).u32(share).u32(1).u64(worth).frame(SUBMIT_OK))
                }
                Some(share) => self.refuse(share, reason(&message["error"])),
                None => Ok(()),
            },
        }
    }

    fn refuse(&mut self, share: u32, why: &str) -> io::Result<()> {
        self.send(Out::default().u32(ID).u32(share).short(why.as_bytes()).frame(SUBMIT_ERROR))
    }

    fn work(&mut self, job: Job) -> io::Result<()> {
        let limit = target(self.difficulty);
        match self.told {
            None => {
                let start = Out::default().u32(self.request).u32(ID).raw(&limit);
                let frame = if self.extended {
                    start.u16(self.account.size as u16).short(&self.account.prefix).u32(GROUP).frame(OPEN_EXTENDED_OK)
                } else {
                    // The header is all it sees: the rest of the coinbase is ours to choose
                    let whole = [&self.account.prefix[..], &vec![0; self.account.size]].concat();
                    start.short(&whole).u32(GROUP).frame(OPEN_STANDARD_OK)
                };
                self.send(frame)?;
            }
            Some(told) if told != self.difficulty => {
                self.send(Out::default().u32(ID).raw(&limit).frame(SET_TARGET))?;
            }
            _ => {}
        }
        self.told = Some(self.difficulty);

        self.last = self.last.wrapping_add(1);
        let block = Some((job.previous, job.bits));
        let new_block = self.block != block;
        let start = Out::default().u32(ID).u32(self.last);
        // A job for the next block waits for its previous hash, without a time
        let start = if new_block { start.u8(0) } else { start.u8(1).u32(job.time) }.u32(job.version);
        let mut extra = vec![0; self.account.size];
        let frame = if self.extended {
            let mut out = start.u8((self.account.mask != 0).into()).u8(job.branch.len() as u8);
            for hash in &job.branch {
                out = out.raw(hash);
            }
            out.long(&job.left).long(&job.right).frame(NEW_EXTENDED_JOB)
        } else {
            // Another number for each job: never the same work twice
            let number = u128::from(self.last).to_be_bytes();
            let size = extra.len();
            extra.copy_from_slice(&number[16 - size..]);
            start.raw(&job.root(&[&self.account.prefix[..], &extra].concat())).frame(NEW_JOB)
        };
        self.send(frame)?;
        if new_block {
            let out = Out::default().u32(ID).u32(self.last).raw(&job.previous).u32(job.time).u32(job.bits);
            self.send(out.frame(NEW_PREV_HASH))?;
            self.block = block;
        }
        self.jobs.push_back((self.last, job, extra));
        if self.jobs.len() > JOBS {
            self.jobs.pop_front();
        }
        Ok(())
    }

    /// A share: the parameters for the pool, or why it is refused.
    fn share(
        &self,
        id: u32,
        nonce: u32,
        time: u32,
        version: u32,
        extra: Option<&[u8]>,
    ) -> Result<Vec<String>, &'static str> {
        let (_, job, ours) = self.jobs.iter().find(|(known, ..)| *known == id).ok_or("invalid-job-id")?;
        let mask = self.account.mask;
        if (version ^ job.version) & !mask != 0 {
            return Err("invalid-share");
        }
        let extra = extra.unwrap_or(ours);
        if extra.len() != self.account.size {
            return Err("bad-extranonce-size");
        }
        let mut out = vec![job.id.clone(), hex(extra), format!("{time:08x}"), format!("{nonce:08x}")];
        if mask != 0 {
            out.push(format!("{:08x}", version & mask));
        }
        Ok(out)
    }
}

/// A miner that must have finished by `end`, however slowly it sends.
struct Hurry<'a> {
    stream: &'a TcpStream,
    end: Instant,
}

impl Read for Hurry<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buffer)
    }
}

impl Write for Hurry<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// The first two messages. Returns the kind of channel, its request number, the name and the device.
fn open(
    stream: &mut Hurry,
    out: &mut NoiseEncryptor,
    input: &mut NoiseDecryptor,
) -> io::Result<(bool, u32, String, String)> {
    let short = || bad("short message");
    let (kind, raw) = noise::receive(stream, input, MAX_MESSAGE)?;
    if kind != SETUP {
        return Err(bad("no setup"));
    }
    let mut m = In(&raw);
    let (protocol, oldest, newest) =
        (m.u8().ok_or_else(short)?, m.u16().ok_or_else(short)?, m.u16().ok_or_else(short)?);
    let flags = m.u32().ok_or_else(short)?;
    m.short().ok_or_else(short)?;
    m.u16().ok_or_else(short)?;
    let device: String = String::from_utf8_lossy(m.short().ok_or_else(short)?)
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(24)
        .collect();
    let refused = match () {
        () if protocol != 0 => Some("unsupported-protocol"),
        () if oldest > 2 || newest < 2 => Some("protocol-version-mismatch"),
        () if flags & REQUIRES_WORK_SELECTION != 0 => Some("unsupported-feature-flags"),
        () => None,
    };
    if let Some(why) = refused {
        let frame = Out::default().u32(flags & REQUIRES_WORK_SELECTION).short(why.as_bytes()).frame(SETUP_ERROR);
        noise::send(stream, out, &frame)?;
        return Err(bad(why));
    }
    noise::send(stream, out, &Out::default().u16(2).u32(0).frame(SETUP_OK))?;

    let (kind, raw) = noise::receive(stream, input, MAX_MESSAGE)?;
    if kind != OPEN_STANDARD && kind != OPEN_EXTENDED {
        return Err(bad("no channel"));
    }
    let mut m = In(&raw);
    let request = m.u32().ok_or_else(short)?;
    let name = String::from_utf8(m.short().ok_or_else(short)?.to_vec()).map_err(|_| bad("name"))?;
    Ok((kind == OPEN_EXTENDED, request, name, device))
}

fn serve(mut stream: TcpStream, key: Keypair, pool: &str) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut hurry = Hurry { stream: &stream, end: Instant::now() + HELLO };
    let (mut out, mut input) = noise::accept(&mut hurry, key)?;
    let (extended, request, name, device) = open(&mut hurry, &mut out, &mut input)?;
    let (user, password) = login(&name);

    let up = TcpStream::connect(pool)?;
    up.set_nodelay(true)?;
    up.set_read_timeout(Some(HELLO))?;
    up.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut pool = Pool { lines: BufReader::new(up.try_clone()?), out: up.try_clone()? };
    let mut account = match log_in(&mut pool, &format!("{device} (SV2)"), &user, &password) {
        Ok(account) => account,
        Err(e) => {
            // The miner shows it
            let why = if e.kind() == ErrorKind::InvalidData { "unknown-user" } else { "pool-unavailable" };
            noise::send(&mut stream, &mut out, &Out::default().u32(request).short(why.as_bytes()).frame(OPEN_ERROR))?;
            return Err(e);
        }
    };
    println!("{device} connected, {} channel", if extended { "extended" } else { "standard" });
    stream.set_read_timeout(None)?;
    up.set_read_timeout(None)?;
    let early = std::mem::take(&mut account.early);
    let miner = Arc::new(Mutex::new(Miner {
        stream: stream.try_clone()?,
        cipher: out,
        extended,
        request,
        account,
        difficulty: 1.0,
        told: None,
        block: None,
        jobs: VecDeque::new(),
        last: 0,
        waiting: HashMap::new(),
    }));

    let (theirs, ends) = (Arc::clone(&miner), [stream.try_clone()?, up.try_clone()?]);
    let mut to_pool = pool.out.try_clone()?;
    let reader = thread::Builder::new().stack_size(256 << 10).spawn(move || {
        let mut follow = || -> io::Result<()> {
            for message in &early {
                theirs.lock().unwrap().relay(message)?;
            }
            loop {
                let message = pool.read()?;
                theirs.lock().unwrap().relay(&message)?;
            }
        };
        let _ = follow();
        for end in ends {
            let _ = end.shutdown(Shutdown::Both);
        }
    })?;

    let mut shares = || -> io::Result<()> {
        let mut number = 10;
        loop {
            let (kind, raw) = noise::receive(&mut stream, &mut input, MAX_MESSAGE)?;
            match kind {
                SUBMIT_STANDARD | SUBMIT_EXTENDED => {}
                CLOSE_CHANNEL => return Ok(()),
                OPEN_STANDARD | OPEN_EXTENDED => {
                    let request = In(&raw).u32().ok_or_else(|| bad("short message"))?;
                    let frame = Out::default().u32(request).short(b"one-channel-only").frame(OPEN_ERROR);
                    miner.lock().unwrap().send(frame)?;
                    continue;
                }
                _ => continue, // UpdateChannel, or a message that we did not announce
            }
            let mut m = In(&raw);
            let mut next = || m.u32().ok_or_else(|| bad("short message"));
            let (channel, sequence, job, nonce, time, version) = (next()?, next()?, next()?, next()?, next()?, next()?);
            let extra =
                if kind == SUBMIT_EXTENDED { Some(m.short().ok_or_else(|| bad("short message"))?) } else { None };
            let mut known = miner.lock().unwrap();
            let checked = match () {
                () if channel != ID => Err("invalid-channel-id"),
                () if known.extended != extra.is_some() => Err("invalid-share"),
                () if known.waiting.len() >= MAX_WAITING => return Err(bad("too many shares")),
                () => known.share(job, nonce, time, version, extra),
            };
            match checked {
                Err(why) => known.refuse(sequence, why)?,
                Ok(share) => {
                    number += 1;
                    known.waiting.insert(number, sequence);
                    drop(known); // The pool may be writing to us
                    let params: Vec<&str> =
                        std::iter::once(user.as_str()).chain(share.iter().map(String::as_str)).collect();
                    writeln!(to_pool, "{}", json!({"id": number, "method": "mining.submit", "params": params}))?;
                }
            }
        }
    };
    let ended = shares();
    let _ = up.shutdown(Shutdown::Both);
    let _ = reader.join();
    println!("{device} left");
    ended
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let usage = || bad("usage: bdl-sv2 KEY_FILE [--listen IP:PORT] [--pool IP:PORT]");
    let file = PathBuf::from(args.next().filter(|a| !a.starts_with('-')).ok_or_else(usage)?);
    let (mut listen, mut pool) = ("127.0.0.1:3336".to_string(), "127.0.0.1:3334".to_string());
    while let Some(name) = args.next() {
        let value = args.next().ok_or_else(usage)?;
        match name.as_str() {
            "--listen" => listen = value,
            "--pool" => pool = value,
            _ => return Err(usage()),
        }
    }
    let key = key::load(&file)?;
    let listener = TcpListener::bind(&listen)?;
    println!("Stratum V2 on {listen}, key {}", key::public(&key));
    let count = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            thread::sleep(Duration::from_millis(100)); // Too many open files
            continue;
        };
        if count.fetch_add(1, Ordering::SeqCst) >= MAX_MINERS {
            count.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let (pool, here) = (pool.clone(), Arc::clone(&count));
        let started = thread::Builder::new().stack_size(512 << 10).spawn(move || {
            struct Leave(Arc<AtomicUsize>);
            impl Drop for Leave {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            let _leave = Leave(here);
            let end = stream.try_clone();
            let _ = serve(stream, key, &pool);
            if let Ok(end) = end {
                let _ = end.shutdown(Shutdown::Both);
            }
        });
        if started.is_err() {
            count.fetch_sub(1, Ordering::SeqCst);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_mask_must_keep_all_negotiated_bits() {
        assert!(narrows_mask(MASK, &json!("0000e000")));
        assert!(narrows_mask(MASK, &json!("00000000")));
        assert!(narrows_mask(MASK, &json!("ffffc000")));
        assert!(!narrows_mask(MASK, &json!("1fffe000")));
        assert!(!narrows_mask(MASK, &json!("ffffffff")));
        assert!(!narrows_mask(0, &json!("00000000")));
    }

    #[test]
    fn a_slow_hello_has_an_end() {
        let door = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut slow = TcpStream::connect(door.local_addr().unwrap()).unwrap();
        let (stream, _) = door.accept().unwrap();
        thread::spawn(move || {
            while slow.write_all(&[1]).is_ok() {
                thread::sleep(Duration::from_millis(20));
            }
        });
        let start = Instant::now();
        let mut hurry = Hurry { stream: &stream, end: start + Duration::from_millis(200) };
        assert!(hurry.read_exact(&mut [0; 1000]).is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
