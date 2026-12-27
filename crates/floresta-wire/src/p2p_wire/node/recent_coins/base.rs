// SPDX-License-Identifier: MIT OR Apache-2.0

//! Every unspent coin at some height, on disk.
//!
//! It starts from a UTXO snapshot written by Bitcoin Core (`dumptxoutset`), accepted only if
//! its contents match a hash given by the user, and only ever moves forward by whole blocks.
//! The coins and the block they belong to change in the same atomic transaction.
use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::fs::File;
use std::io::BufReader;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use bitcoin::Block;
use bitcoin::BlockHash;
use bitcoin::Network;
use bitcoin::OutPoint;
use bitcoin::Txid;
use bitcoin::hashes::Hash;
use bitcoin::hashes::HashEngine;
use bitcoin::hashes::sha256;
use bitcoin::hashes::sha256d;
use bitcoin::hex::FromHex;
use bitcoin::secp256k1::PublicKey;
use floresta_chain::pruned_utreexo::consensus::Consensus;
use redb::Database;
use redb::Durability;
use redb::ReadOnlyTable;
use redb::ReadableDatabase;
use redb::ReadableTable;
use redb::TableDefinition;

use super::Coin;

pub(super) type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

type Key = [u8; 36];

const COINS: TableDefinition<&Key, &[u8]> = TableDefinition::new("coins");
/// Holds the height and hash of the last block applied. Absent until an import is complete.
const TIP: TableDefinition<(), (u32, &[u8; 32])> = TableDefinition::new("tip");

const CACHE_BYTES: usize = 64 << 20;
const IMPORT_CACHE_BYTES: usize = 512 << 20;
const IMPORT_BATCH: u64 = 4_000_000;

pub(in crate::p2p_wire::node) struct CoinBase {
    db: Arc<Database>,
    coins: ReadOnlyTable<&'static Key, &'static [u8]>,
    tip: (u32, BlockHash),
}

/// Sorts like the coins of a snapshot: by txid, then by output.
fn key(p: &OutPoint) -> Key {
    let mut key = [0; 36];
    key[..32].copy_from_slice(p.txid.as_byte_array());
    key[32..].copy_from_slice(&p.vout.to_be_bytes());
    key
}

fn encode(coin: &Coin) -> Vec<u8> {
    let mut data = Vec::with_capacity(12 + coin.script.len());
    data.extend(coin.code.to_le_bytes());
    data.extend(coin.value.to_le_bytes());
    data.extend(&coin.script);
    data
}

fn decode(data: &[u8]) -> Option<Coin> {
    Some(Coin {
        code: u32::from_le_bytes(data.get(..4)?.try_into().ok()?),
        value: u64::from_le_bytes(data.get(4..12)?.try_into().ok()?),
        script: data[12..].into(),
    })
}

/// The `hash_serialized_3` of Bitcoin Core, to compare two sets of coins.
struct SetHash(sha256::HashEngine);

impl SetHash {
    fn new() -> Self {
        Self(sha256d::Hash::engine())
    }

    fn add(&mut self, key: &Key, data: &[u8]) {
        let script = &data[12..];
        let mut buf = Vec::with_capacity(64 + script.len());
        buf.extend(&key[..32]);
        buf.extend(key[32..].iter().rev());
        buf.extend(&data[..12]);
        match script.len() {
            len @ 0..=0xfc => buf.push(len as u8),
            len => {
                buf.push(0xfd);
                buf.extend((len as u16).to_le_bytes());
            }
        }
        buf.extend(script);
        self.0.input(&buf);
    }

    fn finish(self) -> sha256d::Hash {
        sha256d::Hash::from_engine(self.0)
    }
}

/// Reads the compact encodings of a Bitcoin Core snapshot.
struct Snapshot<R>(R);

