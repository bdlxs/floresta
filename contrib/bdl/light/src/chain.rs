//! The last headers of a coin, and the tip that enough independent nodes have checked.
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::coin::{Coin, Past, block_hash};
use crate::num::{Hash, Wide, hex, show, unhex};

pub type Header = [u8; 80];

/// Headers kept behind the tip, for reorganizations and for the figures of the pool
const KEEP: usize = 3000;
/// Headers kept at most before the unconfirmed branches go
const MOST: usize = 60_000;
/// How long we mine on our own block while the network has not confirmed it
const OWN: Duration = Duration::from_secs(20);

pub fn le32(data: &[u8]) -> u32 {
    u32::from_le_bytes(data[..4].try_into().unwrap())
}

pub fn parent(header: &Header) -> Hash {
    header[4..36].try_into().unwrap()
}

pub struct Entry {
    pub header: Header,
    pub height: u32,
    /// Expected hashes since the start of the file
    work: f64,
    /// Groups of nodes that have this block in their chain, up to the quorum
    votes: Vec<u32>,
    own: Option<Instant>,
    /// When it came to us, or the time that it gives if it came late
    pub seen: u32,
}

impl Entry {
    pub fn past(&self) -> Past {
        let h = &self.header;
        Past { height: self.height, version: le32(h), time: le32(&h[68..]), bits: le32(&h[72..]) }
    }
}

#[derive(Debug, PartialEq)]
pub enum Refusal {
    /// The parent is unknown: ask for the headers between
    Orphan,
    /// Our clocks differ, nobody is to blame
    Early,
    Invalid(&'static str),
}

pub struct Chain {
    pub coin: Coin,
    entries: HashMap<Hash, Entry>,
    pub tip: Hash,
    file: Option<PathBuf>,
    /// Whether headers come as they are found, not from a node that we are catching up with
    pub live: bool,
}

impl Chain {
    /// Starts from trusted headers: `{"height": of the first one, "headers": [hex]}`.
    pub fn load(coin: Coin, start: &Value, file: Option<PathBuf>) -> Result<Self, String> {
        let saved = file.as_ref().and_then(|f| fs::read(f).ok()).and_then(|raw| serde_json::from_slice(&raw).ok());
        let first = Self::read(start).ok_or("Unreadable starting headers")?;
        let list = saved.as_ref().and_then(Self::read).filter(|list| list.0 + list.1.len() as u32 > first.0 + first.1.len() as u32);
        let (height, headers) = list.unwrap_or(first);
        let mut chain = Self { coin, entries: HashMap::new(), tip: [0; 32], file, live: true };
        for (i, header) in headers.iter().enumerate() {
            let hash = block_hash(header);
            if i > 0 && parent(header) != chain.tip {
                return Err("The starting headers don't follow each other".into());
            }
            let entry = Entry { header: *header, height: height + i as u32, work: 0.0, votes: vec![], own: None, seen: le32(&header[68..]) };
            chain.entries.insert(hash, entry);
            chain.tip = hash;
        }
        if chain.entries.is_empty() {
            return Err("No starting header".into());
        }
        Ok(chain)
    }

    fn read(value: &Value) -> Option<(u32, Vec<Header>)> {
        let headers: Option<Vec<Header>> =
            value["headers"].as_array()?.iter().map(|h| unhex(h.as_str()?)?.try_into().ok()).collect();
        Some((value["height"].as_u64()?.try_into().ok()?, headers?)).filter(|(_, list)| !list.is_empty())
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(file) = &self.file else { return Ok(()) };
        let list = self.back(&self.tip, KEEP);
        let Some(first) = list.last() else { return Ok(()) };
        let headers: Vec<String> = list.iter().rev().map(|e| hex(&e.header)).collect();
        let draft = file.with_extension("tmp");
        let mut out = fs::File::create(&draft)?;
        out.write_all(json!({"height": first.height, "headers": headers}).to_string().as_bytes())?;
        out.sync_all()?;
        fs::rename(draft, file)
    }

    pub fn get(&self, hash: &Hash) -> Option<&Entry> {
        self.entries.get(hash)
    }

