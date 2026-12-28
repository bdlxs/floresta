//! The rules of each coin that a miner of empty blocks needs.
use std::sync::Mutex;

use crate::address;
use crate::num::{Hash, Wide, sha256d};
use crate::pow::{Odo, scrypt, skein};
use crate::qubit::qubit;

const COIN: u64 = 100_000_000;
const DGB_ALGOS: [u32; 5] = [0x000, 0x200, 0x600, 0x800, 0xe00];
const SHA256D: u32 = 0x200;
const ALGO_BITS: u32 = 0xf00;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Bch,
    Dgb,
    Xec,
}

/// The fields of a header that the rules look at.
#[derive(Clone, Copy)]
pub struct Past {
    pub height: u32,
    pub version: u32,
    pub time: u32,
    pub bits: u32,
}

pub struct Coin {
    pub kind: Kind,
    pub symbol: &'static str,
    pub test: bool,
    pub magic: [u8; 4],
    pub port: u16,
    pub protocol: u32,
    pub seeds: &'static [&'static str],
    /// How many independent nodes must have checked a block before we mine on it
    pub quorum: usize,
    /// The least ancestors that the difficulty of the next block depends on
    pub depth: usize,
    /// A tip older than this means that we are cut off from the network
    pub stale: u32,
    odo: Mutex<Option<Odo>>,
}

impl Coin {
    pub fn new(symbol: &str, test: bool) -> Option<Self> {
        Some(match symbol {
            "BCH" => Self {
                kind: Kind::Bch,
                symbol: "BCH",
                test,
                magic: if test { [0xda, 0xb5, 0xbf, 0xfa] } else { [0xe3, 0xe1, 0xf3, 0xe8] },
                port: 8333,
                protocol: 70015,
                seeds: &["seed.flowee.cash", "seed-bch.bitcoinforks.org", "btccash-seeder.bitcoinunlimited.info",
                    "seed.bchd.cash", "seed.bch.loping.net", "bchseed.c3-soft.com", "bch.bitjson.com"],
                quorum: if test { 1 } else { 3 },
                depth: 11,
                stale: 12 * 3600,
                odo: Mutex::new(None),
            },
            "DGB" => Self {
                kind: Kind::Dgb,
                symbol: "DGB",
                test,
                magic: if test { [0xfa, 0xbf, 0xb5, 0xda] } else { [0xfa, 0xc3, 0xb6, 0xda] },
                port: 12024,
                protocol: 70017,
                seeds: &["seed.digibyte.io", "seed.diginode.tools", "seed.digibyte.link", "seed.aroundtheblock.app",
                    "seed.tuyul.cc"],
                // One more than Bitcoin Cash, whose blocks cost far more to make
                quorum: if test { 1 } else { 4 },
                depth: 61,
                stale: 1800,
                odo: Mutex::new(None),
            },
            "XEC" => Self {
                kind: Kind::Xec,
                symbol: "XEC",
                protocol: 70016,
                seeds: &["seed.bitcoinabc.org", "seeder.fabien.cash", "seeder.status.cash"],
                ..Self::new("BCH", test)?
            },
            _ => return None,
        })
    }

    /// The version of the blocks that we make.
    pub fn version(&self) -> u32 {
        match self.kind {
            Kind::Dgb => 0x2000_0000 | SHA256D,
            _ => 0x2000_0000,
        }
    }

    pub fn subsidy(&self, height: u32) -> u64 {
        match self.kind {
            Kind::Dgb => dgb_subsidy(height, self.test),
            _ => (50 * COIN).checked_shr(height / if self.test { 150 } else { 210_000 }).unwrap_or(0),
        }
    }

    /// The bits that the block after `past` must have. The newest header comes first.
    pub fn next_bits(&self, past: &[Past], version: u32) -> Option<u32> {
        if self.test {
            return Some(0x207f_ffff);
        }
        match self.kind {
            Kind::Dgb => multishield(past, version & ALGO_BITS),
            _ => asert(past.first()?),
        }
    }

    /// Whether every algorithm is there: one of them can be missing for a hundred blocks.
    pub fn enough(&self, past: &[Past]) -> bool {
        self.kind != Kind::Dgb || self.test || DGB_ALGOS.iter().all(|algo| past.iter().any(|p| p.version & ALGO_BITS == *algo))
    }

    /// Expected hashes, to compare branches of the chain.
    pub fn work(&self, past: &[Past], bits: u32) -> f64 {
        let hashes = |bits| 2f64.powi(256) / Wide::from_bits(bits).map_or(f64::INFINITY, Wide::to_f64);
        if self.kind != Kind::Dgb || self.test {
            return hashes(bits);
        }
        // Every algorithm counts the same, whichever found the block
        let each = DGB_ALGOS.map(|algo| multishield(past, algo).map_or(0.0, |bits| hashes(bits).ln()));
        (each.iter().sum::<f64>() / 5.0).exp()
    }

