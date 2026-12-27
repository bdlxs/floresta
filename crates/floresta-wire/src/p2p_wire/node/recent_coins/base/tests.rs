// SPDX-License-Identifier: MIT OR Apache-2.0

use bitcoin::Amount;
use bitcoin::ScriptBuf;
use bitcoin::Sequence;
use bitcoin::Transaction;
use bitcoin::TxIn;
use bitcoin::TxOut;
use bitcoin::Witness;
use bitcoin::absolute::LockTime;
use bitcoin::constants::genesis_block;
use bitcoin::transaction::Version;
use tempfile::TempDir;

use super::*;

/// The generator point, whose Y coordinate is even.
const G: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

fn id(n: u8) -> Txid {
    Txid::from_byte_array([n; 32])
}

/// A snapshot of four coins: a compressed key, an uncompressed one, and two plain scripts.
fn snapshot(block: BlockHash) -> Vec<u8> {
    let g = Vec::from_hex(G).unwrap();
    let mut file = b"utxo\xff\x02\x00".to_vec();
    file.extend(Network::Regtest.magic().to_bytes());
    file.extend(block.as_byte_array());
    file.extend(4u64.to_le_bytes());
    // Height 100 in a coinbase: code 201, as the varint 80 49. 50 BTC is compressed as 50
    file.extend(id(1).as_byte_array());
    file.extend([2, 0, 0x80, 0x49, 50, 2]);
    file.extend(&g);
    file.extend([5, 0x80, 0x49, 50, 4]);
    file.extend(&g);
    // Height 7, 1 satoshi, then none at all. A script of one byte has size 7
    file.extend(id(2).as_byte_array());
    file.extend([2, 1, 14, 1, 7, 0x51]);
    file.extend([0xfd, 0x2c, 0x01, 14, 0, 7, 0x52]);
    file
}

fn hash_of(entries: &[(OutPoint, Coin)]) -> String {
    let mut hash = SetHash::new();
    for (p, coin) in entries {
        hash.add(&key(p), &encode(coin));
    }
    hash.finish().to_string()
}

fn coin(value: u64, code: u32, script: &str) -> Coin {
    let script = Vec::from_hex(script).unwrap().into();
    Coin {
        value,
        code,
        script,
    }
}

fn expected() -> Vec<(OutPoint, Coin)> {
    let y = "483ada7726a3c4655da4fbfc0e1108a8fd17b448a68554199c47d08ffb10d4b8";
    let full = 50 * 100_000_000;
    vec![
        (
            OutPoint::new(id(1), 0),
            coin(full, 201, &format!("2102{G}ac")),
        ),
        (
            OutPoint::new(id(1), 5),
            coin(full, 201, &format!("4104{G}{y}ac")),
        ),
        (OutPoint::new(id(2), 1), coin(1, 14, "51")),
        (OutPoint::new(id(2), 300), coin(0, 14, "52")),
    ]
}

fn import(dir: &TempDir, file: &[u8], hash: &str) -> Result<CoinBase> {
    let path = dir.path().join("snapshot");
    fs::write(&path, file).unwrap();
    CoinBase::import(dir.path(), &path, Network::Regtest, 7, hash)
}

#[test]
fn imports_every_encoding_and_checks_the_hash() {
    let dir = TempDir::new().unwrap();
    let block = BlockHash::from_byte_array([3; 32]);
    let (file, good) = (snapshot(block), hash_of(&expected()));

    assert!(import(&dir, &file, &"11".repeat(32)).is_err());
    assert!(
        CoinBase::open(dir.path()).unwrap().is_none(),
        "refused import"
    );
    assert!(import(&dir, &file[..file.len() - 1], &good).is_err());
    assert!(import(&dir, &[&file[..], &[0]].concat(), &good).is_err());
    let mut other = file.clone();
    other[7] ^= 1;
    assert!(import(&dir, &other, &good).is_err(), "other network");

    let base = import(&dir, &file, &good).unwrap();
    assert_eq!(base.tip(), (7, block));
    for (p, coin) in expected() {
        assert_eq!(encode(&base.get(&p).unwrap().unwrap()), encode(&coin));
    }
    assert!(base.get(&OutPoint::new(id(1), 1)).unwrap().is_none());
    let (hash, count) = base.set_hash(std::iter::empty(), |_| false).unwrap();
    assert_eq!((hash.to_string(), count), (good, 4));
}

fn apply(base: &mut CoinBase, blocks: &[Block]) -> Result<()> {
    let (db, tip) = base.writer();
    base.reload(advance(&db, tip, blocks.iter().cloned().map(Ok))?)
}

fn block(parent: BlockHash, spends: &[OutPoint], value: u64) -> Block {
    let mut block = genesis_block(Network::Regtest);
    block.header.prev_blockhash = parent;
    let inputs = spends.iter().map(|p| TxIn {
        previous_output: *p,
        script_sig: ScriptBuf::new(),
        sequence: Sequence::MAX,
        witness: Witness::default(),
    });
    let output = TxOut {
        value: Amount::from_sat(value),
        script_pubkey: ScriptBuf::from_bytes(vec![0x51]),
    };
    block.txdata = vec![Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: inputs.collect(),
        output: vec![output],
    }];
    block
}

#[test]
fn advances_by_whole_blocks_or_not_at_all() {
    let dir = TempDir::new().unwrap();
    let start = BlockHash::from_byte_array([3; 32]);
    let good = hash_of(&expected());
    let mut base = import(&dir, &snapshot(start), &good).unwrap();
    let [a, b] = [OutPoint::new(id(2), 1), OutPoint::new(id(2), 300)];

    let first = block(start, &[a], 11);
    let middle = OutPoint::new(first.txdata[0].compute_txid(), 0);
    let second = block(first.block_hash(), &[middle], 12);
    let last = OutPoint::new(second.txdata[0].compute_txid(), 0);

    // The second block spends a coin that doesn't exist: the first one must not remain
    let wrong = block(first.block_hash(), &[OutPoint::new(id(9), 0)], 13);
    assert!(apply(&mut base, &[first.clone(), wrong]).is_err());
    assert!(
        apply(&mut base, std::slice::from_ref(&second)).is_err(),
        "gap"
    );
    assert_eq!(base.tip(), (7, start));
    assert!(base.get(&a).unwrap().is_some());

    apply(&mut base, &[first, second.clone()]).unwrap();
    drop(base);
    let base = CoinBase::open(dir.path()).unwrap().unwrap();
    assert_eq!(base.tip(), (9, second.block_hash()));
    assert!(base.get(&a).unwrap().is_none() && base.get(&middle).unwrap().is_none());
    assert!(base.get(&b).unwrap().is_some());
    let new = base.get(&last).unwrap().unwrap();
    assert_eq!((new.value, new.height()), (12, 9));

    // The hash with recent changes is the one of the resulting set
    let extra = (OutPoint::new(id(0), 3), coin(5, 20, "53"));
    let mut set = vec![extra];
    set.extend(expected().into_iter().filter(|(p, _)| *p != a && *p != b));
    set.push((last, new));
    set.sort_by_key(|(p, _)| key(p));
    let recent = [(OutPoint::new(id(0), 3), coin(5, 20, "53"))];
    let recent = recent.iter().map(|(p, coin)| (p, coin));
    let (hash, count) = base.set_hash(recent, |p| *p == b).unwrap();
    assert_eq!((hash.to_string(), count), (hash_of(&set), 4));
}