impl<R: Read> Snapshot<R> {
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut buf = [0; N];
        self.0.read_exact(&mut buf)?;
        Ok(buf)
    }

    fn compact_size(&mut self) -> Result<u64> {
        Ok(match self.bytes::<1>()?[0] {
            0xfd => u16::from_le_bytes(self.bytes()?).into(),
            0xfe => u32::from_le_bytes(self.bytes()?).into(),
            0xff => u64::from_le_bytes(self.bytes()?),
            n => n.into(),
        })
    }

    fn varint(&mut self) -> Result<u64> {
        let mut n = 0u64;
        loop {
            let [byte] = self.bytes()?;
            n = (n.checked_mul(128).ok_or("varint")?) | u64::from(byte & 0x7f);
            if byte & 0x80 == 0 {
                return Ok(n);
            }
            n = n.checked_add(1).ok_or("varint")?;
        }
    }

    fn amount(&mut self) -> Result<u64> {
        let x = self.varint()?;
        if x == 0 {
            return Ok(0);
        }
        let x = x - 1;
        let (e, x) = ((x % 10) as u32, x / 10);
        let n = match e {
            0..=8 => (x / 9) * 10 + x % 9 + 1,
            _ => x + 1,
        };
        n.checked_mul(10u64.pow(e))
            .ok_or_else(|| "bad amount".into())
    }

    fn script(&mut self) -> Result<Vec<u8>> {
        Ok(match self.varint()? {
            0 => [&[0x76, 0xa9, 20][..], &self.bytes::<20>()?, &[0x88, 0xac]].concat(),
            1 => [&[0xa9, 20][..], &self.bytes::<20>()?, &[0x87]].concat(),
            n @ 2..=3 => [&[33, n as u8][..], &self.bytes::<32>()?, &[0xac]].concat(),
            n @ 4..=5 => {
                let point = [&[n as u8 - 2][..], &self.bytes::<32>()?].concat();
                let point = PublicKey::from_slice(&point)?.serialize_uncompressed();
                [&[65][..], &point, &[0xac]].concat()
            }
            n if n - 6 <= 10_000 => {
                let mut script = vec![0; n as usize - 6];
                self.0.read_exact(&mut script)?;
                script
            }
            _ => return Err("script too long".into()),
        })
    }
}

/// Applies the blocks that follow the tip, all or nothing, and returns the new tip.
pub(super) fn advance(
    db: &Database,
    tip: (u32, BlockHash),
    blocks: impl Iterator<Item = Result<Block>>,
) -> Result<(u32, BlockHash)> {
    let (mut height, mut hash) = tip;
    // `None` for a spent coin. Those created and spent here never reach the disk.
    let mut changes: BTreeMap<Key, Option<Vec<u8>>> = BTreeMap::new();
    for block in blocks {
        let block = block?;
        if block.header.prev_blockhash != hash {
            return Err("blocks out of order".into());
        }
        (height, hash) = (height + 1, block.block_hash());
        for tx in &block.txdata {
            for input in tx.input.iter().filter(|_| !tx.is_coinbase()) {
                let key = key(&input.previous_output);
                if !matches!(changes.remove(&key), Some(Some(_))) {
                    changes.insert(key, None);
                }
            }
            let txid = tx.compute_txid();
            for (vout, output) in tx.output.iter().enumerate() {
                if !Consensus::is_unspendable(&output.script_pubkey) {
                    let coin = Coin::new(output, height, tx.is_coinbase());
                    let p = OutPoint::new(txid, vout as u32);
                    changes.insert(key(&p), Some(encode(&coin)));
                }
            }
        }
    }
    let mut write = db.begin_write()?;
    // Otherwise reopening after a crash reads the whole file
    write.set_quick_repair(true);
    {
        let mut table = write.open_table(COINS)?;
        for (key, change) in &changes {
            match change {
                Some(data) => drop(table.insert(key, &data[..])?),
                None => drop(table.remove(key)?.ok_or("a spent coin is missing")?),
            }
        }
        (write.open_table(TIP)?).insert((), (height, hash.as_byte_array()))?;
    }
    write.commit()?;
    Ok((height, hash))
}

impl CoinBase {
    /// Opens the coins saved in `dir`, or `None` if there is no complete set.
    pub fn open(dir: &Path) -> Result<Option<Self>> {
        let path = dir.join("coins.redb");
        if !path.exists() {
            return Ok(None);
        }
        let db = Database::builder().set_cache_size(CACHE_BYTES).open(path)?;
        let read = db.begin_read()?;
        let tip = match read.open_table(TIP) {
            Ok(table) => (table.get(())?).map(|tip| {
                let (height, hash) = tip.value();
                (height, BlockHash::from_byte_array(*hash))
            }),
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(e) => return Err(e.into()),
        };
        let Some(tip) = tip else { return Ok(None) };
        let coins = read.open_table(COINS)?;
        Ok(Some(Self {
            db: Arc::new(db),
            coins,
            tip,
        }))
    }

