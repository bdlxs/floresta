// SPDX-License-Identifier: MIT OR Apache-2.0

//! Measures how much real traffic the tracked coins would have proved.
use std::collections::HashSet;

use bitcoin::Block;
use bitcoin::OutPoint;
use bitcoin::Transaction;
use bitcoin::Txid;
use floresta_chain::ChainBackend;

use super::ProofManager;
use crate::p2p_wire::node_handle::ProofStatus;

impl ProofManager {
    /// Counts the block against the coins tracked just before it.
    ///
    /// The provable transactions also get an actual proof, checked against the accumulator. With
    /// `FLORESTA_PROOF_SHADOW=1` they go through the mining selection too, scripts included.
    pub fn observe(&mut self, chain: &impl ChainBackend, block: &Block) {
        if block.header.prev_blockhash != self.current.tip || !self.current.matches(chain) {
            return;
        }
        let stats = &mut self.stats;
        stats.blocks += 1;
        let Some(txs) = block.txdata.get(1..).filter(|txs| !txs.is_empty()) else {
            stats.empty_blocks += 1;
            return;
        };

        let tracked: HashSet<OutPoint> = self.current.coins.iter().map(|c| c.prevout).collect();
        let (provable, inputs, proved) = provable(txs, &tracked);
        stats.txs += txs.len() as u64;
        stats.inputs += inputs;
        stats.provable_inputs += proved;
        stats.provable_txs += provable.len() as u64;
        stats.provable_blocks += u64::from(provable.len() == txs.len());
        tracing::debug!(
            "Local proofs cover {}/{} transactions and {proved}/{inputs} inputs",
            provable.len(),
            txs.len()
        );

        if self.current.spend(chain, &provable, &[]).is_none() {
            tracing::error!("Tracked coins failed to prove {}", block.block_hash());
            self.stats.failures += 1;
            return;
        }
        if self.shadow && !provable.is_empty() {
            let count = provable.len() as u64;
            let selected = self
                .select(chain, self.current.tip, provable, true)
                .map_or(0, |txs| txs.len() as u64);
            self.stats.shadow_txs += count;
            self.stats.shadow_selected += selected;
        }
    }

    pub fn local_block(&mut self) {
        self.stats.local_blocks += 1;
    }

    pub fn local_failure(&mut self) {
        self.stats.failures += 1;
    }

    pub fn status(&self, chain: &impl ChainBackend) -> ProofStatus {
        ProofStatus {
            enabled: self.journal.is_some(),
            synced: self.journal.is_some() && self.current.matches(chain),
            height: self.current.height,
            coins: self.current.coins.len(),
            limit: self.keep.limit,
            watched_scripts: self.keep.watch.len(),
            oldest_coin: self.current.coins.iter().map(|c| c.header_code >> 1).min(),
            ..self.stats.clone()
        }
    }
}

/// Splits out the transactions that only spend tracked coins or each other.
///
/// Also returns how many inputs spend an earlier block, and how many of those are tracked.
fn provable(txs: &[Transaction], tracked: &HashSet<OutPoint>) -> (Vec<Transaction>, u64, u64) {
    let mut seen: HashSet<Txid> = HashSet::new();
    let mut good: HashSet<Txid> = HashSet::new();
    let mut result = Vec::new();
    let (mut inputs, mut proved) = (0, 0);
    for tx in txs {
        let mut complete = true;
        for input in &tx.input {
            let p = input.previous_output;
            if seen.contains(&p.txid) {
                complete &= good.contains(&p.txid);
                continue;
            }
            let hit = tracked.contains(&p);
            inputs += 1;
            proved += u64::from(hit);
            complete &= hit;
        }
        let txid = tx.compute_txid();
        seen.insert(txid);
        if complete {
            good.insert(txid);
            result.push(tx.clone());
        }
    }
    (result, inputs, proved)
}
