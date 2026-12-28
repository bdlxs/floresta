//! eCash: who gets the staking reward of the next block.
//!
//! The proofs that people have coins locked come from the nodes, which checked them. As for blocks,
//! a proof counts once enough independent nodes have it.
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::chain::{count, take};
use crate::num::{Hash, sha256d};

const MAX_PROOFS: usize = 2000;
const MAX_STAKES: usize = 1000;
/// Nodes wait this long before a new proof can win
const DELAY: u32 = 3600;
/// Proofs received this soon after our start may be old ones
const WARM: Duration = Duration::from_secs(600);
/// A node that says nothing for this long doesn't count any more
const FRESH: Duration = Duration::from_secs(2400);
/// Proofs known by less than half of the nodes weigh at most this part of the others
const MINORITY: u64 = 5;

pub struct Proof {
    /// The weight of the proof: 1 for 10,000 XEC
    score: u64,
    script: Vec<u8>,
    expires: i64,
    /// When it came, unless it was there at our start
    since: Option<u32>,
}

pub struct Stakes {
    proofs: HashMap<Hash, Proof>,
    /// What each group of nodes has
    lists: HashMap<u32, (HashSet<Hash>, Instant)>,
    start: Instant,
}

/// What a node still has to send after its short list.
#[derive(Default)]
pub struct Order {
    pub asked: bool,
    keys: (u64, u64),
    missing: HashSet<u64>,
    have: HashSet<Hash>,
}

impl Stakes {
    pub fn new() -> Self {
        Self { proofs: HashMap::new(), lists: HashMap::new(), start: Instant::now() }
    }

    /// Reads the short list of a node, and returns the request for the proofs that we don't know.
    pub fn list(&mut self, order: &mut Order, group: u32, mut data: &[u8]) -> Option<Option<Vec<u8>>> {
        let data = &mut data;
        let key = |data: &mut &[u8]| Some(u64::from_le_bytes(take(data, 8)?.try_into().ok()?));
        order.asked = false;
        order.keys = (key(data)?, key(data)?);
        let total = count(data).filter(|&n| n <= MAX_PROOFS)?;
        let known: HashMap<u64, Hash> = self.proofs.keys().map(|id| (short(order.keys, id), *id)).collect();
        order.missing.clear();
        order.have.clear();
        let (mut request, mut asked, mut skipped) = (vec![], 0u16, 0u16);
        for part in take(data, 6 * total)?.chunks_exact(6) {
            let id = part.iter().rev().fold(0, |sum, &b| sum << 8 | u64::from(b));
            if let Some(hash) = known.get(&id) {
                order.have.insert(*hash);
                skipped += 1;
            } else {
                order.missing.insert(id);
                asked += 1;
                write_count(&mut request, skipped);
                skipped = 0;
            }
        }
        if count(data)? != 0 {
            return None; // Nodes never send full proofs here
        }
        if asked == 0 {
            self.lists.insert(group, (std::mem::take(&mut order.have), Instant::now()));
            self.forget();
            return Some(None);
        }
        let mut out = vec![];
        write_count(&mut out, asked);
        out.extend(request);
        Some(Some(out))
    }

    /// A proof that we asked for. The list of the node counts once it is complete.
    pub fn proof(&mut self, order: &mut Order, group: u32, data: &[u8], now: u32) -> Option<()> {
        let (id, mut proof) = read(data)?;
        if !order.missing.remove(&short(order.keys, &id)) {
            return Some(());
        }
        proof.since = (self.start.elapsed() > WARM).then_some(now);
        if self.proofs.len() < 10 * MAX_PROOFS {
            self.proofs.entry(id).or_insert(proof);
        }
        order.have.insert(id);
        if order.missing.is_empty() {
            self.lists.insert(group, (std::mem::take(&mut order.have), Instant::now()));
            self.forget();
        }
        Some(())
    }

    /// A node left.
    pub fn leave(&mut self, group: u32) {
        self.lists.remove(&group);
    }

    fn forget(&mut self) {
        self.lists.retain(|_, (_, at)| at.elapsed() < FRESH);
        if self.proofs.len() > MAX_PROOFS {
            let lists = &self.lists;
            self.proofs.retain(|id, _| lists.values().any(|(list, _)| list.contains(id)));
        }
    }

    pub fn len(&self) -> usize {
        self.proofs.len()
    }

