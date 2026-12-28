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
/// How many of them can count: the smallest ones never do, so inventing many costs us nothing
const RARE: u64 = 64;
/// How many nodes we ask for the same block
const TRIES: usize = 8;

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
    /// Who got a large part of the blocks that we read
    paid: HashMap<Hash, Vec<Vec<u8>>>,
    /// The next block to read
    pub wanted: Option<Hash>,
    /// Which groups of nodes we asked for each block
    tries: HashMap<Hash, HashSet<u32>>,
    /// How many times nobody was left to ask
    idle: HashMap<Hash, usize>,
    /// Proofs that the network skips for now
    away: HashSet<Hash>,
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
        Self {
            proofs: HashMap::new(),
            lists: HashMap::new(),
            paid: HashMap::new(),
            wanted: None,
            tries: HashMap::new(),
            idle: HashMap::new(),
            away: HashSet::new(),
            start: Instant::now(),
        }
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

    /// The proofs that can win at this time, and whether nearly all nodes know them.
    fn candidates(&self, time: u32, quorum: usize) -> Option<Vec<(&Hash, &Proof, bool)>> {
        let lists: Vec<_> = self.lists.values().filter(|(_, at)| at.elapsed() < FRESH).map(|(list, _)| list).collect();
        // Some proofs are only known by half of the nodes: with few answers they would come and go
        if lists.len() < 2 * quorum {
            return None;
        }
        let votes = |id: &Hash| lists.iter().filter(|list| list.contains(id)).count();
        let (sure, mut some): (Vec<_>, Vec<_>) = self
            .proofs
            .iter()
            .filter(|(_, p)| p.expires == 0 || p.expires > time.into())
            .filter(|(_, p)| p.since.is_none_or(|at| at + DELAY < time))
            .filter(|(id, _)| votes(id) >= quorum && 4 * votes(id) >= lists.len())
            // Half of the nodes can look like a majority of the few that we ask
            .map(|(id, p)| (id, p, 4 * votes(id) >= 3 * lists.len()))
            .partition(|(id, ..)| 2 * votes(id) > lists.len());
        // The stakes themselves cannot be checked here: a few nodes could invent a huge one
        let mut room = sure.iter().map(|(_, p, _)| p.score).sum::<u64>() / MINORITY;
        // None of them can take all the place alone
        let sizes = room.div_ceil(RARE)..=room / 2;
        some.retain(|(_, p, _)| sizes.contains(&p.score));
        // At equal votes, the ones that we have known for longer come first
        some.sort_by_key(|(id, p, _)| (std::cmp::Reverse(votes(id)), p.since, p.score, **id));
        some.retain(|(_, p, _)| {
            let fits = p.score <= room;
            room -= if fits { p.score } else { 0 };
            fits
        });
        Some(sure.into_iter().chain(some).collect())
    }

    /// The script to pay in the block after this one.
    pub fn winner(&self, before: &Hash, time: u32, quorum: usize) -> Option<&[u8]> {
        // Skipped ones keep their place, or others that nobody reviewed would take it
        let mut list = self.candidates(time, quorum)?;
        list.retain(|(id, ..)| !self.away.contains(*id));
        first(&list, before).map(|(_, p, _)| p.script.as_slice())
    }

    /// A proof that half of the nodes know comes and goes for hours: it counts unless the network
    /// paid someone else the last time that it was first. `blocks` holds the last ones, newest
    /// first: hash, parent and time. Sets the block that we have to read, if any.
    pub fn review(&mut self, blocks: &[(Hash, Hash, u32)], quorum: usize) {
        let (mut away, mut wanted) = (HashSet::new(), None);
        let Some(list) = blocks.first().and_then(|b| self.candidates(b.2, quorum)) else { return };
        if list.iter().all(|(.., sure)| *sure) {
            (self.away, self.wanted) = (away, None);
            return;
        }
        // A block that nobody gives, or too large for us, is not worth asking forever
        let lost = |hash: &Hash| {
            let asked = self.tries.get(hash).map_or(0, HashSet::len) + self.idle.get(hash).unwrap_or(&0);
            !self.paid.contains_key(hash) && asked >= TRIES
        };
        let mut turns = HashMap::new();
        for (hash, parent, _) in blocks.iter().filter(|b| !lost(&b.0)) {
            if let Some((id, ..)) = first(&list, parent) {
                turns.entry(*id).or_insert(*hash);
            }
        }
        for (id, proof, _) in list.iter().filter(|(.., sure)| !sure) {
            match turns.get(*id).map(|block| (*block, self.paid.get(block))) {
                Some((_, Some(scripts))) if !scripts.contains(&proof.script) => {
                    away.insert(**id);
                }
                Some((block, None)) => {
                    wanted = wanted.or(Some(block));
                    // Until we know, nothing changes
                    away.extend(self.away.get(*id));
                }
                None => away.extend(self.away.get(*id)),
                _ => {}
            }
        }
        if self.away != away {
            eprintln!("staking proofs that the network skips: {}", away.len());
        }
        (self.away, self.wanted) = (away, wanted);
        self.paid.retain(|hash, _| blocks.iter().any(|b| b.0 == *hash));
        self.tries.retain(|hash, _| blocks.iter().any(|b| b.0 == *hash));
        self.idle.retain(|hash, _| blocks.iter().any(|b| b.0 == *hash));
    }

    /// Every node was asked. The answers have a few more turns to come.
    pub fn nobody_left(&mut self) {
        if let Some(hash) = self.wanted {
            *self.idle.entry(hash).or_default() += 1;
        }
    }

    /// Whether we can ask this group of nodes for the block that we want: once each.
    pub fn ask(&mut self, group: u32) -> bool {
        self.wanted.is_some_and(|hash| self.tries.entry(hash).or_default().insert(group))
    }

    /// Reads the block that we wanted.
    pub fn block(&mut self, raw: &[u8]) -> Option<()> {
        let hash = sha256d(raw.get(..80)?);
        if self.wanted != Some(hash) {
            return Some(());
        }
        self.paid.insert(hash, paid(raw)?);
        self.wanted = None;
        Some(())
    }
}

