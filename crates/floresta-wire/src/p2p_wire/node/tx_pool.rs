// SPDX-License-Identifier: MIT OR Apache-2.0

//! Transactions from the network that are ready to be mined.
//!
//! Every transaction is fully verified once, when it arrives, against [`RecentCoins`] and the
//! transactions already here. Building a template then only has to pick the best ones.
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::time::Duration;
use std::time::Instant;

use bitcoin::Block;
use bitcoin::BlockHash;
use bitcoin::OutPoint;
use bitcoin::Transaction;
use bitcoin::Txid;
use bitcoin::hashes::Hash;
use floresta_chain::ChainBackend;
use floresta_chain::UtxoData;
use floresta_chain::pruned_utreexo::consensus::Consensus;
use floresta_chain::pruned_utreexo::consensus::LockTimeCutoff;

use super::local_proofs::selection::Entry;
use super::local_proofs::selection::fill_block;
use super::recent_coins::RecentCoins;

/// Serialized size of the transactions we keep. The memory used is about twice as much.
const MAX_BYTES: usize = 64_000_000;

/// The standard limits on a transaction and on its unconfirmed ancestors.
const MAX_TX_WEIGHT: u64 = 400_000;
const MAX_ANCESTORS: usize = 25;

/// How many refused transactions we remember, to not download them from every peer.
const MAX_REFUSED: usize = 100_000;

/// How long to wait for a transaction before asking another peer, and how many we wait for.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REQUESTED: usize = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
    /// We already have it, or refused it before.
    Known,
    /// It needs a coin older than the window, or one that doesn't exist.
    UnknownCoin,
    /// It breaks a consensus rule or a limit of ours.
    Invalid,
    /// It spends a coin already spent here, without paying enough to replace that transaction.
    Conflict,
    /// The pool is full, or not ready yet.
    Unavailable,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Counters {
    pub accepted: u64,
    pub replaced: u64,
    pub unknown_coin: u64,
    pub invalid: u64,
    pub conflict: u64,
}

struct Pooled {
    tx: Transaction,
    /// The coins it spends, in input order.
    spent: Vec<UtxoData>,
}

#[derive(Default)]
pub(crate) struct TxPool {
    txs: HashMap<Txid, Pooled>,
    entries: HashMap<Txid, Entry>,
    spenders: HashMap<OutPoint, Txid>,
    refused: HashSet<Txid>,
    refused_order: VecDeque<Txid>,
    requested: HashMap<Txid, Instant>,
    bytes: usize,
    pub counters: Counters,
}

/// The height and median time that the next block will be checked against.
fn next_block(chain: &impl ChainBackend, coins: &RecentCoins) -> Option<(u32, u32, u32)> {
    if !coins.matches(chain) {
        return None;
    }
    let (tip, _) = coins.tip()?;
    let mtp = chain.get_mtp_by_height(tip).ok()?;
    let flags = chain
        .get_chain_params()
        .mining_script_flags(tip + 1, BlockHash::all_zeros())?;
    Some((tip + 1, mtp, flags))
}

impl TxPool {
    /// Whether it is worth downloading this transaction.
    pub fn wants(&self, txid: &Txid) -> bool {
        !self.txs.contains_key(txid) && !self.refused.contains(txid)
    }

    /// Picks what to download among the transactions announced by a peer.
    pub fn request(&mut self, mut announced: Vec<Txid>) -> Vec<Txid> {
        announced.retain(|txid| self.wants(txid));
        if self.requested.len() + announced.len() > MAX_REQUESTED {
            (self.requested).retain(|_, when| when.elapsed() < REQUEST_TIMEOUT);
        }
        let now = Instant::now();
        announced.retain(|txid| {
            let pending = (self.requested.get(txid)).is_some_and(|t| t.elapsed() < REQUEST_TIMEOUT);
            if pending || self.requested.len() >= MAX_REQUESTED {
                return false;
            }
            self.requested.insert(*txid, now);
            true
        });
        announced
    }

    /// Whether we asked for this transaction. The others aren't worth verifying.
    pub fn received(&mut self, txid: &Txid) -> bool {
        self.requested.remove(txid).is_some()
    }

