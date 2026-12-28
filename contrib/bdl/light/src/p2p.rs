//! Connections to full nodes. Each one only announces a block once it has checked all of it.
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::chain::{Chain, Header, Mined, Refusal, count, le32, take};
use crate::num::{Hash, sha256d, show};
use crate::stake::{Order, Stakes};

const WANTED: usize = 10;
/// More on eCash, where the winner of each block depends on what the nodes know
const WANTED_STAKES: usize = 14;
const MAX_MESSAGE: usize = 4_000_000;
/// The largest block that a coin allows
const MAX_BLOCK: usize = 32_000_000;
const MAX_HEADERS: usize = 2000;
/// Messages waiting for a node: a slower one is left
const QUEUE: usize = 64;
const AGENT: &str = "/light-miner:0.1.0/";

pub struct Peer {
    address: SocketAddr,
    group: u32,
    stream: TcpStream,
    /// Its own thread writes, so a slow node never holds back the others
    out: SyncSender<Vec<u8>>,
    /// It has no more headers to give
    synced: Mutex<bool>,
    /// Answers in a row that don't join our chain
    lost: Mutex<u32>,
    /// The proofs of stake that it still has to send, on eCash
    order: Mutex<Order>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

pub struct Net {
    pub chain: Mutex<Chain>,
    pub mined: Mutex<Mined>,
    pub stakes: Mutex<Stakes>,
    peers: Mutex<HashMap<u64, Arc<Peer>>>,
    /// Known addresses, and the time before which to leave them alone
    book: Mutex<HashMap<SocketAddr, Instant>>,
    fixed: Vec<SocketAddr>,
    magic: [u8; 4],
    protocol: u32,
}

pub fn unix() -> u32 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_secs() as u32
}

pub fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().expect("no thread panics with a lock")
}

fn random() -> u64 {
    let mut raw = [0; 8];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut raw)).expect("urandom");
    u64::from_le_bytes(raw)
}

/// Nodes of one network count once, whoever runs them.
fn group(ip: IpAddr) -> u32 {
    match ip.to_canonical() {
        IpAddr::V4(ip) => u32::from(ip) >> 16,
        IpAddr::V6(ip) => (u128::from(ip) >> 96) as u32,
    }
}

fn public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || a == 0 || a >= 224 || a == 100 && b & 0xc0 == 64)
        }
        IpAddr::V6(ip) => ip.segments()[0] & 0xe000 == 0x2000,
    }
}

