//! Hashes and the 256-bit integers of difficulty targets.
use sha2::{Digest, Sha256};

pub type Hash = [u8; 32];

pub fn sha256d(data: &[u8]) -> Hash {
    Sha256::digest(Sha256::digest(data)).into()
}

pub fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok()).collect()
}

/// Hashes are shown in reverse.
pub fn show(hash: &Hash) -> String {
    hash.iter().rev().map(|b| format!("{b:02x}")).collect()
}

pub fn read_hash(text: &str) -> Option<Hash> {
    let mut raw: Hash = unhex(text)?.try_into().ok()?;
    raw.reverse();
    Some(raw)
}

/// Little-endian limbs, wide enough for a target times a 64-bit number.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Wide([u64; 5]);

impl PartialOrd for Wide {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Wide {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.iter().rev().cmp(other.0.iter().rev())
    }
}

impl Wide {
    pub fn from_hash(hash: &Hash) -> Self {
        let mut limbs = [0; 5];
        for (limb, part) in limbs.iter_mut().zip(hash.chunks_exact(8)) {
            *limb = u64::from_le_bytes(part.try_into().unwrap());
        }
        Self(limbs)
    }

    /// The target of a compact form, unless it is zero, negative or too large.
    pub fn from_bits(bits: u32) -> Option<Self> {
        let (size, word) = (bits >> 24, u64::from(bits & 0x7f_ffff));
        if bits & 0x80_0000 != 0 || size > 32 {
            return None;
        }
        let out = if size <= 3 {
            Self([word >> (8 * (3 - size)), 0, 0, 0, 0])
        } else {
            Self([word, 0, 0, 0, 0]).shl(8 * (size - 3))
        };
        (out.0[4] == 0 && !out.is_zero()).then_some(out)
    }

    pub fn to_bits(self) -> u32 {
        let mut size = self.bit_len().div_ceil(8);
        let mut word = if size <= 3 {
            (self.0[0] << (8 * (3 - size))) as u32
        } else {
            self.shr(8 * (size - 3)).0[0] as u32
        };
        if word & 0x80_0000 != 0 {
            word >>= 8;
            size += 1;
        }
        word | size << 24
    }

    pub fn is_zero(&self) -> bool {
        self.0 == [0; 5]
    }

    pub fn bit_len(&self) -> u32 {
        (0..5).rev().find(|&i| self.0[i] != 0).map_or(0, |i| 64 * i as u32 + 64 - self.0[i].leading_zeros())
    }

    pub fn shl(self, by: u32) -> Self {
        let (limbs, bits, mut out) = ((by / 64) as usize, by % 64, [0; 5]);
        for i in limbs..5 {
            out[i] = self.0[i - limbs] << bits;
            if bits > 0 && i > limbs {
                out[i] |= self.0[i - limbs - 1] >> (64 - bits);
            }
        }
        Self(out)
    }

    pub fn shr(self, by: u32) -> Self {
        let (limbs, bits, mut out) = ((by / 64) as usize, by % 64, [0; 5]);
        for i in 0..5usize.saturating_sub(limbs) {
            out[i] = self.0[i + limbs] >> bits;
            if bits > 0 && i + limbs + 1 < 5 {
                out[i] |= self.0[i + limbs + 1] << (64 - bits);
            }
        }
        Self(out)
    }

    pub fn mul(self, by: u64) -> Self {
        let (mut out, mut carry) = ([0; 5], 0u128);
        for i in 0..5 {
            carry += u128::from(self.0[i]) * u128::from(by);
            out[i] = carry as u64;
            carry >>= 64;
        }
        Self(out)
    }

    pub fn div(self, by: u64) -> Self {
        let (mut out, mut rest) = ([0; 5], 0u128);
        for i in (0..5).rev() {
            rest = rest << 64 | u128::from(self.0[i]);
            out[i] = (rest / u128::from(by)) as u64;
            rest %= u128::from(by);
        }
        Self(out)
    }

    pub fn to_f64(self) -> f64 {
        self.0.iter().rev().fold(0.0, |sum, &limb| sum * 2f64.powi(64) + limb as f64)
    }

    pub fn show(&self) -> String {
        self.0[..4].iter().rev().map(|limb| format!("{limb:016x}")).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_targets() {
        for bits in [0x1d00_ffff, 0x1804_dafe, 0x207f_ffff, 0x1b04_04cb, 0x1e0f_fff0, 0x0312_3456] {
            assert_eq!(Wide::from_bits(bits).unwrap().to_bits(), bits);
        }
        for bits in [0, 0x1d80_ffff, 0x2100_ffff, 0x0100_0001] {
            assert!(Wide::from_bits(bits).is_none(), "{bits:x}");
        }
        assert_eq!(Wide::from_bits(0x1d00_ffff).unwrap().show(), format!("00000000ffff{}", "0".repeat(52)));
    }

    #[test]
    fn arithmetic() {
        let one = Wide::from_bits(0x1804_dafe).unwrap();
        assert_eq!(one.mul(1_000_003).div(1_000_003), one);
        assert_eq!(one.shl(70).shr(70), one);
        assert!(one.mul(2) > one && one.shr(1) < one);
        assert_eq!(one.shl(3), one.mul(8));
    }
}
