//! The key that proves to the miners that they talk to the right pool.

use std::fs::OpenOptions;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use secp256k1::{Keypair, Parity, Secp256k1};
use sha2::{Digest, Sha256};

/// Reads the secret key, or creates it the first time.
pub fn load(file: &Path) -> io::Result<Keypair> {
    let secp = Secp256k1::new();
    match OpenOptions::new().read(true).open(file) {
        Ok(mut f) => {
            let mut raw = Vec::new();
            f.read_to_end(&mut raw)?;
            Keypair::from_seckey_slice(&secp, &raw).map_err(|e| io::Error::other(format!("{}: {e}", file.display())))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let key = loop {
                let key = Keypair::new(&secp, &mut rand::thread_rng());
                if key.x_only_public_key().1 == Parity::Even {
                    break key;
                }
            };
            let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(file)?;
            f.write_all(&key.secret_bytes())?;
            f.sync_all()?;
            Ok(key)
        }
        Err(e) => Err(e),
    }
}

/// The public key as miners write it: base58, with a version and a checksum.
pub fn public(key: &Keypair) -> String {
    let mut raw = vec![1, 0];
    raw.extend(key.x_only_public_key().0.serialize());
    raw.extend(&Sha256::digest(Sha256::digest(&raw))[..4]);
    let mut digits: Vec<u8> = vec![];
    for byte in raw {
        let mut carry = u32::from(byte);
        for digit in &mut digits {
            carry += u32::from(*digit) << 8;
            *digit = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let letters = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    digits.iter().rev().map(|d| letters[usize::from(*d)] as char).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_like_the_reference() {
        // The example keys of the reference pool
        let secret = [
            101, 153, 94, 177, 150, 49, 244, 120, 164, 111, 250, 92, 241, 229, 69, 9, 30, 254, 149, 14, 174, 172, 116,
            130, 255, 220, 6, 235, 106, 137, 246, 151,
        ];
        let key = Keypair::from_seckey_slice(&Secp256k1::new(), &secret).unwrap();
        assert_eq!(public(&key), "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72");
    }

    #[test]
    fn made_once() {
        let file = std::env::temp_dir().join(format!("bdl-sv2-key-{}", std::process::id()));
        let made = load(&file).unwrap();
        assert_eq!(load(&file).unwrap(), made);
        std::fs::remove_file(file).unwrap();
    }
}