    pub fn top(&self) -> &Entry {
        &self.entries[&self.tip]
    }

    /// Up to `count` entries, from this one towards the oldest.
    pub fn back(&self, from: &Hash, count: usize) -> Vec<&Entry> {
        let (mut out, mut at) = (vec![], *from);
        while out.len() < count {
            let Some(entry) = self.entries.get(&at) else { break };
            out.push(entry);
            at = parent(&entry.header);
        }
        out
    }

    /// What the rules of the next block depend on, newest first.
    pub fn past(&self, from: &Hash) -> Vec<Past> {
        let (mut out, mut at) = (vec![], *from);
        while let Some(entry) = self.entries.get(&at) {
            out.push(entry.past());
            if out.len() >= self.coin.depth && self.coin.enough(&out) {
                break;
            }
            at = parent(&entry.header);
        }
        out
    }

    /// The earliest time of a block on top of these ones.
    pub fn min_time(past: &[Past]) -> u32 {
        let mut times: Vec<u32> = past.iter().take(11).map(|p| p.time).collect();
        times.sort_unstable();
        times[times.len() / 2] + 1
    }

    pub fn next_bits(&self) -> Option<u32> {
        self.coin.next_bits(&self.past(&self.tip), self.coin.version())
    }

    pub fn add(&mut self, header: &Header, now: u32) -> Result<Hash, Refusal> {
        let hash = block_hash(header);
        if self.entries.contains_key(&hash) {
            return Ok(hash);
        }
        let Some(before) = self.entries.get(&parent(header)) else { return Err(Refusal::Orphan) };
        let (height, base) = (before.height + 1, before.work);
        let (version, time, bits) = (le32(header), le32(&header[68..]), le32(&header[72..]));
        let past = self.past(&parent(header));
        if past.len() < self.coin.depth && height as usize > self.coin.depth && !self.coin.test {
            return Err(Refusal::Orphan); // A fork older than what we keep
        }
        if self.coin.next_bits(&past, version) != Some(bits) {
            return Err(Refusal::Invalid("difficulty"));
        }
        if time < Self::min_time(&past) {
            return Err(Refusal::Invalid("time too old"));
        }
        if !self.coin.check_pow(header, &hash, version, time, bits) {
            return Err(Refusal::Invalid("proof of work"));
        }
        if time > now + 7200 {
            return Err(Refusal::Early);
        }
        let seen = if self.live { now } else { time.min(now) };
        let work = base + self.coin.work(&past, bits);
        self.entries.insert(hash, Entry { header: *header, height, work, votes: vec![], own: None, seen });
        Ok(hash)
    }

    /// A node has this block, and so its ancestors, in the chain that it has checked.
    pub fn vote(&mut self, hash: &Hash, group: u32) {
        let (mut at, quorum) = (*hash, self.coin.quorum);
        while let Some(entry) = self.entries.get_mut(&at) {
            if entry.votes.len() >= quorum || entry.votes.contains(&group) {
                break;
            }
            entry.votes.push(group);
            at = parent(&entry.header);
        }
    }

    pub fn own(&mut self, hash: &Hash) {
        if let Some(entry) = self.entries.get_mut(hash) {
            entry.own = Some(Instant::now());
        }
    }

    pub fn confirmed(&self, hash: &Hash) -> bool {
        self.entries.get(hash).is_some_and(|e| e.votes.len() >= self.coin.quorum)
    }

    /// Checked by enough nodes, or just found by us.
    pub fn usable(&self, hash: &Hash) -> bool {
        self.confirmed(hash) || self.entries.get(hash).is_some_and(|e| e.own.is_some_and(|at| at.elapsed() < OWN))
    }

    /// The branch with the most work wins. On a tie, the first one seen stays.
    pub fn select(&mut self) -> bool {
        let usable = |e: &Entry| e.votes.len() >= self.coin.quorum || e.own.is_some_and(|at| at.elapsed() < OWN);
        let now = self.top();
        // Nothing is confirmed yet right after a start
        let mut best = (self.tip, if usable(now) || now.own.is_none() { now.work } else { f64::NEG_INFINITY });
        for (hash, entry) in &self.entries {
            if entry.work > best.1 && usable(entry) {
                best = (*hash, entry.work);
            }
        }
        let moved = best.0 != self.tip;
        self.tip = best.0;
        moved
    }