    /// The script to pay in the block after this one.
    pub fn winner(&self, before: &Hash, time: u32, quorum: usize) -> Option<&[u8]> {
        let lists: Vec<_> = self.lists.values().filter(|(_, at)| at.elapsed() < FRESH).map(|(list, _)| list).collect();
        // Some proofs are only known by half of the nodes: with few answers they would come and go
        if lists.len() < 2 * quorum {
            return None;
        }
        let chance = |id: &Hash, proof: &Proof| {
            let hash = sha256d(&[&before[..], &id[..]].concat());
            let value = hash.iter().rev().fold(0.0, |sum, &b| sum * 256.0 + f64::from(b));
            (256.0 - f64::log2(value)) / proof.score as f64
        };
        let votes = |id: &Hash| lists.iter().filter(|list| list.contains(id)).count();
        let (sure, mut some): (Vec<_>, Vec<_>) = self
            .proofs
            .iter()
            .filter(|(_, p)| p.expires == 0 || p.expires > time.into())
            .filter(|(_, p)| p.since.is_none_or(|at| at + DELAY < time))
            .filter(|(id, _)| votes(id) >= quorum && 4 * votes(id) >= lists.len())
            .partition(|(id, _)| 2 * votes(id) > lists.len());
        // The stakes themselves cannot be checked here: a few nodes could invent a huge one
        let mut room = sure.iter().map(|(_, p)| p.score).sum::<u64>() / MINORITY;
        some.sort_by_key(|(id, p)| (std::cmp::Reverse(votes(id)), p.score, **id));
        some.retain(|(_, p)| {
            let fits = p.score <= room;
            room -= if fits { p.score } else { 0 };
            fits
        });
        sure.into_iter()
            .chain(some)
            .min_by(|a, b| chance(a.0, a.1).total_cmp(&chance(b.0, b.1)))
            .map(|(_, p)| p.script.as_slice())
    }
}

fn write_count(out: &mut Vec<u8>, n: u16) {
    if n < 253 {
        out.push(n as u8);
    } else {
        out.push(253);
        out.extend(n.to_le_bytes());
    }
}

/// Identifier and content of a proof.
fn read(raw: &[u8]) -> Option<(Hash, Proof)> {
    let (mut data, mut total) = (raw, 0u64);
    let head = take(&mut data, 16)?;
    let master = sized(&mut data)?;
    let stakes = count(&mut data).filter(|&n| (1..=MAX_STAKES).contains(&n))?;
    let mut parts = vec![];
    for _ in 0..stakes {
        let start = data;
        take(&mut data, 36)?;
        total = total.checked_add(u64::from_le_bytes(take(&mut data, 8)?.try_into().ok()?))?;
        take(&mut data, 4)?;
        sized(&mut data)?;
        parts.extend(&start[..start.len() - data.len()]);
        take(&mut data, 64)?;
    }
    let script = sized(&mut data)?;
    take(&mut data, 64)?;
    let mut size = vec![];
    write_count(&mut size, stakes as u16);
    let limited = sha256d(&[head, script, &size, &parts].concat());
    let id = sha256d(&[&limited[..], master].concat());
    let proof = Proof { score: total / 1_000_000, script: script[1..].to_vec(), expires: i64::from_le_bytes(head[8..].try_into().ok()?), since: None };
    (data.is_empty() && (2..=100).contains(&script.len()) && (1..=u32::MAX.into()).contains(&proof.score)).then_some((id, proof))
}

/// Some bytes with their length in front, both kept.
fn sized<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
    let size = usize::from(*data.first()?);
    (size < 253).then(|| take(data, size + 1))?
}

