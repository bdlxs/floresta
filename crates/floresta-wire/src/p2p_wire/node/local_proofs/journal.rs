// SPDX-License-Identifier: MIT OR Apache-2.0

//! Write-ahead checkpoints. Only the validated chain can commit a checkpoint.
use std::fs;
use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use bitcoin::Block;
use bitcoin::consensus::Decodable;
use bitcoin::consensus::serialize;
use bitcoin::hashes::Hash;
use bitcoin::hashes::sha256;
use floresta_chain::LeafData;
use rustreexo::proof::Proof;
use rustreexo::stump::Stump;

use super::Snapshot;

const VERSION: &[u8] = b"BDLPRF01";
const MAX_RECORD: u64 = 8_000_000;

pub(super) struct Journal {
    path: PathBuf,
    pub limit: usize,
    pub depth: u32,
}

fn setting(name: &str, default: usize, max: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
        .clamp(2, max)
}

impl Journal {
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.join("mining-proofs-v1"),
            limit: setting("FLORESTA_PROOF_COINS", 128, 2048),
            depth: setting("FLORESTA_PROOF_DEPTH", 64, 2048) as u32,
        }
    }

    fn slot(&self, height: u32) -> PathBuf {
        self.path
            .join(format!("{}.snap", height % (self.depth + 1)))
    }

    pub fn stage(&self, next: &Snapshot, block: &Block) -> io::Result<()> {
        let mut bytes = VERSION.to_vec();
        bytes.extend(next.height.to_le_bytes());
        next.stump
            .serialize(&mut bytes)
            .map_err(|_| io::Error::other("stump encoding"))?;
        next.proof.serialize(&mut bytes)?;
        for leaf in &next.coins {
            bytes.extend(serialize(&leaf.block_hash));
            bytes.extend(serialize(&leaf.prevout));
            bytes.extend(serialize(&leaf.header_code));
            bytes.extend(serialize(&leaf.utxo));
        }
        bytes.extend(serialize(block));
        bytes.extend(sha256::Hash::hash(&bytes).to_byte_array());
        if bytes.len() as u64 > MAX_RECORD {
            return Err(io::Error::other("oversized checkpoint"));
        }
        if !self.path.exists() {
            fs::create_dir_all(&self.path)?;
            if let Some(parent) = self.path.parent() {
                File::open(parent)?.sync_all()?;
            }
        }
        let tmp = self.path.join("writing");
        let mut file = File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(tmp, self.path.join("pending"))?;
        File::open(&self.path)?.sync_all()
    }

    pub fn commit(&self, height: u32) -> io::Result<()> {
        fs::rename(self.path.join("pending"), self.slot(height))?;
        File::open(&self.path)?.sync_all()
    }

    pub fn load(&self, height: u32) -> Option<(Snapshot, Arc<Block>)> {
        self.read(self.slot(height), height)
    }

    pub fn recover(
        &self,
        height: u32,
        chain: &impl floresta_chain::ChainBackend,
    ) -> Option<(Snapshot, Arc<Block>)> {
        for path in [
            self.path.join("pending"),
            self.slot(height),
            self.path.join("recovery.snap"),
        ] {
            if let Some(record) = self
                .read(path.clone(), height)
                .filter(|(s, _)| s.matches(chain))
            {
                if path != self.slot(height) {
                    let result = if path.ends_with("pending") {
                        self.commit(height)
                    } else {
                        self.stage(&record.0, &record.1)
                            .and_then(|()| self.commit(height))
                    };
                    if let Err(e) = result {
                        tracing::warn!("Failed to promote verified checkpoint: {e}");
                    }
                }
                return Some(record);
            }
        }
        None
    }

    fn read(&self, path: PathBuf, height: u32) -> Option<(Snapshot, Arc<Block>)> {
        let mut bytes = vec![];
        File::open(path)
            .ok()?
            .take(MAX_RECORD + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_RECORD {
            return None;
        }
        let (body, sum) = bytes.split_at(bytes.len().checked_sub(32)?);
        if sha256::Hash::hash(body).as_byte_array() != sum {
            return None;
        }
        let mut buf = body.strip_prefix(VERSION)?;
        if u32::consensus_decode(&mut buf).ok()? != height {
            return None;
        }
        let stump = Stump::deserialize(&mut buf).ok()?;
        let proof = Proof::deserialize(&mut buf).ok()?;
        if proof.targets.len() > 2048 {
            return None;
        }
        let mut coins = Vec::new();
        for _ in &proof.targets {
            coins.push(Arc::new(LeafData::consensus_decode(&mut buf).ok()?));
        }
        let block = Arc::new(Block::consensus_decode(&mut buf).ok()?);
        let s = Snapshot {
            height,
            tip: block.block_hash(),
            stump,
            coins,
            proof,
        };
        (buf.is_empty()
            && s.valid()
            && block.check_merkle_root()
            && block.check_witness_commitment())
        .then_some((s, block))
    }
}
