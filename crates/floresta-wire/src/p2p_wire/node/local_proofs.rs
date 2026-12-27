// SPDX-License-Identifier: MIT OR Apache-2.0

//! A rolling, authenticated subset of the regtest accumulator. No full forest.
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use bitcoin::Block;
use bitcoin::BlockHash;
use bitcoin::Network;
use bitcoin::OutPoint;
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

mod journal;
mod selection;
use journal::Journal;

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
        limit: usize,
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
        let mut remember = vec![];
        let mut index = 0;
        for tx in &block.txdata {
            let id = tx.compute_txid();
            // Reserve half the slots for ordinary spends and their descendants.
            let cap = if tx.is_coinbase() { limit / 2 } else { limit };
            for (vout, output) in tx.output.iter().enumerate() {
                let prevout = OutPoint::new(id, vout as u32);
                if spent.contains(&prevout) || Consensus::is_unspendable(&output.script_pubkey) {
                    continue;
                }
                if coins.len() < cap && output.script_pubkey.len() <= 256 {
                    let leaf = Arc::new(LeafData {
                        block_hash: tip,
                        prevout,
                        header_code: height.checked_mul(2)? + u32::from(tx.is_coinbase()),
                        utxo: output.clone(),
                    });
                    let key = node_hash(&leaf._get_leaf_hashes());
                    if adds.get(index) != Some(&key) {
                        return None;
                    }
                    coins.insert(key, leaf);
                    remember.push(index as u64);
                }
                index += 1;
            }
        }
        let (proof, ordered) = self
            .proof
            .clone()
            .update(self.hashes(), &adds, &proof.targets, remember, update)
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

impl ProofManager {
    pub fn open(path: &Path, chain: &impl ChainBackend) -> Self {
        let journal = (chain.get_params().network == Network::Regtest).then(|| Journal::new(path));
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
                "No authenticated regtest checkpoint, proofs must be reacquired"
            );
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
    }

    pub fn remember(&mut self, block: Arc<Block>) {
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

    pub fn limit(&self) -> usize {
        self.journal.as_ref().map_or(0, |j| j.limit)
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
            .ok_or("regtest-only")?
            .stage(next, block)
            .map_err(|e| {
                tracing::error!("Regtest proof journal: {e}");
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
            .ok_or("regtest-only")?
            .commit(self.current.height)
            .map_err(|_| "proof-journal-commit")
    }
}
