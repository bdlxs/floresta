//! Qubit, one of DigiByte's algorithms: Luffa, CubeHash, SHAvite, SIMD then ECHO, all of 512 bits.
use crate::num::Hash;

type Block = [u8; 64];

pub fn qubit(header: &[u8; 80]) -> Hash {
    echo(&simd(&shavite(&cubehash(&luffa(header)))))[..32].try_into().unwrap()
}

fn words<const N: usize>(data: &[u8]) -> [u32; N] {
    let mut out = [0; N];
    for (word, part) in out.iter_mut().zip(data.chunks_exact(4)) {
        *word = u32::from_le_bytes(part.try_into().unwrap());
    }
    out
}

fn bytes(words: impl IntoIterator<Item = u32>) -> Block {
    let mut out = [0; 64];
    for (part, word) in out.chunks_exact_mut(4).zip(words) {
        part.copy_from_slice(&word.to_le_bytes());
    }
    out
}

const LUFFA_IV: [[u32; 8]; 5] = [
    [0x6d251e69, 0x44b051e0, 0x4eaa6fb4, 0xdbf78465, 0x6e292011, 0x90152df4, 0xee058139, 0xdef610bb],
    [0xc3b44b95, 0xd9d2f256, 0x70eee9a0, 0xde099fa3, 0x5d9b0557, 0x8fc944b3, 0xcf1ccf0e, 0x746cd581],
    [0xf7efc89d, 0x5dba5781, 0x04016ce5, 0xad659c05, 0x0306194f, 0x666d1836, 0x24aa230a, 0x8b264ae7],
    [0x858075d5, 0x36d79cce, 0xe571f7d7, 0x204b1f67, 0x35870c6a, 0x57e9e923, 0x14bcb808, 0x7cde72ce],
    [0x6c68e9be, 0x5ec41e22, 0xc825b7c7, 0xaffb4363, 0xf5df3999, 0x0fc688f1, 0xb07224cc, 0x03e86cea],
];
/// For the words 0 and 4 of each lane
const LUFFA_RC: [[[u32; 8]; 2]; 5] = [
    [
        [0x303994a6, 0xc0e65299, 0x6cc33a12, 0xdc56983e, 0x1e00108f, 0x7800423d, 0x8f5b7882, 0x96e1db12],
        [0xe0337818, 0x441ba90d, 0x7f34d442, 0x9389217f, 0xe5a8bce6, 0x5274baf4, 0x26889ba7, 0x9a226e9d],
    ],
    [
        [0xb6de10ed, 0x70f47aae, 0x0707a3d4, 0x1c1e8f51, 0x707a3d45, 0xaeb28562, 0xbaca1589, 0x40a46f3e],
        [0x01685f3d, 0x05a17cf4, 0xbd09caca, 0xf4272b28, 0x144ae5cc, 0xfaa7ae2b, 0x2e48f1c1, 0xb923c704],
    ],
    [
        [0xfc20d9d2, 0x34552e25, 0x7ad8818f, 0x8438764a, 0xbb6de032, 0xedb780c8, 0xd9847356, 0xa2c78434],
        [0xe25e72c1, 0xe623bb72, 0x5c58a4a4, 0x1e38e2e7, 0x78e38b9d, 0x27586719, 0x36eda57f, 0x703aace7],
    ],
    [
        [0xb213afa5, 0xc84ebe95, 0x4e608a22, 0x56d858fe, 0x343b138f, 0xd0ec4e3d, 0x2ceb4882, 0xb3ad2208],
        [0xe028c9bf, 0x44756f91, 0x7e8fce32, 0x956548be, 0xfe191be2, 0x3cb226e5, 0x5944a28e, 0xa1c4c355],
    ],
    [
        [0xf0d2e9e3, 0xac11d7fa, 0x1bcb66f2, 0x6f2d9bc9, 0x78602649, 0x8edae952, 0x3b6ba548, 0xedae9520],
        [0x5090d577, 0x2d1925ab, 0xb46496ac, 0xd1925ab0, 0x29131ab6, 0x0fc053c3, 0x3f014f0c, 0xfc053c31],
    ],
];

type Lane = [u32; 8];

fn double(s: Lane) -> Lane {
    [s[7], s[0] ^ s[7], s[1], s[2] ^ s[7], s[3] ^ s[7], s[4], s[5], s[6]]
}

fn xor(a: Lane, b: Lane) -> Lane {
    std::array::from_fn(|i| a[i] ^ b[i])
}

