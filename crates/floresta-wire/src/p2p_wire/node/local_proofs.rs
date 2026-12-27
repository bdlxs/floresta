// SPDX-License-Identifier: MIT OR Apache-2.0

//! An authenticated subset of the accumulator, without a full forest.
//!
//! Regtest keeps the first coins it sees. Public test networks keep a sliding window
//! of the newest coins, plus the watched scripts. Mainnet does not track anything.
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use bitcoin::Block;
use bitcoin::BlockHash;
use bitcoin::Network;
use bitcoin::OutPoint;
use bitcoin::ScriptBuf;
use bitcoin::Transaction;
use bitcoin::hashes::Hash;
use bitcoin::hashes::sha256;
use floresta_chain::ChainBackend;
use floresta_chain::LeafData;
use floresta_chain::UtxoData;
use floresta_chain::proof_util::get_block_adds;
use floresta_chain::pruned_utreexo::consensus::Consensus;
use rustreexo::node_hash::BitcoinNodeHash;
use rustreexo::proof::Proof;
use rustreexo::stump::Stump;

mod coverage;
mod journal;
pub(super) mod selection;
#[cfg(test)]
mod tests;
use journal::Journal;

use crate::p2p_wire::node_handle::ProofStatus;

/// Hard ceiling, also enforced when reading a checkpoint.
const MAX_COINS: usize = 16_384;

/// Public networks only start tracking this close to the best header.
const PUBLIC_WINDOW: u32 = 288;

/// Which coins survive once the quota is reached.
#[derive(Clone, Default)]
pub(super) struct Retention {
    pub limit: usize,
    /// Evict the oldest coins instead of refusing the new ones.
    pub rolling: bool,
    /// Scripts evicted last. Only used by the rolling policy.
    pub watch: HashSet<ScriptBuf>,
}

#[derive(Default)]
pub(super) struct Spend {
    pub inputs: HashMap<OutPoint, UtxoData>,
    pub hashes: Vec<sha256::Hash>,
    pub proof: Proof,
}

#[derive(Clone)]
pub(super) struct Snapshot {
    pub height: u32,
    pub tip: BlockHash,
    pub stump: Stump,
    // Same order as proof.targets. Recompute the leaf commitments on load.
    coins: Vec<Arc<LeafData>>,
    proof: Proof,
}

pub(super) struct ProofManager {
    journal: Option<Journal>,
    pub current: Snapshot,
    pub fork: Vec<Arc<Block>>,
    pub disconnected: Vec<Transaction>,
    pub recent: std::collections::VecDeque<Arc<Block>>,
    pub keep: Retention,
    stats: ProofStatus,
    /// Run observed transactions through the mining selection.
    shadow: bool,
}

/// Comma separated hex scriptPubKeys, typically the payout scripts of the pool.
fn watched_scripts() -> HashSet<ScriptBuf> {
    std::env::var("FLORESTA_PROOF_SCRIPTS")
        .unwrap_or_default()
        .split(',')
        .filter(|hex| !hex.trim().is_empty())
        .filter_map(|hex| match ScriptBuf::from_hex(hex.trim()) {
            Ok(script) => Some(script),
            Err(e) => {
                tracing::warn!("Ignoring invalid script in FLORESTA_PROOF_SCRIPTS: {e}");
                None
            }
        })
        .collect()
}

fn node_hash(hash: &sha256::Hash) -> BitcoinNodeHash {
    BitcoinNodeHash::Some(hash.to_byte_array())
}

impl Snapshot {
    fn hashes(&self) -> Vec<BitcoinNodeHash> {
        self.coins
            .iter()
            .map(|leaf| node_hash(&leaf._get_leaf_hashes()))
            .collect()
    }

    fn valid(&self) -> bool {
        self.coins.len() == self.proof.targets.len()
            && self
                .stump
                .verify(&self.proof, &self.hashes())
                .unwrap_or(false)
    }

    pub fn matches(&self, chain: &impl ChainBackend) -> bool {
        chain.get_validation_index().ok() == Some(self.height)
            && chain.get_block_hash(self.height).ok() == Some(self.tip)
            && self.stump == chain.acc()
    }