    /// Forgets what is far behind the tip, and the other branches if someone floods us with them.
    pub fn prune(&mut self) {
        if self.entries.len() > 2 * KEEP {
            let floor = self.top().height.saturating_sub(KEEP as u32);
            self.entries.retain(|_, e| e.height >= floor);
        }
        if self.entries.len() > MOST {
            let (quorum, own) = (self.coin.quorum, self.back(&self.tip, MOST).iter().map(|e| block_hash(&e.header)).collect::<HashSet<_>>());
            self.entries.retain(|hash, e| e.votes.len() >= quorum || own.contains(hash));
        }
    }

    /// Where to resume: recent blocks one by one, then further and further. Without the tip, so
    /// that a node which has it says so.
    pub fn locator(&self) -> Vec<Hash> {
        let list = self.back(&self.tip, KEEP);
        let (mut out, mut at, mut step) = (vec![], usize::from(list.len() > 1), 1);
        while at < list.len() {
            out.push(block_hash(&list[at].header));
            if out.len() > 8 {
                step *= 2;
            }
            at += step;
        }
        out
    }

    pub fn at_height(&self, height: u32) -> Option<Hash> {
        let behind = self.top().height.checked_sub(height)? as usize;
        self.back(&self.tip, behind + 1).get(behind).map(|e| block_hash(&e.header))
    }
}

fn var_int(data: &mut &[u8]) -> Option<u64> {
    let size = match take(data, 1)?[0] {
        n @ 0..=252 => return Some(n.into()),
        253 => 2,
        254 => 4,
        _ => 8,
    };
    let mut raw = [0; 8];
    raw[..size].copy_from_slice(take(data, size)?);
    Some(u64::from_le_bytes(raw))
}

pub fn take<'a>(data: &mut &'a [u8], size: usize) -> Option<&'a [u8]> {
    let (head, tail) = data.split_at_checked(size)?;
    *data = tail;
    Some(head)
}

pub fn count(data: &mut &[u8]) -> Option<usize> {
    var_int(data)?.try_into().ok()
}

/// Checks a block made from our template: a valid header and nothing but its coinbase.
pub fn check_body(coin: &Coin, height: u32, raw: &[u8]) -> Result<(), &'static str> {
    let (header, body) = raw.split_at_checked(80).ok_or("short block")?;
    let (txid, outputs, script) = coinbase(body).ok_or("only blocks made from our empty template are supported")?;
    if txid != header[36..68] {
        return Err("bad-txnmrklroot");
    }
    let mut number = height.to_le_bytes().to_vec();
    while number.last() == Some(&0) {
        number.pop();
    }
    if number.last().is_some_and(|b| b & 0x80 != 0) {
        number.push(0);
    }
    let push = if height <= 16 { vec![0x50 + height as u8] } else { [&[number.len() as u8], number.as_slice()].concat() };
    if !script.starts_with(&push) || !(2..=100).contains(&script.len()) {
        return Err("bad-cb-height");
    }
    if outputs.iter().try_fold(0u64, |sum, (value, _)| sum.checked_add(*value)).is_none_or(|sum| sum > coin.subsidy(height)) {
        return Err("bad-cb-amount");
    }
    if coin.fund(height).is_some_and(|(value, script)| !outputs.iter().any(|o| o.0 >= value && o.1 == script)) {
        return Err("policy-bad-miner-fund");
    }
    if body.len() < 101 {
        return Err("bad-txns-undersize");
    }
    Ok(())
}

type Outputs<'a> = Vec<(u64, &'a [u8])>;