    pub fn len(&self) -> usize {
        self.txs.len()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn accept(
        &mut self,
        chain: &impl ChainBackend,
        coins: &RecentCoins,
        tx: Transaction,
    ) -> Result<(), Refused> {
        let txid = tx.compute_txid();
        if !self.wants(&txid) {
            return Err(Refused::Known);
        }
        let segwit = tx.input.iter().any(|input| !input.witness.is_empty());
        let result = self.verify_and_insert(chain, coins, txid, tx);
        match result {
            Ok(()) => self.counters.accepted += 1,
            Err(Refused::UnknownCoin) => self.counters.unknown_coin += 1,
            Err(Refused::Invalid) => self.counters.invalid += 1,
            Err(Refused::Conflict) => self.counters.conflict += 1,
            Err(Refused::Known | Refused::Unavailable) => return result,
        }
        // The txid doesn't commit to the signatures: a peer could send a wrong copy to make us
        // refuse the right one
        let certain = match result {
            Ok(()) => false,
            Err(Refused::Invalid) => !segwit,
            Err(_) => true,
        };
        if certain && self.refused.insert(txid) {
            self.refused_order.push_back(txid);
            if self.refused_order.len() > MAX_REFUSED {
                if let Some(old) = self.refused_order.pop_front() {
                    self.refused.remove(&old);
                }
            }
        }
        result
    }

    fn verify_and_insert(
        &mut self,
        chain: &impl ChainBackend,
        coins: &RecentCoins,
        txid: Txid,
        tx: Transaction,
    ) -> Result<(), Refused> {
        let (height, mtp, flags) = next_block(chain, coins).ok_or(Refused::Unavailable)?;
        let weight = tx.weight().to_wu();
        let cutoff = LockTimeCutoff::Mtp(mtp);
        if tx.is_coinbase()
            || weight > MAX_TX_WEIGHT
            || !Consensus::is_final_transaction(&tx, height, cutoff)
        {
            return Err(Refused::Invalid);
        }

        let mut parents = Vec::new();
        let mut spent = Vec::with_capacity(tx.input.len());
        for input in &tx.input {
            let p = input.previous_output;
            let coin = if let Some(parent) = self.txs.get(&p.txid) {
                let output = parent.tx.output.get(p.vout as usize);
                parents.push(p.txid);
                UtxoData {
                    txout: output.ok_or(Refused::Invalid)?.clone(),
                    is_coinbase: false,
                    creation_height: height,
                    creation_time: mtp,
                }
            } else {
                coins.get(chain, &p).ok_or(Refused::UnknownCoin)?
            };
            spent.push(coin);
        }
        parents.sort_unstable();
        parents.dedup();
        let ancestors = self.ancestors(&parents);
        if ancestors.len() >= MAX_ANCESTORS {
            return Err(Refused::Invalid);
        }

        let inputs = tx.input.iter().map(|input| input.previous_output);
        let mut utxos: HashMap<_, _> = inputs.clone().zip(spent.iter().cloned()).collect();
        let sigops = tx.total_sigop_cost(|p| utxos.get(p).map(|coin| coin.txout.clone()));
        let (value, out) =
            Consensus::verify_transaction(&tx, &mut utxos, height, cutoff, true, flags)
                .map_err(|_| Refused::Invalid)?;
        let fee = (value - out).to_sat();

        let rivals: HashSet<Txid> = inputs
            .clone()
            .filter_map(|p| self.spenders.get(&p).copied())
            .collect();
        let evicted = self.descendants(rivals);
        if !evicted.is_empty() {
            // Replace only if it pays more in total, and more per byte than anything it evicts
            let paid = evicted.iter().map(|id| self.entries[id].fee).sum::<u64>();
            let better = evicted.iter().all(|id| {
                let old = &self.entries[id];
                u128::from(fee) * u128::from(old.weight) > u128::from(old.fee) * u128::from(weight)
            });
            if fee <= paid || !better || ancestors.iter().any(|id| evicted.contains(id)) {
                return Err(Refused::Conflict);
            }
        }
        let size = tx.total_size();
        if self.bytes + size > MAX_BYTES && evicted.is_empty() {
            self.make_room(fee, weight, &ancestors)?;
        }
        self.counters.replaced += evicted.len() as u64;
        for id in evicted {
            self.remove(&id);
        }

        self.spenders.extend(inputs.map(|p| (p, txid)));
        self.bytes += size;
        let entry = Entry {
            fee,
            weight,
            sigops,
            parents,
        };
        self.entries.insert(txid, entry);
        self.txs.insert(txid, Pooled { tx, spent });
        Ok(())
    }

    fn ancestors(&self, parents: &[Txid]) -> HashSet<Txid> {
        let mut found = HashSet::new();
        let mut stack = parents.to_vec();
        while let Some(id) = stack.pop() {
            if found.insert(id) {
                stack.extend(&self.entries[&id].parents);
            }
        }
        found
    }

    /// These transactions and everything that spends them.
    fn descendants(&self, roots: HashSet<Txid>) -> HashSet<Txid> {
        let mut found = HashSet::new();
        let mut stack: Vec<_> = roots.into_iter().collect();
        while let Some(id) = stack.pop() {
            if found.insert(id) {
                let outputs = 0..self.txs[&id].tx.output.len() as u32;
                stack.extend(outputs.filter_map(|v| self.spenders.get(&OutPoint::new(id, v))));
            }
        }
        found
    }

    fn remove(&mut self, id: &Txid) {
        self.entries.remove(id);
        if let Some(old) = self.txs.remove(id) {
            self.bytes -= old.tx.total_size();
            for input in &old.tx.input {
                if self.spenders.get(&input.previous_output) == Some(id) {
                    self.spenders.remove(&input.previous_output);
                }
            }
        }
    }

    /// Drops the transactions that pay the least per byte, down to 90 % of the limit.
    fn make_room(&mut self, fee: u64, weight: u64, keep: &HashSet<Txid>) -> Result<(), Refused> {
        let rate = |fee: u64, weight: u64| u128::from(fee) * 1_000_000 / u128::from(weight);
        let mut ranked: Vec<_> = (self.entries.iter())
            .map(|(id, entry)| (rate(entry.fee, entry.weight), *id))
            .collect();
        ranked.sort_unstable();
        if ranked.first().is_none_or(|low| low.0 >= rate(fee, weight)) {
            return Err(Refused::Unavailable);
        }
        for (_, id) in ranked {
            if self.bytes <= MAX_BYTES / 10 * 9 {
                break;
            }
            if !self.txs.contains_key(&id) {
                continue;
            }
            let family = self.descendants(HashSet::from([id]));
            if family.is_disjoint(keep) {
                for id in family {
                    self.remove(&id);
                }
            }
        }
        Ok(())
    }

    /// Follows a validated block that extends the tip.
    pub fn connect(&mut self, block: &Block) {
        let mut confirmed = HashSet::new();
        for tx in &block.txdata {
            let id = tx.compute_txid();
            // Its children stay, they now spend a confirmed coin
            self.remove(&id);
            confirmed.insert(id);
        }
        let rivals: HashSet<Txid> = (block.txdata.iter())
            .flat_map(|tx| &tx.input)
            .filter_map(|input| self.spenders.get(&input.previous_output).copied())
            .collect();
        for id in self.descendants(rivals) {
            self.remove(&id);
        }
        for entry in self.entries.values_mut() {
            entry.parents.retain(|parent| !confirmed.contains(parent));
        }
        // Coins that were missing may exist now, and a coinbase may have matured
        self.refused.clear();
        self.refused_order.clear();
    }

    /// Verifies everything again after a reorg, along with the transactions it disconnected.
    pub fn replay(
        &mut self,
        chain: &impl ChainBackend,
        coins: &RecentCoins,
        disconnected: Vec<Transaction>,
    ) {
        let old = std::mem::take(self);
        self.counters = old.counters.clone();
        let pooled = old.txs.into_values().map(|pooled| pooled.tx);
        let mut waiting: Vec<_> = disconnected.into_iter().chain(pooled).collect();
        loop {
            let before = waiting.len();
            waiting.retain(|tx| {
                let id = tx.compute_txid();
                self.verify_and_insert(chain, coins, id, tx.clone())
                    .is_err()
            });
            if waiting.is_empty() || waiting.len() == before {
                break;
            }
        }
    }

    /// The best transactions for a block on top of `parent`, parents first, with their fees.
    pub fn select(
        &self,
        chain: &impl ChainBackend,
        coins: &RecentCoins,
        parent: BlockHash,
    ) -> Option<Vec<(Transaction, u64)>> {
        if !coins.matches(chain) || coins.tip()?.1 != parent {
            return None;
        }
        let picked = fill_block(&self.entries, true, |_| true);
        Some(
            (picked.into_iter())
                .map(|id| (self.txs[&id].tx.clone(), self.entries[&id].fee))
                .collect(),
        )
    }

    /// The coins spent by a transaction that we have verified, witness included.
    pub fn verified(&self, tx: &Transaction) -> Option<&[UtxoData]> {
        let known = self.txs.get(&tx.compute_txid())?;
        (known.tx == *tx).then_some(&known.spent[..])
    }
}

#[cfg(test)]
mod tests;
