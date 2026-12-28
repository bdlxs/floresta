//! A tiny Stratum V2 miner for the trials, with the messages of a Bitaxe.
//! miner HOST:PORT KEY standard|extended USER SHARES
//! For regtest, where each share is a block: it waits for the next block after each one.

use std::net::TcpStream;
use std::time::Duration;

use bdl_sv2::messages::*;
use bdl_sv2::noise;
use bdl_sv2::work::{hex, sha256d};
use noise_sv2::Initiator;

fn decode(text: &str) -> [u8; 32] {
    let letters = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    let mut out = [0u8; 38];
    for c in text.chars() {
        let mut carry = letters.find(c).expect("base58") as u32;
        for b in out.iter_mut().rev() {
            carry += u32::from(*b) * 58;
            *b = carry as u8;
            carry >>= 8;
        }
    }
    assert_eq!((&out[..2], &sha256d(&out[..34])[..4]), (&[1, 0][..], &out[34..]), "key");
    out[2..34].try_into().unwrap()
}

#[derive(Clone)]
struct Work {
    id: u32,
    time: u32,
    version: u32,
    root: Option<[u8; 32]>,
    branch: Vec<[u8; 32]>,
    left: Vec<u8>,
    right: Vec<u8>,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [to, key, kind, user, shares] = &args[..] else { panic!("HOST:PORT KEY standard|extended USER SHARES") };
    let (extended, wanted) = (kind == "extended", shares.parse::<u32>().unwrap());
    let mut s = TcpStream::connect(to).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let authority = secp256k1::XOnlyPublicKey::from_slice(&decode(key)).unwrap();
    let mut me = Initiator::new(Some(authority));
    use std::io::{Read, Write};
    s.write_all(&me.step_0().unwrap()).unwrap();
    let mut answer = [0; 234];
    s.read_exact(&mut answer).unwrap();
    let (mut out, mut input) = me.step_2(answer).expect("the server has another key").into_split();

    let flags = if extended { 4 } else { 5 };
    let setup = Out::default().u8(0).u16(2).u16(2).u32(flags).short(b"localhost").u16(1);
    let setup = setup.short(b"bitaxe").short(b"BM1370").short(b"").short(b"").frame(SETUP);
    noise::send(&mut s, &mut out, &setup).unwrap();
    let (got, raw) = noise::receive(&mut s, &mut input, 1 << 16).unwrap();
    assert_eq!((got, &raw[..]), (SETUP_OK, &[2, 0, 0, 0, 0, 0][..]));
    let open = Out::default().u32(7).short(user.as_bytes()).u32(1e12f32.to_bits()).raw(&[0xff; 32]);
    let open = if extended { open.u16(2).frame(OPEN_EXTENDED) } else { open.frame(OPEN_STANDARD) };
    noise::send(&mut s, &mut out, &open).unwrap();
    let (got, raw) = noise::receive(&mut s, &mut input, 1 << 16).unwrap();
    if got == OPEN_ERROR {
        println!("refused: {}", String::from_utf8_lossy(&raw[5..]));
        std::process::exit(3);
    }
    let mut m = In(&raw);
    assert_eq!((got, m.u32()), (if extended { OPEN_EXTENDED_OK } else { OPEN_STANDARD_OK }, Some(7)));
    let channel = m.u32().unwrap();
    let mut limit = m.u256().unwrap();
    let size = if extended { m.u16().unwrap() as usize } else { 0 };
    let prefix = m.short().unwrap().to_vec();
    assert!(m.u32().is_some() && m.0.is_empty());

