// SPDX-License-Identifier: MIT OR Apache-2.0

//! Transactions from the network that are ready to be mined.
//!
//! Every transaction is fully verified once, when it arrives, against [`RecentCoins`] and the
//! transactions already here. Building a template then only has to pick the best ones.
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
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
use crate::node_context::PeerId;

mod orphans;
mod requests;

use self::orphans::MAX_PARENTS;
use self::orphans::Orphans;
use self::requests::Requests;

/// Serialized size of the transactions we keep. The memory used is about twice as much.
const MAX_BYTES: usize = 64_000_000;

/// The standard limits on a transaction and on its unconfirmed ancestors.
const MAX_TX_WEIGHT: u64 = 400_000;
const MAX_ANCESTORS: usize = 25;

/// How many refused transactions we remember, to not download them from every peer.
const MAX_REFUSED: usize = 100_000;

/// The lowest fee, in satoshis per 1000 virtual bytes, and the least a replacement adds to it.
/// This is the default of Bitcoin Core.
pub(crate) const MIN_FEE_RATE: u64 = 100;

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
    /// It pays less than [`MIN_FEE_RATE`].
    LowFee,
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
    requests: Requests,
    orphans: Orphans,
    /// Requests to send at the next call to `retries`.
    wanted: Vec<(PeerId, Txid)>,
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
    pub fn request(&mut self, peer: PeerId, mut announced: Vec<Txid>) -> Vec<Txid> {
        announced.retain(|txid| {
            self.wants(txid)
                && !self.orphans.announced(txid, peer)
                && self.requests.ask(peer, *txid)
        });
        announced
    }

    /// Whether we asked this peer for this transaction. The others aren't worth verifying.
    pub fn received(&mut self, peer: PeerId, txid: &Txid) -> bool {
        self.requests.received(peer, txid)
    }

    /// The peer doesn't have this transaction anymore. Returns who to ask instead.
    pub fn not_found(&mut self, peer: PeerId, txid: &Txid) -> Option<PeerId> {
        self.requests.failed(peer, txid)
    }

    /// What to ask to other peers, because the first ones are late or gone.
    pub fn retries(&mut self, gone: Option<PeerId>) -> Vec<(PeerId, Txid)> {
        let mut wanted = match gone {
            Some(peer) => self.requests.disconnected(peer),
            None => self.requests.expire(Instant::now()),
        };
        wanted.append(&mut self.wanted);
        for orphan in self.orphans.forget(gone, Instant::now()) {
            wanted.extend(self.ask_others(orphan.tx.compute_txid(), orphan.others));
        }
        wanted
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
            Err(Refused::LowFee) => {}
            Err(Refused::Known | Refused::Unavailable) => return result,
        }
        // The txid doesn't commit to the witness. A peer could remove it, alter it or pad it to
        // make us refuse the right transaction, so only remember what doesn't depend on it
        let certain = match result {
            Err(Refused::UnknownCoin) => true,
            Err(Refused::Conflict | Refused::LowFee) => !segwit,
            _ => false,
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

    /// Accepts a transaction sent by a peer. If some of its parents are missing, it waits here and
    /// the result says which ones to ask to the same peer.
    pub fn receive(
        &mut self,
        chain: &impl ChainBackend,
        coins: &RecentCoins,
        tx: Transaction,
        peer: PeerId,
    ) -> Vec<(PeerId, Txid)> {
        let txid = tx.compute_txid();
        if self.orphans.contains(&txid) {
            return vec![];
        }
        match self.accept(chain, coins, tx.clone()) {
            Ok(()) => {
                self.retry_children(chain, coins, vec![txid]);
                std::mem::take(&mut self.wanted)
            }
            Err(Refused::UnknownCoin) => {
                let parents = self.wait(chain, coins, tx, peer);
                parents.into_iter().map(|parent| (peer, parent)).collect()
            }
            Err(reason) => {
                // Our limits may differ from the ones of our peers, so never punish them
                tracing::debug!("transaction {txid} can't be mined: {reason:?}");
                vec![]
            }
        }
    }

    fn wait(
        &mut self,
        chain: &impl ChainBackend,
        coins: &RecentCoins,
        tx: Transaction,
        peer: PeerId,
    ) -> Vec<Txid> {
        let mut missing: Vec<_> = (tx.input.iter())
            .map(|input| input.previous_output)
            .filter(|p| !self.txs.contains_key(&p.txid) && coins.get(chain, p).is_none())
            .map(|p| p.txid)
            .collect();
        missing.sort_unstable();
        missing.dedup();
        if missing.iter().any(|parent| self.refused.contains(parent)) {
            return vec![];
        }
        if missing.len() <= MAX_PARENTS {
            // Even if this peer has no room left, another one may send it
            self.refused.remove(&tx.compute_txid());
        }
        if self.orphans.insert(tx, peer, missing.clone()) {
            return self.request(peer, missing);
        }
        vec![]
    }

    /// Tries again the transactions that were waiting for these parents. If the
    /// copy we had was wrong, other peers will be asked.
    pub fn retry_children(
        &mut self,
        chain: &impl ChainBackend,
        coins: &RecentCoins,
        mut parents: Vec<Txid>,
    ) {
        while let Some(parent) = parents.pop() {
            for orphan in self.orphans.take_children(&parent) {
                let txid = orphan.tx.compute_txid();
                match self.accept(chain, coins, orphan.tx.clone()) {
                    Ok(()) => parents.push(txid),
                    Err(Refused::UnknownCoin) => {
                        // Its other parents have been requested already
                        self.wait(chain, coins, orphan.tx, orphan.peer);
                        for other in orphan.others {
                            self.orphans.announced(&txid, other);
                        }
                    }
                    Err(_) => {
                        let asked = self.ask_others(txid, orphan.others);
                        self.wanted.extend(asked);
                    }
                }
            }
        }
    }

    /// Asks the first of these peers, and remembers the others in case it fails.
    fn ask_others(&mut self, txid: Txid, others: Vec<PeerId>) -> Option<(PeerId, Txid)> {
        let mut asked = None;
        for peer in others {
            if !self.request(peer, vec![txid]).is_empty() {
                asked = Some((peer, txid));
            }
        }
        asked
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
        let min_fee = (weight * MIN_FEE_RATE).div_ceil(4_000);
        if fee < min_fee {
            return Err(Refused::LowFee);
        }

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
            if fee < paid + min_fee || !better || ancestors.iter().any(|id| evicted.contains(id)) {
                return Err(Refused::Conflict);
            }
        }
        let size = tx.total_size();
        let freed = evicted.iter().map(|id| self.txs[id].tx.total_size());
        if self.bytes - freed.sum::<usize>() + size > MAX_BYTES {
            self.make_room(fee, weight, size, &ancestors)?;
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
    fn make_room(
        &mut self,
        fee: u64,
        weight: u64,
        size: usize,
        keep: &HashSet<Txid>,
    ) -> Result<(), Refused> {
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
        match self.bytes + size <= MAX_BYTES {
            true => Ok(()),
            false => Err(Refused::Unavailable),
        }
    }

    /// Follows a validated block that extends the tip.
    pub fn connect(&mut self, block: &Block) {
        let mut confirmed = HashSet::new();
        for tx in &block.txdata {
            let id = tx.compute_txid();
            // Its children stay, they now spend a confirmed coin
            self.remove(&id);
            self.orphans.remove(&id);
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
        self.requests = old.requests;
        self.orphans = old.orphans;
        self.wanted = old.wanted;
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