fn crumb(v: &mut Lane, at: [usize; 4]) {
    let [mut a, mut b, mut c, mut d] = at.map(|i| v[i]);
    let mut t = a;
    a |= b;
    c ^= d;
    b = !b;
    a ^= d;
    d &= t;
    b ^= d;
    d ^= c;
    c &= a;
    a = !a;
    c ^= b;
    b |= d;
    t ^= b;
    d ^= c;
    c &= b;
    b ^= a;
    for (i, word) in at.into_iter().zip([t, b, c, d]) {
        v[i] = word;
    }
}

fn luffa(header: &[u8; 80]) -> Block {
    let mut data = [0u8; 160];
    data[..80].copy_from_slice(header);
    data[80] = 0x80;
    let (mut v, mut out) = (LUFFA_IV, [0; 16]);
    for (turn, block) in data.chunks_exact(32).enumerate() {
        let mut m = words::<8>(block).map(u32::swap_bytes);
        let all = double(v.into_iter().fold([0; 8], xor));
        v = v.map(|lane| xor(lane, all));
        let b = xor(double(v[0]), v[1]);
        for i in 1..5 {
            v[i] = xor(double(v[i]), v[(i + 1) % 5]);
        }
        v[0] = xor(double(b), v[4]);
        for i in (2..5).rev() {
            v[i] = xor(double(v[i]), v[i - 1]);
        }
        v[1] = xor(double(v[1]), b);
        for (j, lane) in v.iter_mut().enumerate() {
            *lane = xor(*lane, m);
            m = double(m);
            lane[4..].iter_mut().for_each(|word| *word = word.rotate_left(j as u32));
            for r in 0..8 {
                crumb(lane, [0, 1, 2, 3]);
                crumb(lane, [5, 6, 7, 4]);
                for i in 0..4 {
                    let (mut a, mut b) = (lane[i], lane[i + 4]);
                    b ^= a;
                    a = a.rotate_left(2) ^ b;
                    b = b.rotate_left(14) ^ a;
                    a = a.rotate_left(10) ^ b;
                    (lane[i], lane[i + 4]) = (a, b.rotate_left(1));
                }
                lane[0] ^= LUFFA_RC[j][0][r];
                lane[4] ^= LUFFA_RC[j][1][r];
            }
        }
        if turn > 2 {
            out[(turn - 3) * 8..][..8].copy_from_slice(&v.into_iter().fold([0; 8], xor));
        }
    }
    bytes(out.map(u32::swap_bytes))
}

const CUBEHASH_IV: [u32; 32] = [
    0x2aea2a61, 0x50f494d4, 0x2d538b8b, 0x4167d83e, 0x3fee2313, 0xc701cf8c, 0xcc39968e, 0x50ac5695,
    0x4d42c787, 0xa647a8b3, 0x97cf0bef, 0x825b4537, 0xeef864d2, 0xf22090c4, 0xd0e5cd33, 0xa23911ae,
    0xfcd398d9, 0x148fe485, 0x1b017bef, 0xb6444532, 0x6a536159, 0x2ff5781c, 0x91fa7934, 0x0dbadea9,
    0xd65c8a2b, 0xa5a70e75, 0xb1c62456, 0xbc796576, 0x1921c8f7, 0xe7989af1, 0x7795d246, 0xd43e3b44,
];

fn cubehash(data: &Block) -> Block {
    let mut x = CUBEHASH_IV;
    let rounds = |x: &mut [u32; 32], count| {
        for _ in 0..count {
            for (by, low, high) in [(7, 8, 2), (11, 4, 1)] {
                for i in 0..16 {
                    x[16 + i] = x[16 + i].wrapping_add(x[i]);
                }
                let old = *x;
                for i in 0..16 {
                    x[i] = old[i ^ low].rotate_left(by) ^ old[16 + i];
                }
                for i in 0..16 {
                    x[16 + i] = old[16 + (i ^ high)];
                }
            }
        }
    };
    let mut last = [0; 32];
    last[0] = 0x80;
    for block in [&data[..32], &data[32..], &last] {
        for (word, part) in x.iter_mut().zip(words::<8>(block)) {
            *word ^= part;
        }
        rounds(&mut x, 16);
    }
    x[31] ^= 1;
    rounds(&mut x, 160);
    bytes(x)
}

/// SubBytes and MixColumns for the first row; the other rows are rotations of it.
static AES: [u32; 256] = aes_table();

const fn aes_table() -> [u32; 256] {
    let (mut out, mut p, mut q) = ([0; 256], 1u8, 1u8);
    loop {
        // p goes through every value but 0, and q is its inverse
        p = p ^ (p << 1) ^ if p & 0x80 != 0 { 0x1b } else { 0 };
        q ^= q << 1;
        q ^= q << 2;
        q ^= q << 4;
        if q & 0x80 != 0 {
            q ^= 0x09;
        }
        let s = q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4) ^ 0x63;
        out[p as usize] = aes_entry(s);
        if p == 1 {
            break;
        }
    }
    out[0] = aes_entry(0x63);
    out
}