    pub fn check_pow(&self, header: &[u8; 80], hash: &Hash, version: u32, time: u32, bits: u32) -> bool {
        let Some(target) = Wide::from_bits(bits) else { return false };
        let work = match (self.kind, version & ALGO_BITS) {
            (Kind::Bch | Kind::Xec, _) | (_, SHA256D) => *hash,
            (_, 0x000) => scrypt(header),
            (_, 0x600) => skein(header),
            (_, 0xe00) => {
                let key = time - time % 864_000;
                let mut odo = self.odo.lock().unwrap();
                if odo.as_ref().is_none_or(|odo| odo.key != key) {
                    *odo = Some(Odo::new(key));
                }
                odo.as_ref().unwrap().hash(header)
            }
            (_, 0x800) => qubit(header),
            _ => return false,
        };
        Wide::from_hash(&work) <= target
    }

    /// eCash: 32 % of each block goes to this address.
    pub fn fund(&self, height: u32) -> Option<(u64, Vec<u8>)> {
        let script = address::cash("ecash:prfhcnyqnl5cgrnmlfmms675w93ld7mvvqd0y8lz07", "ecash")?;
        (self.kind == Kind::Xec).then(|| (self.subsidy(height) * 32 / 100, script))
    }

    /// Whether blocks also pay a winner among the stakers.
    pub fn stakes(&self) -> bool {
        self.kind == Kind::Xec && !self.test
    }

    pub fn is_sha256d(&self, version: u32) -> bool {
        self.kind != Kind::Dgb || version & ALGO_BITS == SHA256D
    }

    pub fn script(&self, text: &str) -> Option<Vec<u8>> {
        match (self.kind, self.test) {
            (Kind::Bch, test) => address::cash(text, if test { "bchreg" } else { "bitcoincash" }),
            (Kind::Xec, test) => address::cash(text, if test { "ecregtest" } else { "ecash" }),
            (Kind::Dgb, false) => address::segwit(text, "dgb").or_else(|| address::base58(text, &[30], &[63, 5])),
            (Kind::Dgb, true) => address::segwit(text, "dgbrt").or_else(|| address::base58(text, &[126], &[140])),
        }
    }
}

/// eCash nodes refuse blocks that come too soon after the last ones: the target of a block that
/// they receive now. `seen` holds when the last 17 headers came, newest first.
pub fn real_time_bits(bits: u32, seen: &[u32], now: u32) -> Option<u32> {
    const GAMMA: f64 = 0.927_719_333_629_999_6; // Of 7/6
    let mut limit = Wide::from_bits(0x1d00_ffff)?.to_f64();
    let target = Wide::from_bits(bits)?.to_f64();
    for (blocks, span) in [(1, 150.0), (2, 600.0), (5, 2400.0), (11, 6000.0), (17, 9600.0)] {
        let late = f64::from(now.saturating_sub(*seen.get(blocks - 1)?).max(1));
        limit = limit.min(target * 6.0 * f64::powi(GAMMA, 6) * f64::powi(late / span, 5));
    }
    let size = (f64::log2(limit).max(0.0) as u32 / 8 + 1).max(4);
    let word = (limit / f64::powi(256.0, size as i32 - 3)) as u32;
    let out = if word >= 0x80_0000 { (word >> 8) | (size + 1) << 24 } else { word | size << 24 };
    Some(out).filter(|&out| Wide::from_bits(out) < Wide::from_bits(bits) && word > 0)
}

pub fn block_hash(header: &[u8; 80]) -> Hash {
    sha256d(header)
}

/// Bitcoin Cash and eCash since November 2020: an exponential of how late the chain is (aserti3-2d).
fn asert(last: &Past) -> Option<u32> {
    let limit = Wide::from_bits(0x1d00_ffff)?;
    let height = i64::from(last.height.checked_sub(661_647)?);
    let late = i64::from(last.time) - 1_605_447_844 - 600 * (height + 1);
    let exponent = late * 65_536 / 172_800;
    let (shift, part) = ((exponent >> 16) - 16, (exponent & 0xffff) as u128);
    let factor = 65_536
        + ((195_766_423_245_049 * part + 971_821_376 * part * part + 5_127 * part * part * part + (1 << 47)) >> 48);
    let target = Wide::from_bits(0x1804_dafe)?.mul(factor as u64);
    let target = if shift <= 0 {
        target.shr(shift.unsigned_abs().min(320) as u32)
    } else if i64::from(target.bit_len()) + shift > 256 {
        limit
    } else {
        target.shl(shift as u32)
    };
    Some(if target.is_zero() { 0x0100_0001 } else { target.min(limit).to_bits() })
}

fn median_time(past: &[Past]) -> i64 {
    let mut times: Vec<u32> = past.iter().take(11).map(|p| p.time).collect();
    times.sort_unstable();
    times[times.len() / 2].into()
}