    fn inputs(
        &self,
        chain: &impl ChainBackend,
        branch: &[(u32, BlockHash, u32)],
    ) -> Option<HashMap<OutPoint, UtxoData>> {
        self.coins
            .iter()
            .map(|leaf| {
                let creation_height = leaf.header_code >> 1;
                let (hash, creation_time) = match branch.iter().find(|row| row.0 == creation_height)
                {
                    Some(&(_, hash, mtp)) => (hash, mtp),
                    None => (
                        chain.get_block_hash(creation_height).ok()?,
                        chain
                            .get_mtp_by_height(creation_height.checked_sub(1)?)
                            .ok()?,
                    ),
                };
                if hash != leaf.block_hash {
                    return None;
                }
                Some((
                    leaf.prevout,
                    UtxoData {
                        txout: leaf.utxo.clone(),
                        is_coinbase: leaf.header_code & 1 != 0,
                        creation_height,
                        creation_time,
                    },
                ))
            })
            .collect()
    }

    pub fn spend(
        &self,
        chain: &impl ChainBackend,
        txs: &[Transaction],
        branch: &[(u32, BlockHash, u32)],
    ) -> Option<Spend> {
        if txs.is_empty() {
            return Some(Spend::default());
        }
        if !self.valid() {
            return None;
        }
        let mut available = self.inputs(chain, branch)?;
        let positions: HashMap<_, _> = self
            .coins
            .iter()
            .enumerate()
            .map(|(i, l)| (l.prevout, i))
            .collect();
        let mut spend = Spend::default();
        let mut targets = Vec::new();
        let mut seen = HashSet::new();
        let mut created = HashSet::new();
        for tx in txs {
            for input in &tx.input {
                let p = input.previous_output;
                if !seen.insert(p) {
                    return None;
                }
                if !created.contains(&p.txid) {
                    let i = *positions.get(&p)?;
                    targets.push(self.proof.targets[i]);
                    spend.hashes.push(self.coins[i]._get_leaf_hashes());
                    spend.inputs.insert(p, available.remove(&p)?);
                }
            }
            created.insert(tx.compute_txid());
        }
        let hashes: Vec<_> = spend.hashes.iter().map(node_hash).collect();
        spend.proof = self
            .proof
            .get_proof_subset(&self.hashes(), &targets, self.stump.leaves)
            .ok()?;
        self.stump
            .verify(&spend.proof, &hashes)
            .ok()?
            .then_some(spend)
    }