/// The first 6 bytes of SipHash-2-4.
fn short(keys: (u64, u64), id: &Hash) -> u64 {
    let mut v = [0x736f6d6570736575 ^ keys.0, 0x646f72616e646f6d ^ keys.1, 0x6c7967656e657261 ^ keys.0, 0x7465646279746573 ^ keys.1];
    let rounds = |v: &mut [u64; 4], count| {
        for _ in 0..count {
            v[0] = v[0].wrapping_add(v[1]);
            v[2] = v[2].wrapping_add(v[3]);
            v[1] = v[1].rotate_left(13) ^ v[0];
            v[3] = v[3].rotate_left(16) ^ v[2];
            v[0] = v[0].rotate_left(32);
            v[2] = v[2].wrapping_add(v[1]);
            v[0] = v[0].wrapping_add(v[3]);
            v[1] = v[1].rotate_left(17) ^ v[2];
            v[3] = v[3].rotate_left(21) ^ v[0];
            v[2] = v[2].rotate_left(32);
        }
    };
    let words = id.chunks_exact(8).map(|part| u64::from_le_bytes(part.try_into().unwrap()));
    for word in words.chain([32 << 56]) {
        v[3] ^= word;
        rounds(&mut v, 2);
        v[0] ^= word;
    }
    v[2] ^= 0xff;
    rounds(&mut v, 4);
    (v[0] ^ v[1] ^ v[2] ^ v[3]) & 0xffff_ffff_ffff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn siphash() {
        // The reference vector for 32 bytes: 0, 1, 2...
        let keys = (0x0706050403020100, 0x0f0e0d0c0b0a0908);
        assert_eq!(short(keys, &std::array::from_fn(|i| i as u8)), 0x7127512f72f27cce & 0xffff_ffff_ffff);
    }

    /// `amount` in units of 10,000 XEC, paid to a script made of `mark`.
    fn proof(amount: u64, mark: u8) -> Vec<u8> {
        let stake = [&[mark; 36][..], &(amount * 1_000_000).to_le_bytes(), &[0; 4], &[1, 7], &[0; 64]].concat();
        [&[0; 16][..], &[1, 2], &[1], &stake, &[2, mark, mark], &[0; 64]].concat()
    }

    fn give(stakes: &mut Stakes, group: u32, list: &[Vec<u8>]) {
        let (mut order, keys) = (Order::default(), [[1u8; 8], [2; 8]].concat());
        let ids = list.iter().flat_map(|p| short((0x0101010101010101, 0x0202020202020202), &read(p).unwrap().0).to_le_bytes()[..6].to_vec());
        let raw = [&keys[..], &[list.len() as u8], &ids.collect::<Vec<_>>(), &[0]].concat();
        let request = stakes.list(&mut order, group, &raw).unwrap();
        assert_eq!(request.is_none(), order.missing.is_empty());
        for p in list {
            stakes.proof(&mut order, group, p, 1000).unwrap();
        }
    }

    #[test]
    fn winner_needs_enough_nodes_and_time() {
        let (small, large, fake) = (proof(1, 1), proof(1_000_000, 2), proof(4_000_000_000, 3));
        let mut stakes = Stakes::new();
        give(&mut stakes, 1, &[small.clone(), large.clone(), fake.clone()]);
        give(&mut stakes, 2, &[large.clone(), small.clone()]);
        assert_eq!(stakes.winner(&[5; 32], 1000, 3), None);
        for group in 3..6 {
            give(&mut stakes, group, &[small.clone(), large.clone()]);
        }
        assert_eq!(stakes.winner(&[5; 32], 1000, 3), None);
        give(&mut stakes, 6, &[small.clone(), large.clone()]);
        assert_eq!(stakes.winner(&[5; 32], 1000, 3), Some(&[2, 2][..]));
        // Known by every node, but too young
        stakes.start = Instant::now().checked_sub(2 * WARM).unwrap();
        stakes.proofs.remove(&read(&fake).unwrap().0);
        for group in 1..7 {
            give(&mut stakes, group, &[small.clone(), large.clone(), fake.clone()]);
        }
        assert_eq!(stakes.winner(&[5; 32], 1000 + DELAY, 3), Some(&[2, 2][..]));
        assert_eq!(stakes.winner(&[5; 32], 1001 + DELAY, 3), Some(&[3, 3][..]));
    }

    #[test]
    fn a_minority_cannot_invent_a_winner() {
        let (real, fake, rare) = (proof(1_000_000, 1), proof(4_000_000_000, 2), proof(200_000, 3));
        let wins = |odd: &[Vec<u8>], mark: u8| {
            let mut stakes = Stakes::new();
            for group in 0..8 {
                // The first one of the list is known by four nodes, the others by three
                let some = &odd[..if group < 3 { odd.len() } else { usize::from(group == 3) }];
                give(&mut stakes, group, &[&[real.clone()][..], some].concat());
            }
            (0..200).filter(|&i| stakes.winner(&[i; 32], 1000, 3) == Some(&[mark, mark][..])).count()
        };
        assert_eq!((wins(&[fake.clone()], 2), wins(&[fake.clone()], 1)), (0, 200));
        // Nor can they push out a real proof that few nodes know
        assert!(wins(&[rare.clone()], 3) > 10 && wins(&[rare.clone(), fake], 3) == wins(&[rare.clone()], 3));
        let small: Vec<_> = (0..20).map(|i| proof(9_000 + i, 4)).collect();
        assert_eq!(wins(&[&[rare.clone()][..], &small].concat(), 3), wins(&[rare], 3));
    }

    #[test]
    fn broken_proofs_are_refused() {
        let good = proof(1000, 1);
        for end in 0..good.len() {
            assert!(read(&good[..end]).is_none());
        }
        assert!(read(&good).is_some() && read(&[&good[..], &[0]].concat()).is_none() && read(&proof(0, 1)).is_none());
    }
}
