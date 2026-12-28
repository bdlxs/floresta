//! The encrypted connection with a miner.

use std::io::{self, ErrorKind, Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use noise_sv2::{AEAD_MAC_LEN, ELLSWIFT_ENCODING_SIZE, NoiseDecryptor, NoiseEncryptor, Responder};
use secp256k1::Keypair;

use crate::messages::{self, HEADER};

/// Miners check these dates against their own clock, which may be late.
const EARLY: u32 = 3600;
const VALID: u32 = 2 * 86_400;
/// A block of the cipher can't be longer, sizes have 16 bits.
const CHUNK: usize = 65_535 - AEAD_MAC_LEN;

fn refused(_: noise_sv2::AeadError) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "encryption")
}

/// Server side of the handshake.
pub fn accept<S: Read + Write>(stream: &mut S, key: Keypair) -> io::Result<(NoiseEncryptor, NoiseDecryptor)> {
    let mut first = [0; ELLSWIFT_ENCODING_SIZE];
    stream.read_exact(&mut first)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(io::Error::other)?.as_secs() as u32;
    let mut responder = Responder::new(key, VALID);
    let (second, engine) =
        responder.step_1_with_now_rng(first, now - EARLY, &mut rand::thread_rng()).map_err(refused)?;
    stream.write_all(&second)?;
    Ok(engine.into_split())
}

pub fn send(stream: &mut impl Write, cipher: &mut NoiseEncryptor, frame: &[u8]) -> io::Result<()> {
    let (header, payload) = frame.split_at(HEADER);
    let mut wire = Vec::with_capacity(frame.len() + 2 * AEAD_MAC_LEN);
    for part in std::iter::once(header).chain(payload.chunks(CHUNK)) {
        let mut part = part.to_vec();
        cipher.encrypt(&mut part).map_err(refused)?;
        wire.extend(part);
    }
    stream.write_all(&wire)
}

/// Type and content of the next message, `max` bytes at most.
pub fn receive(stream: &mut impl Read, cipher: &mut NoiseDecryptor, max: usize) -> io::Result<(u8, Vec<u8>)> {
    let mut part = |size: usize| -> io::Result<Vec<u8>> {
        let mut raw = vec![0; size + AEAD_MAC_LEN];
        stream.read_exact(&mut raw)?;
        cipher.decrypt(&mut raw).map_err(refused)?;
        Ok(raw)
    };
    let (kind, size) = messages::header(&part(HEADER)?);
    if size > max {
        return Err(io::Error::new(ErrorKind::InvalidData, "message too long"));
    }
    let mut out = Vec::with_capacity(size);
    while out.len() < size {
        out.extend(part((size - out.len()).min(CHUNK))?);
    }
    Ok((kind, out))
}