    pub fn advance(
        &self,
        block: &Block,
        proof: &Proof,
        hashes: &[sha256::Hash],
        keep: &Retention,
    ) -> Option<Self> {
        if block.header.prev_blockhash != self.tip || !self.valid() {
            return None;
        }
        let height = self.height.checked_add(1)?;
        let tip = block.block_hash();
        let adds = get_block_adds(block, height, tip);
        let dels: Vec<_> = hashes.iter().map(node_hash).collect();
        if !self.stump.verify(proof, &dels).ok()? {
            return None;
        }
        let stump =
            Consensus::update_acc(&self.stump, block, height, proof.clone(), hashes.to_vec())
                .ok()?;
        let update = self.stump.get_update_data(&adds, &dels, proof).ok()?;
        let spent: HashSet<_> = block
            .txdata
            .iter()
            .skip(1)
            .flat_map(|tx| tx.input.iter().map(|i| i.previous_output))
            .collect();
        let mut coins: HashMap<_, _> = self
            .coins
            .iter()
            .filter(|l| !spent.contains(&l.prevout))
            .map(|l| (node_hash(&l._get_leaf_hashes()), l.clone()))
            .collect();
        let mut fresh = Vec::new();
        let mut index = 0;
        for tx in &block.txdata {
            let id = tx.compute_txid();
            // Reserve half the slots for ordinary spends and their descendants.
            let cap = match (keep.rolling, tx.is_coinbase()) {
                (true, _) => usize::MAX,
                (false, true) => keep.limit / 2,
                (false, false) => keep.limit,
            };
            for (vout, output) in tx.output.iter().enumerate() {
                let prevout = OutPoint::new(id, vout as u32);
                if spent.contains(&prevout) || Consensus::is_unspendable(&output.script_pubkey) {
                    continue;
                }
                if coins.len() + fresh.len() < cap && output.script_pubkey.len() <= 256 {
                    let leaf = LeafData {
                        block_hash: tip,
                        prevout,
                        header_code: height.checked_mul(2)? + u32::from(tx.is_coinbase()),
                        utxo: output.clone(),
                    };
                    fresh.push((index, *adds.get(index)?, Arc::new(leaf)));
                }
                index += 1;
            }
        }
        let mut proof_base = self.proof.clone();
        let mut hash_base = self.hashes();
        if coins.len() + fresh.len() > keep.limit {
            let survivors = keep.survivors(&coins, &fresh);
            coins.retain(|key, _| survivors.contains(key));
            fresh.retain(|(_, key, _)| survivors.contains(key));
            // Coins spent by this block stay until the update removes them.
            let (targets, hashes): (Vec<_>, Vec<_>) = self
                .proof
                .targets
                .iter()
                .zip(&self.coins)
                .zip(&hash_base)
                .filter(|((_, leaf), key)| {
                    coins.contains_key(*key) || spent.contains(&leaf.prevout)
                })
                .map(|((target, _), key)| (*target, *key))
                .unzip();
            proof_base = proof_base
                .get_proof_subset(&hash_base, &targets, self.stump.leaves)
                .ok()?;
            hash_base = hashes;
        }
        let mut remember = Vec::with_capacity(fresh.len());
        for (index, key, leaf) in fresh {
            if node_hash(&leaf._get_leaf_hashes()) != key {
                return None;
            }
            remember.push(index as u64);
            coins.insert(key, leaf);
        }
        let (proof, ordered) = proof_base
            .update(hash_base, &adds, &proof.targets, remember, update)
            .ok()?;
        let coins = ordered
            .iter()
            .map(|key| coins.remove(key))
            .collect::<Option<Vec<_>>>()?;
        let next = Self {
            height,
            tip,
            stump,
            coins,
            proof,
        };
        next.valid().then_some(next)
    }
}

impl Retention {
    /// Watched scripts first, then the newest coins.
    fn survivors(
        &self,
        coins: &HashMap<BitcoinNodeHash, Arc<LeafData>>,
        fresh: &[(usize, BitcoinNodeHash, Arc<LeafData>)],
    ) -> HashSet<BitcoinNodeHash> {
        let mut ranked: Vec<_> = coins
            .iter()
            .chain(fresh.iter().map(|(_, key, leaf)| (key, leaf)))
            .map(|(key, leaf)| {
                let watched = self.watch.contains(&leaf.utxo.script_pubkey);
                (watched, leaf.header_code >> 1, *key)
            })
            .collect();
        ranked.sort_unstable_by(|a, b| b.cmp(a));
        ranked.truncate(self.limit);
        ranked.into_iter().map(|(_, _, key)| key).collect()
    }
}

impl ProofManager {
    pub fn open(path: &Path, chain: &impl ChainBackend) -> Self {
        let network = chain.get_params().network;
        // Mainnet stays out until this has been qualified on public test networks.
        let rolling = matches!(network, Network::Signet | Network::Testnet4);
        let journal = (rolling || network == Network::Regtest).then(|| Journal::new(path));
        let keep = Retention {
            limit: match (&journal, rolling) {
                (None, _) => 0,
                (_, true) => journal::setting("FLORESTA_PROOF_COINS", 2048, MAX_COINS),
                (_, false) => journal::setting("FLORESTA_PROOF_COINS", 128, 2048),
            },
            rolling,
            watch: watched_scripts(),
        };
        let height = chain.get_validation_index().unwrap_or_default();
        let tip = chain
            .get_block_hash(height)
            .unwrap_or_else(|_| BlockHash::all_zeros());
        let current = Snapshot {
            height,
            tip,
            stump: chain.acc(),
            coins: vec![],
            proof: Proof::default(),
        };
        let mut manager = Self {
            journal,
            current,
            fork: vec![],
            disconnected: vec![],
            recent: Default::default(),
            keep,
            stats: ProofStatus::default(),
            shadow: std::env::var("FLORESTA_PROOF_SHADOW").is_ok_and(|v| v == "1"),
        };
        manager.restore(chain);
        manager
    }

