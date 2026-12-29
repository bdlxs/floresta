//! Translates the work between the two versions of the protocol.

use serde_json::Value;
use sha2::{Digest, Sha256};

pub fn sha256d(data: &[u8]) -> [u8; 32] {
    Sha256::digest(Sha256::digest(data)).into()
}

pub fn unhex(text: &str) -> Option<Vec<u8>> {
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let text = text.as_bytes();
    if text.len() % 2 == 1 {
        return None;
    }
    text.chunks(2).map(|c| Some(digit(c[0])? << 4 | digit(c[1])?)).collect()
}

pub fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

/// A job of `mining.notify`.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub id: String,
    pub previous: [u8; 32],
    pub left: Vec<u8>,
    pub right: Vec<u8>,
    pub branch: Vec<[u8; 32]>,
    pub version: u32,
    pub bits: u32,
    pub time: u32,
}

impl Job {
    pub fn read(params: &Value) -> Option<Job> {
        let text = |i: usize| params[i].as_str();
        let number = |i: usize| u32::from_str_radix(text(i)?, 16).ok();
        // V1 reverses each group of 4 bytes
        let mut previous: [u8; 32] = unhex(text(1)?)?.try_into().ok()?;
        previous.chunks_mut(4).for_each(<[u8]>::reverse);
        let branch = params[4].as_array()?.iter().map(|b| unhex(b.as_str()?)?.try_into().ok());
        let job = Job {
            id: text(0)?.to_string(),
            previous,
            left: unhex(text(2)?)?,
            right: unhex(text(3)?)?,
            branch: branch.collect::<Option<_>>()?,
            version: number(5)?,
            bits: number(6)?,
            time: number(7)?,
        };
        let fits = job.left.len() <= 65_535 && job.right.len() <= 65_535 && job.branch.len() <= 255;
        fits.then_some(job)
    }

    pub fn root(&self, extranonce: &[u8]) -> [u8; 32] {
        let coinbase = [&self.left, extranonce, &self.right].concat();
        self.branch.iter().fold(sha256d(&coinbase), |root, next| sha256d(&[root, *next].concat()))
    }
}

/// The highest hash that a share of this difficulty may have, little endian.
pub fn target(difficulty: f64) -> [u8; 32] {
    let mut out = [0; 32];
    // 0xffff * 2^208 / difficulty, as 53 significant bits
    let value = 65_535.0 / difficulty.clamp(1e-15, 1e30);
    let power = value.log2().floor() as i32 - 52;
    let digits = (value / 2f64.powi(power)) as u128;
    let shift = 208 + power;
    if shift + 53 > 256 {
        return [0xff; 32];
    }
    let (byte, bit) = (shift as usize / 8, shift as u32 % 8);
    for (i, b) in (digits << bit).to_le_bytes().iter().enumerate() {
        if let Some(place) = out.get_mut(byte + i) {
            *place = *b;
        }
    }
    out
}

/// What V2 calls the errors of V1.
pub fn reason(error: &Value) -> &'static str {
    match (error[0].as_i64(), error[1].as_str().unwrap_or("").to_lowercase()) {
        (Some(21), _) => "stale-share",
        (_, e) if e.contains("stale") => "stale-share",
        (Some(22), _) => "duplicate-share",
        (_, e) if e.contains("duplicate") => "duplicate-share",
        (Some(23), _) => "difficulty-too-low",
        (_, e) if e.contains("difficulty") => "difficulty-too-low",
        _ => "invalid-share",
    }
}

/// V2 has no password: the choice of the pool may follow the name, `ADDRESS.name/c=PPC,m=PROP`.
/// Otherwise the address tells the coin.
pub fn login(identity: &str) -> (String, String) {
    if let Some((user, choice)) = identity.split_once('/') {
        return (user.to_string(), choice.to_string());
    }
    let lower = identity.to_lowercase();
    let coins =
        [("bxl1", "BXL"), ("dgb1", "DGB"), ("pc1", "PPC"), ("lcc1", "LCC"), ("bitcoincash:", "BCH"), ("ecash:", "XEC")];
    let coin = coins.iter().find(|(start, _)| lower.starts_with(start));
    (identity.to_string(), coin.map_or("x".into(), |(_, coin)| format!("c={coin}")))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn targets() {
        let mut one = [0; 32];
        one[26] = 0xff;
        one[27] = 0xff;
        assert_eq!(target(1.0), one);
        // 0xffff / 2048 = 0x1f.ffe
        let mut t = [0; 32];
        t[24] = 0xe0;
        t[25] = 0xff;
        t[26] = 0x1f;
        assert_eq!(target(2048.0), t);
        assert_eq!(target(1e-15), [0xff; 32]);
        for d in [0.001, 0.37, 3.0, 8192.5, 1e6, 1.4e14] {
            let value = target(d).iter().rev().fold(0.0, |v, b| v * 256.0 + f64::from(*b));
            let wanted = 65_535.0 * 2f64.powi(208) / d;
            assert!((value / wanted - 1.0).abs() < 1e-14, "{d}");
        }
    }

    #[test]
    fn first_block_of_bitcoin() {
        // Its coinbase, cut in the middle, gives the root of its header
        let coinbase = "01000000010000000000000000000000000000000000000000000000000000000000000000ffffffff4d04ffff001d\
            0104455468652054696d65732030332f4a616e2f32303039204368616e63656c6c6f72206f6e206272696e6b206f66207365636f\
            6e64206261696c6f757420666f722062616e6b73ffffffff0100f2052a01000000434104678afdb0fe5548271967f1a67130b710\
            5cd6a828e03909a67962e0ea1f61deb649f6bc3f4cef38c4f35504e51ec112de5c384df7ba0b8d578a4c702b6bf11d5fac00000000";
        let previous = "0102030405060708".repeat(4);
        let (left, rest) = coinbase.split_at(120);
        let job = json!(["7f", previous, left, &rest[16..], [], "20000000", "1d00ffff", "495fab29", true]);
        let job = Job::read(&job).unwrap();
        let root = "3ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a";
        assert_eq!(hex(&job.root(&unhex(&rest[..16]).unwrap())), root);
        assert_eq!(hex(&job.previous), "0403020108070605".repeat(4));
        assert_eq!((job.version, job.bits, job.time), (0x2000_0000, 0x1d00_ffff, 0x495f_ab29));
        assert!(Job::read(&json!(["1", "00"])).is_none());
    }

    #[test]
    fn logins() {
        let both = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(login("bxl1qa.rig"), both("bxl1qa.rig", "c=BXL"));
        assert_eq!(login("bxl1qa.rig/c=BXL,m=PROP"), both("bxl1qa.rig", "c=BXL,m=PROP"));
        assert_eq!(login("ecash:qa"), both("ecash:qa", "c=XEC"));
        assert_eq!(login("lcc1qa.rig"), both("lcc1qa.rig", "c=LCC"));
        assert_eq!(login("bc1qa+nc1qb.rig"), both("bc1qa+nc1qb.rig", "x"));
    }

    #[test]
    fn reasons() {
        assert_eq!(reason(&json!([21, "Stale job", null])), "stale-share");
        assert_eq!(reason(&json!([20, "duplicate share", null])), "duplicate-share");
        assert_eq!(reason(&json!([23, "Low difficulty", null])), "difficulty-too-low");
        assert_eq!(reason(&json!("?")), "invalid-share");
    }
}
