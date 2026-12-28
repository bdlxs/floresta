//! Payout addresses to output scripts.
use crate::num::sha256d;

const CHARSET: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
const BASE58: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

fn symbols(text: &str) -> Option<Vec<u8>> {
    text.bytes().map(|c| CHARSET.iter().position(|&x| x == c).map(|i| i as u8)).collect()
}

/// Groups of 5 bits to bytes. The padding must be short and made of zeros.
fn bytes(data: &[u8]) -> Option<Vec<u8>> {
    let (mut out, mut acc, mut bits) = (vec![], 0u32, 0);
    for &value in data {
        acc = (acc << 5 | u32::from(value)) & 0xfff;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    (bits < 5 && acc & ((1 << bits) - 1) == 0).then_some(out)
}

fn one_case(text: &str) -> Option<String> {
    let low = text.to_ascii_lowercase();
    (text == low || text == text.to_ascii_uppercase()).then_some(low)
}

fn key_hash(hash: &[u8]) -> Vec<u8> {
    [&[0x76, 0xa9, 0x14], hash, &[0x88, 0xac]].concat()
}

fn script_hash(hash: &[u8]) -> Vec<u8> {
    [&[0xa9, 0x14], hash, &[0x87]].concat()
}

pub fn cash(address: &str, prefix: &str) -> Option<Vec<u8>> {
    let text = one_case(address)?;
    let data = symbols(text.strip_prefix(prefix)?.strip_prefix(':')?)?;
    let head = prefix.bytes().map(|c| c & 31).chain([0]);
    let mut check = 1u64;
    for value in head.chain(data.iter().copied()) {
        let top = check >> 35;
        check = (check & 0x07_ffff_ffff) << 5 ^ u64::from(value);
        for (i, part) in [0x98f2bc8e61u64, 0x79b76d99e2, 0xf33e5fb3c4, 0xae2eabe2a8, 0x1e4f43e470].iter().enumerate() {
            if top >> i & 1 != 0 {
                check ^= part;
            }
        }
    }
    if check != 1 || data.len() < 8 {
        return None;
    }
    let raw = bytes(&data[..data.len() - 8])?;
    let (&version, hash) = raw.split_first()?;
    match (version, hash.len()) {
        (0, 20) => Some(key_hash(hash)),
        (8, 20) => Some(script_hash(hash)),
        (11, 32) => Some([&[0xaa, 0x20], hash, &[0x87]].concat()),
        _ => None,
    }
}

pub fn segwit(address: &str, prefix: &str) -> Option<Vec<u8>> {
    let text = one_case(address)?;
    let data = symbols(text.strip_prefix(prefix)?.strip_prefix('1')?)?;
    let head = prefix.bytes().map(|c| c >> 5).chain([0]).chain(prefix.bytes().map(|c| c & 31));
    let mut check = 1u32;
    for value in head.chain(data.iter().copied()) {
        let top = check >> 25;
        check = (check & 0x1ff_ffff) << 5 ^ u32::from(value);
        for (i, part) in [0x3b6a57b2u32, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3].iter().enumerate() {
            if top >> i & 1 != 0 {
                check ^= part;
            }
        }
    }
    if data.len() < 7 {
        return None;
    }
    let (version, program) = (data[0], bytes(&data[1..data.len() - 6])?);
    let good = match version {
        0 => check == 1 && matches!(program.len(), 20 | 32),
        1..=16 => check == 0x2bc830a3 && (2..=40).contains(&program.len()),
        _ => false,
    };
    let op = if version == 0 { 0 } else { 0x50 + version };
    good.then(|| [&[op, program.len() as u8], program.as_slice()].concat())
}

pub fn base58(address: &str, keys: &[u8], scripts: &[u8]) -> Option<Vec<u8>> {
    let mut raw = [0u8; 25];
    for c in address.bytes() {
        let mut carry = BASE58.iter().position(|&x| x == c)? as u32;
        for byte in raw.iter_mut().rev() {
            carry += u32::from(*byte) * 58;
            *byte = carry as u8;
            carry >>= 8;
        }
        if carry != 0 {
            return None;
        }
    }
    let ones = address.bytes().take_while(|&c| c == b'1').count();
    if ones != raw.iter().take_while(|&&b| b == 0).count() || sha256d(&raw[..21])[..4] != raw[21..] {
        return None;
    }
    if keys.contains(&raw[0]) {
        Some(key_hash(&raw[1..21]))
    } else {
        scripts.contains(&raw[0]).then(|| script_hash(&raw[1..21]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::num::hex;

    #[test]
    fn known_addresses() {
        // From the specifications of CashAddr and BIP 173/350
        let cash_key = cash("bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a", "bitcoincash").unwrap();
        assert_eq!(hex(&cash_key), "76a91476a04053bda0a88bda5177b86a15c3b29f55987388ac");
        let cash_script = cash("bitcoincash:ppm2qsznhks23z7629mms6s4cwef74vcwvn0h829pq", "bitcoincash").unwrap();
        assert_eq!(hex(&cash_script), "a91476a04053bda0a88bda5177b86a15c3b29f55987387");
        let key = segwit("BC1QW508D6QEJXTDG4Y5R3ZARVARY0C5XW7KV8F3T4", "bc").unwrap();
        assert_eq!(hex(&key), "0014751e76e8199196d454941c45d1b3a323f1433bd6");
        let taproot = segwit("bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqzk5jj0", "bc").unwrap();
        assert_eq!(hex(&taproot)[..4], *"5120");
        assert_eq!(base58("1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN2", &[0], &[5]).unwrap()[..3], [0x76, 0xa9, 0x14]);
        assert_eq!(base58("3J98t1WpEZ73CNmQviecrnyiWrnqRhWNLy", &[0], &[5]).unwrap()[..2], [0xa9, 0x14]);
    }

    #[test]
    fn typos_are_refused() {
        assert!(cash("bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6q", "bitcoincash").is_none());
        assert!(cash("qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a", "bitcoincash").is_none());
        assert!(segwit("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t5", "bc").is_none());
        assert!(segwit("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4", "dgb").is_none());
        assert!(base58("1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN3", &[0], &[5]).is_none());
        assert!(base58("1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN2", &[30], &[63]).is_none());
        assert!(base58("", &[0], &[5]).is_none());
    }
}