    pub fn restore(&mut self, chain: &impl ChainBackend) {
        let Some(j) = &self.journal else { return };
        let Ok(height) = chain.get_validation_index() else {
            return;
        };
        if let Some((snapshot, block)) = j.recover(height, chain) {
            self.current = snapshot;
            self.remember(block);
        } else if height > 0 {
            tracing::warn!(
                height,
                "No authenticated proof checkpoint, tracking restarts without older coins"
            );
            self.forget(chain);
        }
    }

    /// Go back to the checkpoint of the validated tip if a reorg moved it.
    pub fn realign(&mut self, chain: &impl ChainBackend) {
        if self.tracks(chain) && !self.current.matches(chain) {
            self.restore(chain);
        }
    }

    /// Drop every coin and restart from the accumulator of the validated chain.
    pub fn forget(&mut self, chain: &impl ChainBackend) {
        let Ok(height) = chain.get_validation_index() else {
            return;
        };
        if let Ok(tip) = chain.get_block_hash(height) {
            self.current = Snapshot {
                height,
                tip,
                stump: chain.acc(),
                coins: vec![],
                proof: Proof::default(),
            };
        }
    }

    /// Whether the block after our validated tip should update the tracked coins.
    pub fn tracks(&self, chain: &impl ChainBackend) -> bool {
        if self.journal.is_none() {
            return false;
        }
        let (Ok(height), Ok((best, _))) = (chain.get_validation_index(), chain.get_best_block())
        else {
            return false;
        };
        !self.keep.rolling || best.saturating_sub(height) <= PUBLIC_WINDOW
    }

    /// Prove every input of `block` from tracked coins, without any Utreexo peer.
    pub fn local_spend(&self, chain: &impl ChainBackend, block: &Block) -> Option<Spend> {
        if self.journal.is_none()
            || block.header.prev_blockhash != self.current.tip
            || !self.current.matches(chain)
        {
            return None;
        }
        self.current.spend(chain, block.txdata.get(1..)?, &[])
    }

    /// Whether syncing may go on without Utreexo peers for as long as proofs are local.
    pub fn autonomous(&self, chain: &impl ChainBackend) -> bool {
        self.journal.is_some() && self.current.matches(chain)
    }

    pub fn remember(&mut self, block: Arc<Block>) {
        // Only regtest announces and serves blocks from this cache.
        if self.keep.rolling {
            return;
        }
        if self
            .recent
            .back()
            .is_some_and(|b| b.block_hash() != block.header.prev_blockhash)
        {
            self.recent.clear();
        }
        self.recent.push_back(block);
        while self.recent.len() > 16
            || self.recent.iter().map(|b| b.total_size()).sum::<usize>() > 8_000_000
        {
            self.recent.pop_front();
        }
    }

    pub fn depth(&self) -> u32 {
        self.journal.as_ref().map_or(0, |j| j.depth)
    }
    pub fn load(&self, height: u32) -> Option<(Snapshot, Arc<Block>)> {
        self.journal.as_ref()?.load(height)
    }
    pub fn stage(&self, next: &Snapshot, block: &Block) -> Result<(), &'static str> {
        self.journal
            .as_ref()
            .ok_or("proof-tracking-disabled")?
            .stage(next, block)
            .map_err(|e| {
                tracing::error!("Proof journal: {e}");
                "proof-journal-write"
            })
    }
    pub fn commit(
        &mut self,
        next: Snapshot,
        block: Arc<Block>,
        chain: &impl ChainBackend,
    ) -> Result<(), &'static str> {
        if !next.matches(chain) || !next.valid() {
            return Err("proof-state-mismatch");
        }
        self.current = next;
        self.remember(block);
        self.journal
            .as_ref()
            .ok_or("proof-tracking-disabled")?
            .commit(self.current.height)
            .map_err(|_| "proof-journal-commit")
    }
}