fn bad(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

fn write_count(out: &mut Vec<u8>, n: usize) {
    match n {
        0..=252 => out.push(n as u8),
        253..=0xffff => out.extend([&[253][..], &(n as u16).to_le_bytes()].concat()),
        _ => out.extend([&[254][..], &(n as u32).to_le_bytes()].concat()),
    }
}

impl Net {
    pub fn new(chain: Chain, fixed: Vec<SocketAddr>) -> Self {
        let (magic, protocol) = (chain.coin.magic, chain.coin.protocol);
        Self {
            chain: Mutex::new(chain),
            mined: Mutex::default(),
            stakes: Mutex::new(Stakes::new()),
            peers: Mutex::default(),
            book: Mutex::default(),
            fixed,
            magic,
            protocol,
        }
    }

    pub fn connections(&self) -> usize {
        lock(&self.peers).len()
    }

    /// Enough independent nodes have told us everything they know.
    pub fn synced(&self) -> bool {
        let groups: HashSet<u32> = lock(&self.peers).values().filter(|p| *lock(&p.synced)).map(|p| p.group).collect();
        let chain = lock(&self.chain);
        let fresh = chain.coin.test || unix().saturating_sub(chain.top().past().time) < chain.coin.stale;
        groups.len() >= chain.coin.quorum && fresh && chain.usable(&chain.tip)
    }

    fn send(&self, peer: &Peer, name: &str, payload: &[u8]) -> io::Result<()> {
        let mut raw = self.magic.to_vec();
        raw.extend(name.bytes().chain([0; 12]).take(12));
        raw.extend((payload.len() as u32).to_le_bytes());
        raw.extend(&sha256d(payload)[..4]);
        raw.extend(payload);
        peer.out.try_send(raw).map_err(|_| {
            let _ = peer.stream.shutdown(Shutdown::Both);
            io::Error::new(io::ErrorKind::TimedOut, "too slow")
        })
    }

    fn receive(&self, stream: &mut TcpStream) -> io::Result<(String, Vec<u8>)> {
        let mut head = [0; 24];
        stream.read_exact(&mut head)?;
        let size = le32(&head[16..]) as usize;
        let block = head[4..16] == *b"block\0\0\0\0\0\0\0" && lock(&self.stakes).wanted.is_some();
        if head[..4] != self.magic || size > if block { MAX_BLOCK } else { MAX_MESSAGE } {
            return Err(bad("not a message"));
        }
        if size > MAX_MESSAGE {
            // We asked for it: not a fault of the node, another one can have another block
            if io::copy(&mut stream.take(size as u64), &mut io::sink())? != size as u64 {
                return Err(bad("cut"));
            }
            return Ok((String::new(), vec![]));
        }
        // Memory grows with what really arrives
        let mut payload = Vec::new();
        stream.take(size as u64).read_to_end(&mut payload)?;
        if payload.len() != size || sha256d(&payload)[..4] != head[20..] {
            return Err(bad("checksum"));
        }
        let name = head[4..16].iter().take_while(|&&b| b != 0).map(|&b| b as char).collect();
        Ok((name, payload))
    }

    fn ask_headers(&self, peer: &Peer, first: Option<Hash>) -> io::Result<()> {
        let mut payload = self.protocol.to_le_bytes().to_vec();
        let locator: Vec<Hash> = first.into_iter().chain(lock(&self.chain).locator()).collect();
        write_count(&mut payload, locator.len());
        payload.extend(locator.concat());
        payload.extend([0; 32]);
        self.send(peer, "getheaders", &payload)
    }

    fn ask_stakes(&self, peer: &Peer) -> io::Result<()> {
        if !lock(&self.chain).coin.stakes() {
            return Ok(());
        }
        lock(&peer.order).asked = true;
        self.send(peer, "getavaproofs", &[])
    }

    /// Looks at whom the last blocks paid, and asks a node for the one that we have to read.
    fn review(&self) {
        let (blocks, quorum) = {
            let chain = lock(&self.chain);
            let list = chain.back(&chain.tip, 100);
            let blocks: Vec<_> =
                list.iter().map(|e| (crate::coin::block_hash(&e.header), crate::chain::parent(&e.header), e.past().time)).collect();
            (blocks, chain.coin.quorum)
        };
        lock(&self.stakes).review(&blocks, quorum);
        let peers: Vec<_> = lock(&self.peers).values().filter(|p| *lock(&p.synced)).cloned().collect();
        let mut stakes = lock(&self.stakes);
        let Some(hash) = stakes.wanted else { return };
        let from = random() as usize % peers.len().max(1);
        let peer = peers.iter().cycle().skip(from).take(peers.len()).find(|p| stakes.ask(p.group));
        if peer.is_none() && !peers.is_empty() {
            stakes.nobody_left();
        }
        drop(stakes);
        if let Some(peer) = peer {
            let _ = self.send(peer, "getdata", &[&[1, 2, 0, 0, 0][..], &hash].concat());
        }
    }

    /// Talks to one node until it leaves or lies.
    fn talk(&self, id: u64, address: SocketAddr) -> io::Result<()> {
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(6))?;
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(Duration::from_secs(15)))?;
        stream.set_read_timeout(Some(Duration::from_secs(20)))?;
        let (out, queue) = sync_channel::<Vec<u8>>(QUEUE);
        let mut writer = stream.try_clone()?;
        let peer = Arc::new(Peer {
            address,
            group: group(address.ip()),
            stream: stream.try_clone()?,
            out,
            synced: Mutex::new(false),
            lost: Mutex::new(0),
            order: Mutex::default(),
        });
        thread::spawn(move || {
            while let Ok(raw) = queue.recv() {
                if writer.write_all(&raw).is_err() {
                    let _ = writer.shutdown(Shutdown::Both);
                    break;
                }
            }
        });
        let mut hello = self.protocol.to_le_bytes().to_vec();
        hello.extend([0; 8]);
        hello.extend(u64::from(unix()).to_le_bytes());
        hello.extend([0; 52]);
        hello.extend(random().to_le_bytes());
        hello.push(AGENT.len() as u8);
        hello.extend(AGENT.bytes());
        hello.extend(lock(&self.chain).top().height.to_le_bytes());
        hello.push(0); // No transactions, please
        self.send(&peer, "version", &hello)?;
        let mut seen = 0;
        while seen != 3 {
            match self.receive(&mut stream)? {
                (name, payload) if name == "version" => {
                    if payload.len() < 80 {
                        return Err(bad("version"));
                    }
                    seen |= 1;
                    self.send(&peer, "verack", &[])?;
                }
                (name, _) if name == "verack" => seen |= 2,
                _ => {}
            }
        }
        lock(&self.peers).insert(id, peer.clone());
        self.send(&peer, "sendheaders", &[])?;
        self.ask_headers(&peer, None)?;
        self.ask_stakes(&peer)?;
        if self.fixed.is_empty() {
            self.send(&peer, "getaddr", &[])?;
        }
        for raw in lock(&self.mined).recent() {
            self.send(&peer, "block", &raw)?;
        }
        // Everyone gets a ping each minute: silence means that the node is gone
        stream.set_read_timeout(Some(Duration::from_secs(150)))?;
        loop {
            let (name, payload) = self.receive(&mut stream)?;
            self.answer(&peer, &name, &payload)?;
        }
    }

    fn answer(&self, peer: &Peer, name: &str, payload: &[u8]) -> io::Result<()> {
        let mut data = payload;
        match name {
            "ping" if payload.len() == 8 => self.send(peer, "pong", payload),
            "ping" => Err(bad("ping")),
            "headers" => self.headers(peer, data),
            "inv" => {
                let items = count(&mut data).ok_or_else(|| bad("inv"))?;
                if data.len() == items * 36 && data.chunks_exact(36).any(|i| le32(i) == 2) {
                    self.ask_headers(peer, None)?;
                }
                Ok(())
            }
            "getdata" => {
                let items = count(&mut data).ok_or_else(|| bad("getdata"))?.min(16);
                for item in data.chunks_exact(36).take(items) {
                    let block = lock(&self.mined).get(&item[4..].try_into().unwrap()).cloned();
                    if let Some(raw) = block.filter(|_| le32(item) & 0xffff == 2) {
                        self.send(peer, "block", &raw)?;
                    }
                }
                Ok(())
            }
            "block" => lock(&self.stakes).block(data).ok_or_else(|| bad("block")),
            "avaproofs" => {
                let mut order = lock(&peer.order);
                if order.asked {
                    let request = lock(&self.stakes).list(&mut order, peer.group, data).ok_or_else(|| bad("avaproofs"))?;
                    if let Some(request) = request {
                        return self.send(peer, "avaproofsreq", &request);
                    }
                }
                Ok(())
            }
            "avaproof" => {
                let mut order = lock(&peer.order);
                lock(&self.stakes).proof(&mut order, peer.group, data, unix()).ok_or_else(|| bad("avaproof"))
            }
            "getheaders" => self.send(peer, "headers", &[0]),
            "addr" => {
                let items = count(&mut data).ok_or_else(|| bad("addr"))?;
                if self.fixed.is_empty() && items <= 1000 && data.len() == items * 30 {
                    let mut book = lock(&self.book);
                    for item in data.chunks_exact(30).take(200).filter(|_| random().is_multiple_of(2)) {
                        let ip = IpAddr::from(<[u8; 16]>::try_from(&item[12..28]).unwrap()).to_canonical();
                        let port = u16::from_be_bytes([item[28], item[29]]);
                        if book.len() < 3000 && public(ip) && port >= 1024 {
                            book.entry((ip, port).into()).or_insert_with(Instant::now);
                        }
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn headers(&self, peer: &Peer, mut data: &[u8]) -> io::Result<()> {
        let items = count(&mut data).filter(|&n| n <= MAX_HEADERS).ok_or_else(|| bad("headers"))?;
        // Several new headers at once mean that we were late. Known ones say nothing.
        let new = {
            let chain = lock(&self.chain);
            let known = |raw: &[u8]| chain.get(&crate::coin::block_hash(raw[..80].try_into().unwrap())).is_some();
            data.chunks_exact(81).filter(|raw| !known(raw)).take(2).count()
        };
        let live = new < 2 && *lock(&peer.synced);
        let (mut last, mut orphan, mut fresh) = (None, false, false);
        for _ in 0..items {
            let raw: Header = take(&mut data, 80).ok_or_else(|| bad("headers"))?.try_into().unwrap();
            if count(&mut data) != Some(0) {
                return Err(bad("headers"));
            }
            // One lock per header: checking scrypt must not hold back the miners
            let mut chain = lock(&self.chain);
            fresh |= chain.get(&crate::coin::block_hash(&raw)).is_none();
            chain.live = live;
            let added = chain.add(&raw, unix());
            chain.live = true;
            match added {
                Ok(hash) => last = Some(hash),
                Err(Refusal::Orphan) => {
                    orphan = true;
                    break;
                }
                Err(Refusal::Early) => break,
                Err(Refusal::Invalid(why)) => return Err(bad(why)),
            }
        }
        if let Some(hash) = last {
            let mut chain = lock(&self.chain);
            chain.vote(&hash, peer.group);
            chain.select();
            chain.prune();
        }
        if orphan {
            // We may lack a few headers, but some nodes follow another branch forever
            let mut lost = lock(&peer.lost);
            *lost += 1;
            *lock(&peer.synced) = false;
            return if *lost > 3 { Err(bad("another branch")) } else { self.ask_headers(peer, None) };
        }
        *lock(&peer.lost) = 0;
        if items > 8 && fresh {
            return self.ask_headers(peer, last);
        }
        *lock(&peer.synced) = true;
        Ok(())
    }

    /// Sends a block to every node at once. Returns to how many.
    pub fn publish(&self, raw: &[u8]) -> usize {
        lock(&self.peers).values().filter(|p| self.send(p, "block", raw).is_ok()).count()
    }

    /// Asks every node for its chain, which tells whether it accepted our block.
    pub fn survey(&self) {
        let peers: Vec<_> = lock(&self.peers).values().cloned().collect();
        let before = {
            let chain = lock(&self.chain);
            chain.back(&chain.tip, 3).last().map(|e| crate::coin::block_hash(&e.header))
        };
        for peer in peers {
            let mut payload = self.protocol.to_le_bytes().to_vec();
            payload.push(1);
            payload.extend(before.unwrap_or_default());
            payload.extend([0; 32]);
            let _ = self.send(&peer, "getheaders", &payload);
        }
    }

    /// Some seeds never answer: none may hold back the others.
    fn seed(self: &Arc<Self>, seeds: &'static [&'static str], port: u16) {
        for name in seeds {
            let net = self.clone();
            thread::spawn(move || {
                let found: Vec<_> = (*name, port).to_socket_addrs().map(Iterator::collect).unwrap_or_default();
                let mut book = lock(&net.book);
                for address in found.into_iter().filter(|a| public(a.ip())) {
                    book.entry(address).or_insert_with(Instant::now);
                }
            });
        }
    }

    /// Someone to connect to, on a network that we don't talk to yet.
    fn pick(&self, busy: &HashSet<u32>, busy_now: &HashSet<SocketAddr>) -> Option<SocketAddr> {
        let (mut book, now) = (lock(&self.book), Instant::now());
        let ready: Vec<_> = book
            .iter()
            .filter(|(a, at)| **at <= now && !busy_now.contains(a) && (!self.fixed.is_empty() || !busy.contains(&group(a.ip()))))
            .map(|(a, _)| *a)
            .collect();
        let chosen = *ready.get(random() as usize % ready.len().max(1))?;
        let wait = if self.fixed.is_empty() { 600 } else { 2 };
        book.insert(chosen, now + Duration::from_secs(wait));
        Some(chosen)
    }

    pub fn run(self: &Arc<Self>) {
        let (seeds, port, symbol, wanted) = {
            let chain = lock(&self.chain);
            (chain.coin.seeds, chain.coin.port, chain.coin.symbol, if chain.coin.stakes() { WANTED_STAKES } else { WANTED })
        };
        let active: Arc<Mutex<HashMap<u64, SocketAddr>>> = Arc::default();
        let (mut id, mut seeded, mut beat, mut saved) = (0u64, None::<Instant>, Instant::now(), Instant::now());
        let (mut beats, mut looked) = (0u32, Instant::now());
        let stakes = lock(&self.chain).coin.stakes();
        for address in &self.fixed {
            lock(&self.book).insert(*address, Instant::now());
        }
        loop {
            let busy: Vec<_> = lock(&active).values().copied().collect();
            let need = if self.fixed.is_empty() { wanted } else { self.fixed.len() };
            if self.fixed.is_empty() && self.connections() < 4 && seeded.is_none_or(|at| at.elapsed() > Duration::from_secs(300)) {
                self.seed(seeds, port);
                seeded = Some(Instant::now());
            }
            if busy.len() < need {
                let groups = busy.iter().map(|a| group(a.ip())).collect();
                if let Some(address) = self.pick(&groups, &busy.into_iter().collect()) {
                    id += 1;
                    lock(&active).insert(id, address);
                    let (net, active) = (self.clone(), active.clone());
                    thread::spawn(move || {
                        let end = net.talk(id, address);
                        let met = lock(&net.peers).remove(&id).is_some();
                        let group = group(address.ip());
                        if met && !lock(&net.peers).values().any(|p| p.group == group) {
                            lock(&net.stakes).leave(group);
                        }
                        if let Err(e) = end.as_ref().map_err(|e| e.kind()) {
                            if e == io::ErrorKind::InvalidData {
                                eprintln!("{symbol} left {address}: {}", end.unwrap_err());
                                lock(&net.book).insert(address, Instant::now() + Duration::from_secs(86_400));
                            } else if !met && net.fixed.is_empty() {
                                lock(&net.book).insert(address, Instant::now() + Duration::from_secs(3600));
                            }
                        }
                        lock(&active).remove(&id);
                    });
                }
            }
            if beat.elapsed() > Duration::from_secs(60) {
                beat = Instant::now();
                beats += 1;
                let peers: Vec<_> = lock(&self.peers).values().cloned().collect();
                for peer in peers {
                    // The headers come again too, in case an announcement was lost
                    if self.send(&peer, "ping", &random().to_le_bytes()).and_then(|()| self.ask_headers(&peer, None)).and_then(|()| if beats % 5 == 0 { self.ask_stakes(&peer) } else { Ok(()) }).is_err() {
                        let _ = peer.stream.shutdown(Shutdown::Both);
                        eprintln!("{symbol} lost {}", peer.address);
                    }
                }
            }
            if saved.elapsed() > Duration::from_secs(300) {
                saved = Instant::now();
                if let Err(e) = lock(&self.chain).save() {
                    eprintln!("{symbol} cannot save its headers: {e}");
                }
            }
            if stakes && looked.elapsed() > Duration::from_secs(3) {
                looked = Instant::now();
                self.review();
            }
            // Our own block stops being the tip if the network ignores it
            let moved = { lock(&self.chain).select() };
            if moved {
                eprintln!("{symbol} tip {}", show(&lock(&self.chain).tip));
            }
            thread::sleep(Duration::from_millis(250));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_and_public_addresses() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        assert_eq!(group(ip("1.2.3.4")), group(ip("::ffff:1.2.9.9")));
        assert_ne!(group(ip("1.2.3.4")), group(ip("1.3.3.4")));
        assert!(public(ip("8.8.8.8")) && public(ip("2a01:4f8::1")));
        for text in ["127.0.0.1", "192.168.1.22", "10.0.0.1", "100.64.0.1", "::1", "fe80::1", "0.0.0.0", "224.0.0.1"] {
            assert!(!public(ip(text)), "{text}");
        }
        assert!(!public(ip("::")));
    }

    /// A node that says hello, then sends `extra` and never reads again.
    fn rude(extra: &[(&str, Vec<u8>)]) -> (Arc<Net>, thread::JoinHandle<io::Result<()>>, TcpStream) {
        let coin = crate::coin::Coin::new("BCH", true).unwrap();
        let start = serde_json::json!({"height": 0, "headers": ["00".repeat(80)]});
        let door = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = door.local_addr().unwrap();
        let net = Arc::new(Net::new(Chain::load(coin, &start, None).unwrap(), vec![address]));
        let talk = thread::spawn({
            let net = net.clone();
            move || net.talk(1, address)
        });
        let (mut far, _) = door.accept().unwrap();
        for (name, payload) in [("version", vec![0; 90]), ("verack", vec![])].iter().chain(extra) {
            let mut raw = net.magic.to_vec();
            raw.extend(name.bytes().chain([0; 12]).take(12));
            raw.extend((payload.len() as u32).to_le_bytes());
            raw.extend(&sha256d(payload)[..4]);
            raw.extend(payload);
            far.write_all(&raw).unwrap();
        }
        (net, talk, far)
    }

    #[test]
    fn rude_nodes_are_left() {
        let many = [&[253, 0xd1, 7][..], &[0; 81 * 2001]].concat(); // 2001 headers
        for (extra, why) in [(("ping", vec![0; 100_000]), "ping"), (("headers", many), "headers")] {
            let (_net, talk, _far) = rude(&[extra]);
            assert_eq!(talk.join().unwrap().unwrap_err().to_string(), why);
        }
    }

    #[test]
    fn a_large_block_is_skipped_only_when_asked() {
        for (asked, why) in [(true, "ping"), (false, "not a message")] {
            let coin = crate::coin::Coin::new("BCH", true).unwrap();
            let start = serde_json::json!({"height": 0, "headers": ["00".repeat(80)]});
            let net = Net::new(Chain::load(coin, &start, None).unwrap(), vec![]);
            lock(&net.stakes).wanted = asked.then(|| sha256d(&[0; 80]));
            let door = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let mut far = TcpStream::connect(door.local_addr().unwrap()).unwrap();
            let (mut near, _) = door.accept().unwrap();
            let magic = net.magic;
            thread::spawn(move || {
                for (name, size) in [("block", 5_000_000), ("ping", 8)] {
                    let payload = vec![0; size];
                    let mut raw = magic.to_vec();
                    raw.extend(name.bytes().chain([0; 12]).take(12));
                    raw.extend((size as u32).to_le_bytes());
                    raw.extend(&sha256d(&payload)[..4]);
                    raw.extend(payload);
                    let _ = far.write_all(&raw);
                }
            });
            let got = net.receive(&mut near).and_then(|_| net.receive(&mut near));
            assert_eq!(got.map_or_else(|e| e.to_string(), |m| m.0), why);
            assert_eq!(lock(&net.stakes).wanted.is_some(), asked);
        }
    }

    #[test]
    fn a_node_that_reads_nothing_holds_nobody_back() {
        let (net, talk, _far) = rude(&[]);
        while net.connections() == 0 {
            thread::sleep(Duration::from_millis(5));
        }
        let start = Instant::now();
        let sent = (0..500).take_while(|_| net.publish(&vec![0; 1_000_000]) == 1).count();
        assert!(sent < 500 && start.elapsed() < Duration::from_secs(10), "{sent}");
        assert!(talk.join().unwrap().is_err());
    }
}
