// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which peer was asked for which transaction.
//!
//! Every peer has its own budget, so one that announces transactions and never sends them can't
//! keep us from downloading those of the others.
use std::collections::HashMap;
use std::collections::VecDeque;
use std::time::Duration;
use std::time::Instant;

use bitcoin::Txid;

use crate::node_context::PeerId;

/// How long to wait for a transaction before asking another peer.
const TIMEOUT: Duration = Duration::from_secs(30);

/// How many transactions a peer may owe us.
pub(super) const MAX_PER_PEER: usize = 500;

/// How many other peers we remember for each transaction.
const MAX_OTHERS: usize = 4;

struct Request {
    peer: PeerId,
    since: Instant,
    /// Peers that announced it too, to ask if the first one fails.
    others: VecDeque<PeerId>,
}

#[derive(Default)]
pub(super) struct Requests {
    pending: HashMap<Txid, Request>,
    owed: HashMap<PeerId, usize>,
}

impl Requests {
    /// Whether to ask this peer now. Otherwise it is remembered, if someone else was asked.
    pub fn ask(&mut self, peer: PeerId, txid: Txid) -> bool {
        if let Some(request) = self.pending.get_mut(&txid) {
            let known = request.peer == peer || request.others.contains(&peer);
            if !known && request.others.len() < MAX_OTHERS {
                request.others.push_back(peer);
            }
            return false;
        }
        self.assign(txid, peer, VecDeque::new())
    }

    fn assign(&mut self, txid: Txid, peer: PeerId, others: VecDeque<PeerId>) -> bool {
        let owed = self.owed.entry(peer).or_default();
        if *owed >= MAX_PER_PEER {
            return false;
        }
        *owed += 1;
        let since = Instant::now();
        let request = Request {
            peer,
            since,
            others,
        };
        self.pending.insert(txid, request);
        true
    }

    fn remove(&mut self, txid: &Txid) -> Option<Request> {
        let request = self.pending.remove(txid)?;
        if let Some(owed) = self.owed.get_mut(&request.peer) {
            *owed -= 1;
            if *owed == 0 {
                self.owed.remove(&request.peer);
            }
        }
        Some(request)
    }

    /// Whether this peer owed us this transaction, which is now settled.
    pub fn received(&mut self, peer: PeerId, txid: &Txid) -> bool {
        let owed = self.pending.get(txid).is_some_and(|r| r.peer == peer);
        owed && self.remove(txid).is_some()
    }

    /// Gives up on a peer for this transaction, and returns the next one to ask.
    pub fn failed(&mut self, peer: PeerId, txid: &Txid) -> Option<PeerId> {
        if self.pending.get(txid)?.peer != peer {
            return None;
        }
        let mut others = self.remove(txid)?.others;
        while let Some(next) = others.pop_front() {
            if self.assign(*txid, next, others.clone()) {
                return Some(next);
            }
        }
        None
    }

    /// Gives up on late answers, and returns what to ask to other peers.
    pub fn expire(&mut self, now: Instant) -> Vec<(PeerId, Txid)> {
        let late = |r: &Request| now.saturating_duration_since(r.since) >= TIMEOUT;
        self.reassign(late)
    }

    pub fn disconnected(&mut self, peer: PeerId) -> Vec<(PeerId, Txid)> {
        for request in self.pending.values_mut() {
            request.others.retain(|other| *other != peer);
        }
        self.reassign(|request| request.peer == peer)
    }

    fn reassign(&mut self, failed: impl Fn(&Request) -> bool) -> Vec<(PeerId, Txid)> {
        let failed: Vec<_> = (self.pending.iter())
            .filter(|(_, request)| failed(request))
            .map(|(txid, request)| (*txid, request.peer))
            .collect();
        (failed.into_iter())
            .filter_map(|(txid, peer)| Some((self.failed(peer, &txid)?, txid)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::hashes::Hash;

    use super::*;

    fn id(n: u32) -> Txid {
        Txid::hash(&n.to_le_bytes())
    }

    #[test]
    fn a_silent_peer_only_wastes_its_own_budget() {
        let mut requests = Requests::default();
        let asked = (0..5_000).filter(|n| requests.ask(1, id(*n))).count();
        assert_eq!(asked, MAX_PER_PEER);
        assert!(requests.ask(2, id(6_000)));

        // It also announced something that peer 2 has: only one is asked, the other is next
        assert!(!requests.ask(2, id(0)));
        assert!(!requests.received(2, &id(0)), "not asked to this peer");
        let late = Instant::now() + TIMEOUT;
        let mut retried = requests.expire(late);
        retried.sort();
        assert_eq!(retried, [(2, id(0))]);
        assert!(requests.received(2, &id(0)));
        assert!(!requests.received(2, &id(0)));
        assert!(requests.pending.is_empty() && requests.owed.is_empty());
    }

    #[test]
    fn another_peer_replaces_a_failed_one() {
        let mut requests = Requests::default();
        assert!(requests.ask(1, id(1)));
        for peer in [2, 1, 3, 2] {
            assert!(!requests.ask(peer, id(1)));
        }
        assert_eq!(requests.failed(2, &id(1)), None, "not the one we wait for");
        assert_eq!(requests.failed(1, &id(1)), Some(2));
        assert_eq!(requests.disconnected(3), []);
        assert_eq!(requests.disconnected(2), []);
        assert!(requests.ask(3, id(1)));
    }
}
