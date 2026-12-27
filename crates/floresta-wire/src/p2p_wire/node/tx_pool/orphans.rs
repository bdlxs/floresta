// SPDX-License-Identifier: MIT OR Apache-2.0

//! Transactions that wait for the ones they spend.
//!
//! Peers often send a child before its parent. Nothing here has been verified, so the space is
//! small, and each peer only has a part of it.
use std::collections::HashMap;
use std::collections::HashSet;
use std::time::Duration;
use std::time::Instant;

use bitcoin::Transaction;
use bitcoin::Txid;

use crate::node_context::PeerId;

const MAX_PER_PEER: usize = 100;
const MAX_BYTES_PER_PEER: usize = 1_000_000;

/// Beyond this, it would have too many ancestors to be accepted.
const MAX_PARENTS: usize = 24;

const EXPIRY: Duration = Duration::from_secs(600);

struct Orphan {
    tx: Transaction,
    peer: PeerId,
    since: Instant,
    parents: Vec<Txid>,
}

#[derive(Default)]
pub(super) struct Orphans {
    txs: HashMap<Txid, Orphan>,
    children: HashMap<Txid, HashSet<Txid>>,
}

impl Orphans {
    pub fn contains(&self, txid: &Txid) -> bool {
        self.txs.contains_key(txid)
    }

    /// Keeps a transaction until one of its missing `parents` arrives, if its peer has room.
    pub fn insert(&mut self, tx: Transaction, peer: PeerId, parents: Vec<Txid>) -> bool {
        let mine = || self.txs.values().filter(|orphan| orphan.peer == peer);
        let bytes = mine().map(|orphan| orphan.tx.total_size()).sum::<usize>();
        if parents.is_empty()
            || parents.len() > MAX_PARENTS
            || mine().count() >= MAX_PER_PEER
            || bytes + tx.total_size() > MAX_BYTES_PER_PEER
        {
            return false;
        }
        let txid = tx.compute_txid();
        for parent in &parents {
            self.children.entry(*parent).or_default().insert(txid);
        }
        let since = Instant::now();
        let orphan = Orphan {
            tx,
            peer,
            since,
            parents,
        };
        self.txs.insert(txid, orphan);
        true
    }

    pub fn remove(&mut self, txid: &Txid) -> Option<(Transaction, PeerId)> {
        let orphan = self.txs.remove(txid)?;
        for parent in &orphan.parents {
            if let Some(children) = self.children.get_mut(parent) {
                children.remove(txid);
                if children.is_empty() {
                    self.children.remove(parent);
                }
            }
        }
        Some((orphan.tx, orphan.peer))
    }

    /// Takes out everything that was waiting for this transaction.
    pub fn take_children(&mut self, parent: &Txid) -> Vec<(Transaction, PeerId)> {
        let children = self.children.get(parent).cloned().unwrap_or_default();
        (children.iter()).filter_map(|id| self.remove(id)).collect()
    }

    /// Forgets what a peer sent, or what has been waiting for too long.
    pub fn forget(&mut self, gone: Option<PeerId>, now: Instant) {
        let old = |orphan: &Orphan| match gone {
            Some(peer) => orphan.peer == peer,
            None => now.saturating_duration_since(orphan.since) >= EXPIRY,
        };
        let old: Vec<_> = (self.txs.iter())
            .filter(|(_, orphan)| old(orphan))
            .map(|(txid, _)| *txid)
            .collect();
        for txid in old {
            self.remove(&txid);
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.txs.is_empty() && self.children.is_empty()
    }
}