    let (mut future, mut now, mut block) = (None::<Work>, None::<Work>, None::<([u8; 32], u32)>);
    let mut mined = None; // The block that our last share followed
    let (mut sent, mut accepted, mut stale, mut jobs, mut blocks) = (0u32, 0, 0, 0, 0);
    while accepted < wanted {
        // Everything that waits, or the answer to our share
        let mut answered = sent == 0;
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        while now.is_none() || !answered || block.map(|b| b.0) == mined {
            let (kind, raw) = noise::receive(&mut s, &mut input, 1 << 16).unwrap();
            let mut m = In(&raw);
            assert_eq!(m.u32(), Some(channel));
            match kind {
                NEW_JOB | NEW_EXTENDED_JOB => {
                    jobs += 1;
                    let id = m.u32().unwrap();
                    let time = (m.u8() == Some(1)).then(|| m.u32().unwrap());
                    let mut w = Work {
                        id,
                        time: time.unwrap_or(0),
                        version: m.u32().unwrap(),
                        root: None,
                        branch: vec![],
                        left: vec![],
                        right: vec![],
                    };
                    if extended {
                        assert_eq!(m.u8(), Some(1), "version rolling");
                        w.branch = (0..m.u8().unwrap()).map(|_| m.u256().unwrap()).collect();
                        w.left = m.long().unwrap().to_vec();
                        w.right = m.long().unwrap().to_vec();
                    } else {
                        w.root = m.u256();
                    }
                    assert!(m.0.is_empty());
                    if time.is_some() { now = Some(w) } else { future = Some(w) }
                }
                NEW_PREV_HASH => {
                    blocks += 1;
                    let id = m.u32().unwrap();
                    let previous = m.u256().unwrap();
                    let mut w = future.take().filter(|w| w.id == id).expect("job of this block");
                    w.time = m.u32().unwrap();
                    block = Some((previous, m.u32().unwrap()));
                    now = Some(w);
                }
                SET_TARGET => limit = m.u256().unwrap(),
                SUBMIT_OK => {
                    assert_eq!((m.u32(), m.u32()), (Some(sent - 1), Some(1)));
                    accepted += 1;
                    answered = true;
                }
                SUBMIT_ERROR => {
                    assert_eq!(m.u32(), Some(sent - 1));
                    let why = String::from_utf8_lossy(m.short().unwrap()).to_string();
                    assert_eq!(
                        why,
                        "stale-share",
                        "share {}, mined after {:?}, now after {:?}",
                        sent - 1,
                        mined,
                        block
                    );
                    stale += 1;
                    answered = true;
                }
                other => panic!("message {other:#x}"),
            }
        }
        let (w, (previous, bits)) = (now.clone().unwrap(), block.unwrap());
        let extra: Vec<u8> = (0..size).map(|i| (sent >> (8 * i)) as u8).collect();
        let root = w.root.unwrap_or_else(|| {
            let coinbase = [&w.left[..], &prefix, &extra, &w.right].concat();
            w.branch.iter().fold(sha256d(&coinbase), |r, b| sha256d(&[r, *b].concat()))
        });
        let version = w.version | (sent % 4) << 13;
        let mut header = version.to_le_bytes().to_vec();
        header.extend(previous.iter().chain(&root));
        header.extend(w.time.to_le_bytes().iter().chain(&bits.to_le_bytes()).chain(&[0; 4]));
        let start = sent.wrapping_mul(0x0100_0193);
        let nonce = (0..u32::MAX).map(|n| n.wrapping_add(start)).find(|nonce| {
            header[76..].copy_from_slice(&nonce.to_le_bytes());
            sha256d(&header).iter().rev().le(limit.iter().rev())
        });
        let share = Out::default().u32(channel).u32(sent).u32(w.id).u32(nonce.unwrap()).u32(w.time).u32(version);
        let share = if extended { share.short(&extra).frame(SUBMIT_EXTENDED) } else { share.frame(SUBMIT_STANDARD) };
        noise::send(&mut s, &mut out, &share).unwrap();
        sent += 1;
        mined = Some(previous);
    }
    println!("OK {kind}: {accepted} accepted, {stale} stale, {jobs} jobs, {blocks} blocks, prefix {}", hex(&prefix));
}
