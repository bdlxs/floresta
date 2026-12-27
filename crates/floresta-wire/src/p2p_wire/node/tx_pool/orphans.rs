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
pub(super) const MAX_PARENTS: usize = 24;

/// How many other peers we remember for each transaction.
const MAX_OTHERS: usize = 4;

const EXPIRY: Duration = Duration::from_secs(600);

pub(super) struct Orphan {
    pub tx: Transaction,
    pub peer: PeerId,
    /// Peers that announced it too. The witness of this copy may be wrong, or its peer may leave.
    pub others: Vec<PeerId>,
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
            others: vec![],
            since,
            parents,
        };
        self.txs.insert(txid, orphan);
        true
    }

    /// Remembers that a peer has this transaction. Returns whether it is waiting here.
    pub fn announced(&mut self, txid: &Txid, peer: PeerId) -> bool {
        let Some(orphan) = self.txs.get_mut(txid) else {
            return false;
        };
        let known = orphan.peer == peer || orphan.others.contains(&peer);
        if !known && orphan.others.len() < MAX_OTHERS {
            orphan.others.push(peer);
        }
        true
    }

    pub fn remove(&mut self, txid: &Txid) -> Option<Orphan> {
        let orphan = self.txs.remove(txid)?;
        for parent in &orphan.parents {
            if let Some(children) = self.children.get_mut(parent) {
                children.remove(txid);
                if children.is_empty() {
                    self.children.remove(parent);
                }
            }
        }
        Some(orphan)
    }

    /// Takes out everything that was waiting for this transaction.
    pub fn take_children(&mut self, parent: &Txid) -> Vec<Orphan> {
        let children = self.children.get(parent).cloned().unwrap_or_default();
        (children.iter()).filter_map(|id| self.remove(id)).collect()
    }

    /// Takes out what a peer sent when it leaves, or what has been waiting for too long.
    pub fn forget(&mut self, gone: Option<PeerId>, now: Instant) -> Vec<Orphan> {
        if let Some(peer) = gone {
            for orphan in self.txs.values_mut() {
                orphan.others.retain(|other| *other != peer);
            }
        }
        let old = |orphan: &Orphan| match gone {
            Some(peer) => orphan.peer == peer,
            None => now.saturating_duration_since(orphan.since) >= EXPIRY,
        };
        let old: Vec<_> = (self.txs.iter())
            .filter(|(_, orphan)| old(orphan))
            .map(|(txid, _)| *txid)
            .collect();
        old.iter().filter_map(|txid| self.remove(txid)).collect()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.txs.is_empty() && self.children.is_empty()
    }
}