const fn aes_entry(s: u8) -> u32 {
    let twice = (s << 1) ^ if s & 0x80 != 0 { 0x1b } else { 0 };
    u32::from_le_bytes([twice, s, s, twice ^ s])
}

fn aes(x: [u32; 4], key: [u32; 4]) -> [u32; 4] {
    std::array::from_fn(|i| {
        (0..4).fold(key[i], |sum, row| {
            let byte = x[(i + row) % 4] >> (8 * row) & 0xff;
            sum ^ AES[byte as usize].rotate_left(8 * row as u32)
        })
    })
}

const SHAVITE_IV: [u32; 16] = [
    0x72fccdd8, 0x79ca4727, 0x128a077b, 0x40d55aec, 0xd1901a06, 0x430ae307, 0xb29f5cd1, 0xdf07fbfc,
    0x8e45d73d, 0x681ab538, 0xbde86578, 0xdd577e47, 0xe275eade, 0x502d9fcd, 0xb9357178, 0x022a4b9a,
];

fn shavite(data: &Block) -> Block {
    const BITS: u32 = 512;
    let mut block = [0; 128];
    block[..64].copy_from_slice(data);
    block[64] = 0x80;
    block[110..114].copy_from_slice(&BITS.to_le_bytes());
    block[127] = 2; // Bits of the output, as 16 bits
    let mut rk = [0u32; 448];
    rk[..32].copy_from_slice(&words::<32>(&block));
    for u in (32..448).step_by(4) {
        if (u - 32) / 32 % 2 == 0 {
            let x = aes([rk[u - 31], rk[u - 30], rk[u - 29], rk[u - 32]], [0; 4]);
            for i in 0..4 {
                rk[u + i] = x[i] ^ rk[u - 4 + i];
            }
            // The counter is (BITS, 0, 0, 0), in another order each time, the last word inverted
            let counter = match u {
                32 => [BITS, 0, 0, !0],
                164 => [0, 0, 0, !BITS],
                316 => [0, 0, BITS, !0],
                440 => [0, BITS, 0, !0],
                _ => continue,
            };
            for i in 0..4 {
                rk[u + i] ^= counter[i];
            }
        } else {
            for i in 0..4 {
                rk[u + i] = rk[u - 32 + i] ^ rk[u - 7 + i];
            }
        }
    }
    let mut p = SHAVITE_IV;
    for keys in rk.chunks_exact(32) {
        for (half, keys) in keys.chunks_exact(16).enumerate() {
            let at = 8 * half;
            let mut x = std::array::from_fn(|i| p[at + 4 + i] ^ keys[i]);
            for step in 1..4 {
                x = aes(x, std::array::from_fn(|i| keys[4 * step + i]));
            }
            x = aes(x, [0; 4]);
            for i in 0..4 {
                p[at + i] ^= x[i];
            }
        }
        p.rotate_right(4);
    }
    bytes((0..16).map(|i| SHAVITE_IV[i] ^ p[i]))
}

const SIMD_IV: [u32; 32] = [
    0x0ba16b95, 0x72f999ad, 0x9fecc2ae, 0xba3264fc, 0x5e894929, 0x8e9f30e5, 0x2f1daa37, 0xf0f2c558,
    0xac506643, 0xa90635a5, 0xe25b878b, 0xaab7878f, 0x88817f7a, 0x0a02892b, 0x559a7550, 0x598f657e,
    0x7eef60a1, 0x6b70e3e8, 0x9c1714d1, 0xb958e2a8, 0xab02675e, 0xed1c014f, 0xcd8d65bb, 0xfdb7a257,
    0x09254899, 0xd699c7bc, 0x9019b6dc, 0x2b9022e4, 0x8fa14956, 0x21bf9bd3, 0xb94d0943, 0x6ffddc22,
];
const SIMD_ORDER: [[usize; 8]; 4] = [
    [4, 6, 0, 2, 7, 5, 3, 1],
    [15, 11, 12, 8, 9, 13, 10, 14],
    [17, 18, 23, 20, 22, 21, 16, 19],
    [30, 24, 25, 31, 27, 29, 28, 26],
];
/// Offsets of the two halves of a word, and the multiplier
const SIMD_HALVES: [(isize, isize, i32); 4] = [(0, 1, 185), (0, 1, 185), (-256, -128, 233), (-383, -255, 233)];
const SIMD_TURNS: [[u32; 4]; 4] = [[3, 23, 17, 27], [28, 19, 22, 7], [29, 9, 15, 5], [4, 13, 10, 25]];
const SIMD_SWAPS: [usize; 7] = [1, 6, 2, 3, 5, 7, 4];