/// Identifier, outputs and input script of the only transaction.
fn coinbase(body: &[u8]) -> Option<(Hash, Outputs<'_>, &[u8])> {
    let mut at = body;
    if count(&mut at)? != 1 {
        return None;
    }
    let version = take(&mut at, 4)?;
    let witness = at.starts_with(&[0, 1]);
    if witness {
        take(&mut at, 2)?;
    }
    let start = at;
    if count(&mut at)? != 1 || take(&mut at, 36)? != [&[0; 32][..], &[0xff; 4]].concat() {
        return None;
    }
    let size = count(&mut at)?;
    let script = take(&mut at, size)?;
    take(&mut at, 4)?;
    let mut outputs = vec![];
    for _ in 0..count(&mut at)? {
        let value = u64::from_le_bytes(take(&mut at, 8)?.try_into().ok()?);
        let size = count(&mut at)?;
        outputs.push((value, take(&mut at, size)?));
    }
    let inner = &start[..start.len() - at.len()];
    if witness {
        // One item of 32 bytes
        if take(&mut at, 2)? != [1, 32] {
            return None;
        }
        take(&mut at, 32)?;
    }
    let lock = take(&mut at, 4)?;
    at.is_empty().then(|| (crate::num::sha256d(&[version, inner, lock].concat()), outputs, script))
}

/// Blocks that we found and that some node may still miss.
#[derive(Default)]
pub struct Mined(VecDeque<(Hash, Vec<u8>, Instant)>);

impl Mined {
    pub fn add(&mut self, hash: Hash, raw: Vec<u8>) {
        if self.get(&hash).is_none() {
            self.0.push_back((hash, raw, Instant::now()));
            self.0.truncate(64);
        }
    }

    pub fn get(&self, hash: &Hash) -> Option<&Vec<u8>> {
        self.0.iter().find(|(h, ..)| h == hash).map(|(_, raw, _)| raw)
    }

    /// For a node that we just met.
    pub fn recent(&self) -> Vec<Vec<u8>> {
        self.0.iter().filter(|(.., at)| at.elapsed() < Duration::from_secs(1800)).map(|(_, raw, _)| raw.clone()).collect()
    }
}

/// Reads headers one after the other, for tests and `--check`. The first ones are trusted.
pub fn replay(coin: Coin, start: &Value) -> Result<String, String> {
    let (height, headers) = Chain::read(start).ok_or("Unreadable headers")?;
    let warm = (headers.len() / 2).min(1000).max(coin.depth);
    let (symbol, mut versions) = (coin.symbol, HashSet::new());
    let first = json!({"height": height, "headers": headers.iter().take(warm).map(|h| hex(h)).collect::<Vec<_>>()});
    let mut chain = Chain::load(coin, &first, None)?;
    for header in headers.iter().skip(warm) {
        let hash = chain.add(header, u32::MAX - 7200).map_err(|e| format!("{e:?} at {}", show(&block_hash(header))))?;
        versions.insert(le32(header) & 0xf00);
        chain.tip = hash;
    }
    let target = chain.next_bits().and_then(Wide::from_bits).ok_or("No next target")?;
    Ok(format!("{symbol}: {} headers valid up to {}, {} algorithms, next target {}", headers.len() - warm, chain.top().height,
        versions.len(), target.show()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flood_of_branches_is_forgotten() {
        let start = json!({"height": 0, "headers": ["00".repeat(80)]});
        let mut chain = Chain::load(Coin::new("BCH", true).unwrap(), &start, None).unwrap();
        let mine = |chain: &mut Chain, on: Hash, nonce: u32| {
            let mut header = [0; 80];
            header[4..36].copy_from_slice(&on);
            header[68..72].copy_from_slice(&1000u32.to_le_bytes());
            header[72..76].copy_from_slice(&0x207f_ffffu32.to_le_bytes());
            header[76..].copy_from_slice(&nonce.to_le_bytes());
            chain.add(&header, 1000).ok()
        };
        let root = chain.tip;
        let good = (0..).find_map(|n| mine(&mut chain, root, n)).unwrap();
        chain.vote(&good, 1);
        assert!(chain.select() && chain.tip == good);
        for nonce in 1000..200_000 {
            mine(&mut chain, root, nonce);
            if nonce % 2000 == 0 {
                chain.prune();
                assert!(chain.entries.len() <= MOST);
            }
        }
        // The time that a block gives matters only while we catch up
        assert_eq!(chain.get(&good).unwrap().seen, 1000);
        assert!(chain.tip == good && chain.confirmed(&good) && chain.get(&root).is_some());
    }
}
