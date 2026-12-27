// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::HashMap;
use std::collections::HashSet;

use bitcoin::BlockHash;
use bitcoin::Transaction;
use bitcoin::Txid;
use bitcoin::hashes::Hash;
use floresta_chain::ChainBackend;
use floresta_chain::UtxoData;
use floresta_chain::pruned_utreexo::consensus::Consensus;
use floresta_chain::pruned_utreexo::consensus::LockTimeCutoff;

use super::ProofManager;

pub(in crate::p2p_wire::node) struct Entry {
    pub fee: u64,
    pub weight: u64,
    pub sigops: usize,
    pub parents: Vec<Txid>,
}

// Iterative postorder keeps parent-first ordering without recursive calls.
fn package(
    root: Txid,
    entries: &HashMap<Txid, Entry>,
    included: &HashSet<Txid>,
) -> Option<Vec<Txid>> {
    let mut seen = HashSet::new();
    let mut stack = vec![(root, false)];
    let mut order = vec![];
    while let Some((id, visited)) = stack.pop() {
        if included.contains(&id) {
            continue;
        }
        if visited {
            order.push(id);
            continue;
        }
        if !seen.insert(id) {
            continue;
        }
        stack.push((id, true));
        stack.extend(entries.get(&id)?.parents.iter().map(|p| (*p, false)));
    }
    Some(order)
}

/// Picks the packages that pay the most per weight unit, parents first.
///
/// `accept` has a last say on each package. Without `limited`, a block limit doesn't apply.
pub(in crate::p2p_wire::node) fn fill_block(
    entries: &HashMap<Txid, Entry>,
    limited: bool,
    mut accept: impl FnMut(&[Txid]) -> bool,
) -> Vec<Txid> {
    let mut included = HashSet::new();
    let mut ranked = Vec::new();
    for &id in entries.keys() {
        if let Some(ids) = package(id, entries, &included) {
            let fee = ids.iter().map(|i| u128::from(entries[i].fee)).sum::<u128>();
            let weight = (ids.iter())
                .map(|i| u128::from(entries[i].weight))
                .sum::<u128>();
            ranked.push((fee * 1_000_000 / weight, id));
        }
    }
    ranked.sort_unstable_by(|a, b| b.cmp(a));
    let mut result = vec![];
    // Reserve headroom for BDL's payout, witness and AuxPoW coinbase.
    let mut weight = 4000;
    let mut cost = 4000;
    for (_, id) in ranked {
        let Some(ids) = package(id, entries, &included) else {
            continue;
        };
        let w = ids.iter().map(|i| entries[i].weight).sum::<u64>();
        let c = ids.iter().map(|i| entries[i].sigops).sum::<usize>();
        if limited && (weight + w > bitcoin::Weight::MAX_BLOCK.to_wu() || cost + c > 80_000) {
            continue;
        }
        if !accept(&ids) {
            continue;
        }
        weight += w;
        cost += c;
        included.extend(&ids);
        result.extend(ids);
    }
    result
}

impl ProofManager {
    pub fn select(
        &self,
        chain: &impl ChainBackend,
        parent: BlockHash,
        pool: Vec<Transaction>,
        for_template: bool,
    ) -> Option<Vec<(Transaction, u64)>> {
        let state = &self.current;
        if pool.is_empty() {
            return Some(vec![]);
        }
        if state.tip != parent || !state.matches(chain) || !state.valid() {
            return None;
        }
        let height = state.height.checked_add(1)?;
        let mtp = chain.get_mtp_by_height(state.height).ok()?;
        let flags = chain
            .get_chain_params()
            .mining_script_flags(height, BlockHash::all_zeros())?;
        let coins = state.inputs(chain, &[])?;
        let pool: HashMap<_, _> = pool.into_iter().map(|tx| (tx.compute_txid(), tx)).collect();
        let mut entries = HashMap::new();
        for (&id, tx) in &pool {
            if tx.is_coinbase()
                || !Consensus::is_final_transaction(tx, height, LockTimeCutoff::Mtp(mtp))
            {
                continue;
            }
            let mut parents = vec![];
            let Some(mut inputs) = tx
                .input
                .iter()
                .map(|input| {
                    let p = input.previous_output;
                    let data = if let Some(source) = pool.get(&p.txid) {
                        let output = source.output.get(p.vout as usize)?;
                        if Consensus::is_unspendable(&output.script_pubkey) {
                            return None;
                        }
                        parents.push(p.txid);
                        UtxoData {
                            txout: output.clone(),
                            is_coinbase: false,
                            creation_height: height,
                            creation_time: mtp,
                        }
                    } else {
                        coins.get(&p)?.clone()
                    };
                    Some((p, data))
                })
                .collect::<Option<HashMap<_, _>>>()
            else {
                continue;
            };
            let sigops = tx.total_sigop_cost(|p| inputs.get(p).map(|coin| coin.txout.clone()));
            let Ok((value, out)) = Consensus::verify_transaction(
                tx,
                &mut inputs,
                height,
                LockTimeCutoff::Mtp(mtp),
                true,
                flags,
            ) else {
                continue;
            };
            entries.insert(
                id,
                Entry {
                    fee: (value - out).to_sat(),
                    weight: tx.weight().to_wu(),
                    sigops,
                    parents,
                },
            );
        }
        let mut spent = HashSet::new();
        let picked = fill_block(&entries, for_template, |ids| {
            let mut used = HashSet::new();
            let free = (ids.iter().flat_map(|i| &pool[i].input))
                .all(|i| !spent.contains(&i.previous_output) && used.insert(i.previous_output));
            if free {
                spent.extend(used);
            }
            free
        });
        let result: Vec<_> = (picked.into_iter())
            .map(|i| (pool[&i].clone(), entries[&i].fee))
            .collect();
        let txs: Vec<_> = result.iter().map(|(tx, _)| tx.clone()).collect();
        state.spend(chain, &txs, &[])?;
        Some(result)
    }
}