fn first<'a>(list: &[(&'a Hash, &'a Proof, bool)], before: &Hash) -> Option<(&'a Hash, &'a Proof, bool)> {
    let chance = |id: &Hash, proof: &Proof| {
        let hash = sha256d(&[&before[..], &id[..]].concat());
        let value = hash.iter().rev().fold(0.0, |sum, &b| sum * 256.0 + f64::from(b));
        (256.0 - f64::log2(value)) / proof.score as f64
    };
    list.iter().copied().min_by(|a, b| chance(a.0, a.1).total_cmp(&chance(b.0, b.1)))
}

/// The scripts that get a tenth of a block or more, if its transactions are the ones of its header.
fn paid(raw: &[u8]) -> Option<Vec<Vec<u8>>> {
    let (header, mut data) = raw.split_at_checked(80)?;
    let (mut hashes, mut outputs) = (vec![], vec![]);
    for i in 0..count(&mut data)? {
        let start = data;
        take(&mut data, 4)?;
        for _ in 0..count(&mut data)? {
            take(&mut data, 36)?;
            let size = count(&mut data)?;
            take(&mut data, size)?;
            take(&mut data, 4)?;
        }
        for _ in 0..count(&mut data)? {
            let value = u64::from_le_bytes(take(&mut data, 8)?.try_into().ok()?);
            let size = count(&mut data)?;
            let script = take(&mut data, size)?;
            if i == 0 {
                outputs.push((value, script));
            }
        }
        take(&mut data, 4)?;
        hashes.push(sha256d(&start[..start.len() - data.len()]));
    }
    while hashes.len() > 1 {
        hashes = hashes.chunks(2).map(|pair| sha256d(&[pair[0], *pair.last().unwrap()].concat())).collect();
    }
    if !data.is_empty() || hashes.first()?[..] != header[36..68] {
        return None;
    }
    let total = outputs.iter().try_fold(0u64, |sum, (value, _)| sum.checked_add(*value))?;
    Some(outputs.into_iter().filter(|(value, _)| *value >= total / 10).map(|(_, script)| script.to_vec()).collect())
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
        let (real, fake, rare) = (proof(1_000_000, 1), proof(4_000_000_000, 2), proof(90_000, 3));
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
        let small: Vec<_> = (0..100).map(|i| proof(9_000 + i, 4)).collect();
        // Small ones share what is left of the place: they win a little, and the real one stays
        let (all, alone) = ([&[rare.clone()][..], &small].concat(), wins(&[rare], 3));
        assert!(wins(&all, 3) + wins(&all, 4) >= alone && 4 * wins(&all, 3) >= 3 * alone);
        assert!(wins(&all, 3) + wins(&all, 4) < 60);
    }

    /// A block with two transactions, whose first one pays `mark`.
    fn block(mark: u8) -> Vec<u8> {
        let input = [&[1, 0, 0, 0, 1][..], &[0; 36], &[1, 9], &[0; 4]].concat();
        let pay = |script: &[u8]| [&input[..], &[2], &90u64.to_le_bytes(), &[1, 0x51], &10u64.to_le_bytes(), &[2], script, &[0; 4]].concat();
        let (a, b) = (pay(&[mark, mark]), pay(&[8, 8]));
        let root = sha256d(&[sha256d(&a), sha256d(&b)].concat());
        [&[0; 36][..], &root, &[0; 12], &[2], &a, &b].concat()
    }

    #[test]
    fn a_skipped_proof_leaves_its_place_to_nobody() {
        let mut stakes = Stakes::new();
        let odd: Vec<_> = (0..4).map(|i| proof(90_000 + i, 10 + i as u8)).collect();
        for group in 0..8 {
            give(&mut stakes, group, &[&[proof(1_000_000, 1)][..], if group < 3 { &odd } else { &[] }].concat());
        }
        let ids = |stakes: &Stakes| -> HashSet<Hash> {
            stakes.candidates(1000, 3).unwrap().iter().filter(|(.., sure)| !sure).map(|(id, ..)| **id).collect()
        };
        let some = ids(&stakes);
        assert_eq!(some.len(), 2);
        stakes.away = some.clone();
        assert_eq!(ids(&stakes), some);
        assert!((0..200).all(|i| stakes.winner(&[i; 32], 1000, 3) == Some(&[1, 1][..])));
    }

    #[test]
    fn a_rare_proof_counts_while_the_network_pays_it() {
        let (real, rare) = (proof(1_000_000, 1), proof(200_000, 3));
        let mut stakes = Stakes::new();
        for group in 0..8 {
            give(&mut stakes, group, &[&[real.clone()][..], if group < 5 { std::slice::from_ref(&rare) } else { &[] }].concat());
        }
        let parent = (0..=255).map(|i| [i; 32]).find(|p| stakes.winner(p, 1000, 3) == Some(&[3, 3][..])).unwrap();
        // Nobody gives this block
        for i in 0..20 {
            stakes.review(&[([9; 32], parent, 1000)], 3);
            assert_eq!(stakes.wanted.is_some(), i < TRIES);
            assert!(stakes.ask(i as u32) == (i < TRIES) && !stakes.ask(i as u32));
        }
        // The one before it is read instead, then none when nobody is left to ask
        stakes.review(&[([9; 32], parent, 1000), ([8; 32], parent, 900)], 3);
        assert_eq!(stakes.wanted, Some([8; 32]));
        for _ in 0..TRIES {
            assert!(stakes.wanted.is_some());
            stakes.nobody_left();
            stakes.review(&[([9; 32], parent, 1000), ([8; 32], parent, 900)], 3);
        }
        assert!(stakes.wanted.is_none());
        for (mark, wins) in [(1, 1), (3, 3)] {
            let raw = block(mark);
            let hash = sha256d(&raw[..80]);
            stakes.review(&[(hash, parent, 1000)], 3);
            assert_eq!(stakes.wanted, Some(hash));
            let mut lie = raw.clone();
            let at = raw.windows(2).position(|w| w == [mark, mark]).unwrap();
            lie[at] = 7;
            assert!(stakes.block(&lie).is_none() && stakes.wanted.is_some());
            stakes.block(&raw).unwrap();
            stakes.review(&[(hash, parent, 1000)], 3);
            assert_eq!((stakes.wanted, stakes.winner(&parent, 1000, 3)), (None, Some(&[wins, wins][..])));
            // Without anything to read, the last answer stays
            stakes.review(&[([7; 32], [0; 32], 1000)], 3);
            if stakes.wanted.is_none() {
                assert_eq!(stakes.winner(&parent, 1000, 3), Some(&[wins, wins][..]));
            }
        }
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