    /// Imports a snapshot whose contents must match `expected`, Core's `hash_serialized_3`.
    /// The file only names its block, so the height has to be given.
    pub fn import(
        dir: &Path,
        snapshot: &Path,
        network: Network,
        height: u32,
        expected: &str,
    ) -> Result<Self> {
        let expected = <[u8; 32]>::from_hex(expected)?;
        fs::create_dir_all(dir)?;
        let path = dir.join("coins.redb");
        if path.exists() {
            // An import that didn't finish: `open` found no tip in it
            fs::remove_file(&path)?;
        }
        let mut input = Snapshot(BufReader::with_capacity(1 << 20, File::open(snapshot)?));
        if input.bytes()? != *b"utxo\xff" || u16::from_le_bytes(input.bytes()?) != 2 {
            return Err("not a version 2 snapshot of Bitcoin Core".into());
        }
        if input.bytes()? != network.magic().to_bytes() {
            return Err("the snapshot is for another network".into());
        }
        let block = BlockHash::from_byte_array(input.bytes()?);
        let count = u64::from_le_bytes(input.bytes()?);
        tracing::info!("Importing {count} coins at block {height} {block}");

        let db = Database::builder()
            .set_cache_size(IMPORT_CACHE_BYTES)
            .create(&path)?;
        let (mut hash, mut done) = (SetHash::new(), 0);
        while done < count {
            let mut write = db.begin_write()?;
            write.set_durability(Durability::None)?;
            {
                let mut table = write.open_table(COINS)?;
                let batch = (done + IMPORT_BATCH).min(count);
                while done < batch {
                    let txid = Txid::from_byte_array(input.bytes()?);
                    let mut outputs = BTreeMap::new();
                    for _ in 0..input.compact_size()? {
                        let vout = u32::try_from(input.compact_size()?)?;
                        let coin = Coin {
                            code: u32::try_from(input.varint()?)?,
                            value: input.amount()?,
                            script: input.script()?.into(),
                        };
                        outputs.insert(key(&OutPoint::new(txid, vout)), encode(&coin));
                        done += 1;
                    }
                    for (key, data) in &outputs {
                        hash.add(key, data);
                        table.insert(key, &data[..])?;
                    }
                }
            }
            write.commit()?;
            tracing::info!("Imported {done} coins of {count}");
        }
        let found = hash.finish();
        if done != count || input.0.read(&mut [0])? != 0 {
            return Err("the snapshot doesn't hold the number of coins it announces".into());
        }
        if found.to_byte_array().iter().rev().ne(expected.iter()) {
            return Err(format!("wrong snapshot: its hash is {found}").into());
        }
        let mut write = db.begin_write()?;
        write.set_quick_repair(true);
        (write.open_table(TIP)?).insert((), (height, block.as_byte_array()))?;
        write.commit()?;
        drop(db);
        tracing::info!("Imported {count} coins, hash {found}");
        Self::open(dir)?.ok_or_else(|| "incomplete import".into())
    }

    pub fn tip(&self) -> (u32, BlockHash) {
        self.tip
    }

    pub fn get(&self, p: &OutPoint) -> Result<Option<Coin>> {
        let Some(data) = self.coins.get(&key(p))? else {
            return Ok(None);
        };
        Ok(Some(decode(data.value()).ok_or("damaged coin")?))
    }

    /// What [`advance`] needs to work in another thread. Reads keep seeing the current tip.
    pub fn writer(&self) -> (Arc<Database>, (u32, BlockHash)) {
        (self.db.clone(), self.tip)
    }

    /// Reads from the tip written by [`advance`].
    pub fn reload(&mut self, tip: (u32, BlockHash)) -> Result<()> {
        self.coins = self.db.begin_read()?.open_table(COINS)?;
        self.tip = tip;
        Ok(())
    }

    /// Core's `hash_serialized_3` and the number of coins, once the recent changes are applied:
    /// the coins created since, and whether one of ours was spent.
    pub fn set_hash<'a>(
        &self,
        recent: impl Iterator<Item = (&'a OutPoint, &'a Coin)>,
        spent: impl Fn(&OutPoint) -> bool,
    ) -> Result<(sha256d::Hash, u64)> {
        let recent: BTreeMap<_, _> = recent.map(|(p, coin)| (key(p), encode(coin))).collect();
        let mut recent = recent.into_iter().peekable();
        let (mut hash, mut count) = (SetHash::new(), 0);
        for entry in self.coins.iter()? {
            let (saved, data) = entry?;
            let saved = saved.value();
            while let Some((key, data)) = recent.next_if(|(key, _)| key < saved) {
                hash.add(&key, &data);
                count += 1;
            }
            let vout = u32::from_be_bytes(saved[32..].try_into()?);
            if !spent(&OutPoint::new(Txid::from_slice(&saved[..32])?, vout)) {
                hash.add(saved, data.value());
                count += 1;
            }
        }
        for (key, data) in recent {
            hash.add(&key, &data);
            count += 1;
        }
        Ok((hash.finish(), count))
    }
}

#[cfg(test)]
mod tests;