const fn powers(base: u32) -> [u32; 256] {
    let (mut out, mut i) = ([1; 256], 1);
    while i < 256 {
        out[i] = out[i - 1] * base % 257;
        i += 1;
    }
    out
}

fn simd_step(s: &mut [u32; 32], w: [u32; 8], majority: bool, r: u32, turn: u32, swap: usize) {
    let old: [u32; 8] = std::array::from_fn(|n| s[n].rotate_left(r));
    for n in 0..8 {
        let (a, b, c) = (s[n], s[n + 8], s[n + 16]);
        let mix = if majority { a & b | (a | b) & c } else { (b ^ c) & a ^ c };
        let sum = s[n + 24].wrapping_add(w[n]).wrapping_add(mix);
        s[n] = sum.rotate_left(turn).wrapping_add(old[swap ^ n]);
        s[n + 24] = c;
        s[n + 16] = b;
        s[n + 8] = old[n];
    }
}

fn simd_compress(state: &mut [u32; 32], block: &[u8; 128], last: bool) {
    static ROOT: [u32; 256] = powers(41);
    static SHIFT: [u32; 256] = powers(163);
    // A Fourier transform modulo 257, centred on zero
    let q: [i32; 256] = std::array::from_fn(|i| {
        let start = SHIFT[i] + if last { SHIFT[3 * i % 256] } else { 0 };
        let sum = block.iter().enumerate().fold(start, |sum, (j, &b)| sum + u32::from(b) * ROOT[i * j % 256]);
        let rest = (sum % 257) as i32;
        if rest <= 128 { rest } else { rest - 257 }
    });
    let mut s: [u32; 32] = words(block);
    s.iter_mut().zip(*state).for_each(|(a, b)| *a ^= b);
    for (round, (order, turns)) in SIMD_ORDER.iter().zip(SIMD_TURNS).enumerate() {
        let (low, high, by) = SIMD_HALVES[round];
        for (i, at) in order.iter().enumerate() {
            let w = std::array::from_fn(|k| {
                let half = |offset: isize| (q[(16 * at + 2 * k).strict_add_signed(offset)] * by) as u32;
                (half(low) & 0xffff).wrapping_add(half(high) << 16)
            });
            simd_step(&mut s, w, i > 3, turns[i % 4], turns[(i + 1) % 4], SIMD_SWAPS[(round + i) % 7]);
        }
    }
    for i in 0..4 {
        let w = std::array::from_fn(|k| state[8 * i + k]);
        simd_step(&mut s, w, false, SIMD_TURNS[3][i], SIMD_TURNS[3][(i + 1) % 4], SIMD_SWAPS[(4 + i) % 7]);
    }
    *state = s;
}

fn simd(data: &Block) -> Block {
    let (mut state, mut block) = (SIMD_IV, [0; 128]);
    block[..64].copy_from_slice(data);
    simd_compress(&mut state, &block, false);
    block = [0; 128];
    block[..4].copy_from_slice(&512u32.to_le_bytes());
    simd_compress(&mut state, &block, true);
    bytes(state)
}

fn echo(data: &Block) -> Block {
    const BITS: u32 = 512;
    let mut block = [0; 128];
    block[..64].copy_from_slice(data);
    block[64] = 0x80;
    block[110..112].copy_from_slice(&(BITS as u16).to_le_bytes());
    block[112..116].copy_from_slice(&BITS.to_le_bytes());
    let mut w = [[BITS, 0, 0, 0]; 16];
    for (cell, part) in w[8..].iter_mut().zip(block.chunks_exact(16)) {
        *cell = words(part);
    }
    for round in 0..10 {
        for (i, cell) in w.iter_mut().enumerate() {
            *cell = aes(aes(*cell, [BITS + 16 * round + i as u32, 0, 0, 0]), [0; 4]);
        }
        let old = w;
        let twice = |x: u32| ((x & 0x8080_8080) >> 7) * 27 ^ (x & 0x7f7f_7f7f) << 1;
        for (i, cell) in w.iter_mut().enumerate() {
            let column = i / 4;
            // Rows shift, then each byte is 2a + 3b + c + d
            let [a, b, c, d] = [0, 1, 2, 3].map(|k| (i + k) % 4).map(|row| old[row + 4 * ((column + row) % 4)]);
            *cell = std::array::from_fn(|n| twice(a[n] ^ b[n]) ^ b[n] ^ c[n] ^ d[n]);
        }
    }
    let input: [u32; 16] = words(data);
    bytes((0..16).map(|i| {
        let start = if i % 4 == 0 { BITS } else { 0 };
        start ^ input[i] ^ w[i / 4][i % 4] ^ w[8 + i / 4][i % 4]
    }))
}