/// DigiByte since block 1,430,000 (MultiShield V4): all algorithms together, then each one.
fn multishield(past: &[Past], algo: u32) -> Option<u32> {
    let limit = Wide::from_bits(0x1e0f_ffff)?;
    if past.len() < 61 {
        return None;
    }
    let last = past.iter().find(|p| p.version & ALGO_BITS == algo)?;
    let span = median_time(past) - median_time(&past[50..]);
    let span = (750 + (span - 750) / 4).clamp(750 * 92 / 100, 750 * 116 / 100);
    let mut target = Wide::from_bits(last.bits)?.mul(span as u64).div(750);
    let turns = i64::from(last.height) + 4 - i64::from(past[0].height);
    for _ in 0..turns {
        target = target.mul(100).div(104);
    }
    for _ in turns..0 {
        target = target.mul(104).div(100);
        if target > limit {
            break;
        }
    }
    Some(target.min(limit).to_bits())
}

fn dgb_subsidy(height: u32, test: bool) -> u64 {
    let (shield, always, speed, week, month) =
        if test { (334, 200, 400, 10, 80) } else { (67_200, 400_000, 1_430_000, 10_080, 80_160) };
    let less = |start: u64, times: u32, part: u64| (0..times).fold(start, |sum, _| sum - sum / part);
    let subsidy = if height < shield {
        match height {
            0..1440 => 72_000 * COIN,
            1440..5760 => 16_000 * COIN,
            _ => 8_000 * COIN,
        }
    } else if height < always {
        less(8_000 * COIN, (height - shield) / week + 1, 200)
    } else if height < speed {
        less(2_459 * COIN, (height - always) / month + 1, 100)
    } else {
        // SECONDS_PER_MONTH is 60 * 60 * 24 * 365 / 12
        let months = u64::from(height - speed) * 15 / 2_628_000;
        (0..months).fold(2_157 * COIN / 2, |sum, _| sum * 98_884 / 100_000)
    };
    if subsidy < COIN { 0 } else { subsidy }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::chain::replay;

    fn real(symbol: &str) -> (Coin, Value) {
        let text = if symbol == "BCH" { include_str!("../start/bch.json") } else if symbol == "XEC" { include_str!("../start/xec.json") } else { include_str!("../start/dgb.json") };
        (Coin::new(symbol, false).unwrap(), serde_json::from_str(text).unwrap())
    }

    #[test]
    fn real_blocks_follow_the_rules() {
        for symbol in ["BCH", "DGB", "XEC"] {
            let (coin, headers) = real(symbol);
            println!("{}", replay(coin, &headers).unwrap());
        }
    }

    #[test]
    fn changed_blocks_are_refused() {
        for (symbol, algo) in [("BCH", "00"), ("XEC", "00"), ("DGB", "00"), ("DGB", "02"), ("DGB", "06"), ("DGB", "08"), ("DGB", "0e")] {
            // The nonce, then the difficulty, of the last block
            for (at, name) in [(152, "proof of work"), (144, "difficulty")] {
                let (coin, mut headers) = real(symbol);
                let list = headers["headers"].as_array_mut().unwrap();
                let index = list.iter().rposition(|h| h.as_str().unwrap()[2..4] == *algo).unwrap();
                list.truncate(index + 1);
                let mut text = list[index].as_str().unwrap().to_string();
                let other = if &text[at..at + 2] == "11" { "12" } else { "11" };
                text.replace_range(at..at + 2, other);
                list[index] = json!(text);
                assert!(replay(coin, &headers).unwrap_err().contains(name), "{symbol} {algo} {name}");
            }
        }
    }

    #[test]
    fn blocks_that_come_too_soon() {
        // The official test: only the last block matters, and the limit stops at 115 seconds
        let (limit, mut seen) = (0x1d00_ffff, [100_000; 17]);
        seen[0] = 118_000;
        let at = |late: u32| real_time_bits(limit, &seen, 118_000 + late).map(|bits| Wide::from_bits(bits).unwrap());
        assert!(at(0) == at(1) && at(114).is_some() && at(115).is_none() && at(3600).is_none());
        assert!((1..114).all(|late| at(late) < at(late + 1)));
        assert_eq!(real_time_bits(limit, &seen[..16], 118_000), None);
    }

    #[test]
    fn rewards() {
        let (bch, dgb) = (Coin::new("BCH", false).unwrap(), Coin::new("DGB", false).unwrap());
        assert_eq!((bch.subsidy(839_999), bch.subsidy(840_000)), (625_000_000, 312_500_000));
        assert_eq!((dgb.subsidy(1_430_000), dgb.subsidy(24_814_461)), (107_850_000_000, 24_242_734_113));
        let (amount, script) = Coin::new("XEC", false).unwrap().fund(900_000).unwrap();
        assert_eq!((amount, crate::num::hex(&script).as_str()), (100_000_000, "a914d37c4c809fe9840e7bfa77b86bd47163f6fb6c6087"));
        assert_eq!((bch.subsidy(u32::MAX), dgb.subsidy(400_000_000)), (0, 0));
    }
}
