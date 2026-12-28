//! Proof-of-work hashes of the DigiByte algorithms.
use sha2::{Digest, Sha256};

use crate::num::Hash;

const WORDS: usize = 10;

pub fn scrypt(header: &[u8; 80]) -> Hash {
    let (params, mut out) = (scrypt::Params::new(10, 1, 1).expect("fixed parameters"), [0; 32]);
    scrypt::scrypt(header, header, &params, &mut out).expect("fixed length");
    out
}

pub fn skein(header: &[u8; 80]) -> Hash {
    use skein_hash::digest::generic_array::typenum::U64;
    let first = <skein_hash::Skein512<U64> as skein_hash::Digest>::digest(header);
    Sha256::digest(first.as_slice()).into()
}

/// The generator of Odocrypt: outputs 1, 3, 6, 10... of a linear congruential generator.
struct Random {
    current: u64,
    multiplicand: u64,
    addend: u64,
}

impl Random {
    fn int(&mut self) -> u32 {
        self.addend = self.addend.wrapping_add(self.multiplicand.wrapping_mul(1442695040888963407));
        self.multiplicand = self.multiplicand.wrapping_mul(6364136223846793005);
        self.current = self.current.wrapping_mul(self.multiplicand).wrapping_add(self.addend);
        (self.current >> 32) as u32
    }

    fn long(&mut self) -> u64 {
        let high = u64::from(self.int());
        high << 32 | u64::from(self.int())
    }

    fn below(&mut self, limit: usize) -> usize {
        ((u64::from(self.int()) * limit as u64) >> 32) as usize
    }

    fn permutation(&mut self, size: usize) -> Vec<u16> {
        let mut out: Vec<u16> = (0..size as u16).collect();
        for i in 1..size {
            let other = self.below(i + 1);
            out.swap(i, other);
        }
        out
    }
}

struct Pbox {
    mask: [[u64; WORDS / 2]; 6],
    rotation: [[u32; WORDS / 2]; 5],
}

/// The cipher changes every ten days, with its key.
pub struct Odo {
    pub key: u32,
    small: Vec<Vec<u16>>,
    large: Vec<Vec<u16>>,
    boxes: [Pbox; 2],
    rotations: [u32; 6],
    round_keys: [u16; 84],
}

impl Odo {
    pub fn new(key: u32) -> Self {
        let mut r = Random { current: key.into(), multiplicand: 1, addend: 0 };
        let small = (0..40).map(|_| r.permutation(64)).collect();
        let large = (0..10).map(|_| r.permutation(1024)).collect();
        let boxes = [(); 2].map(|_| Pbox {
            mask: [(); 6].map(|_| [(); 5].map(|_| r.long())),
            rotation: [(); 5].map(|_| [(); 5].map(|_| r.below(63) as u32 + 1)),
        });
        let bits = r.permutation(63);
        let mut rotations = [0; 6];
        for (out, bit) in rotations.iter_mut().zip(&bits[..5]) {
            *out = u32::from(*bit) + 1;
        }
        let sum: u32 = rotations.iter().sum();
        // The sum must be odd
        let last = bits[5..].iter().find(|&&bit| (u32::from(bit) + 1 + sum) % 2 == 1);
        rotations[5] = u32::from(*last.expect("both parities remain")) + 1;
        let round_keys = [(); 84].map(|_| r.below(1 << WORDS) as u16);
        Self { key, small, large, boxes, rotations, round_keys }
    }

    pub fn hash(&self, header: &[u8; 80]) -> Hash {
        let mut state = [0u64; WORDS];
        for (word, part) in state.iter_mut().zip(header.chunks_exact(8)) {
            *word = u64::from_le_bytes(part.try_into().unwrap());
        }
        let mut total = state.iter().fold(0, |sum, word| sum ^ word);
        total ^= total >> 32;
        state.iter_mut().for_each(|word| *word ^= total);
        for key in self.round_keys {
            permute(&mut state, &self.boxes[0]);
            self.substitute(&mut state);
            permute(&mut state, &self.boxes[1]);
            let old = state;
            for i in 0..WORDS {
                state[i] = self.rotations.iter().fold(old[(i + 1) % WORDS], |sum, &by| sum ^ old[i].rotate_left(by));
            }
            for (i, word) in state.iter_mut().enumerate() {
                *word ^= u64::from(key >> i & 1);
            }
        }
        let mut sponge = [0u32; 25];
        for (i, word) in state.iter().enumerate() {
            sponge[2 * i] = *word as u32;
            sponge[2 * i + 1] = (word >> 32) as u32;
        }
        sponge[20] = 1;
        keccak::keccak_p(&mut sponge, 12);
        let mut out = [0; 32];
        for (part, lane) in out.chunks_exact_mut(4).zip(sponge) {
            part.copy_from_slice(&lane.to_le_bytes());
        }
        out
    }

    fn substitute(&self, state: &mut [u64; WORDS]) {
        for (i, word) in state.iter_mut().enumerate() {
            let mut next = 0;
            for j in 0..4 {
                let at = 16 * j;
                next |= u64::from(self.small[4 * i + j][(*word >> at & 63) as usize]) << at;
                next |= u64::from(self.large[i][(*word >> (at + 6) & 1023) as usize]) << (at + 6);
            }
            *word = next;
        }
    }
}

fn permute(state: &mut [u64; WORDS], pbox: &Pbox) {
    for (round, mask) in pbox.mask.iter().enumerate() {
        for (pair, mask) in state.chunks_exact_mut(2).zip(mask) {
            let swap = mask & (pair[0] ^ pair[1]);
            pair[0] ^= swap;
            pair[1] ^= swap;
        }
        if let Some(rotation) = pbox.rotation.get(round) {
            let old = *state;
            for i in 0..WORDS {
                state[3 * i % WORDS] = old[i];
            }
            for (i, by) in rotation.iter().enumerate() {
                state[2 * i] = state[2 * i].rotate_left(*by);
            }
        }
    }
}
