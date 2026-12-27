// SPDX-License-Identifier: MIT OR Apache-2.0

//! Bounded regtest proof source. Never infer prevouts from the relay pool.
use std::collections::HashMap;
use std::collections::HashSet;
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
use floresta_chain::pruned_utreexo::consensus::LockTimeCutoff;
use rustreexo::mem_forest::MemForest;
use rustreexo::node_hash::BitcoinNodeHash;
use rustreexo::proof::Proof;

#[derive(Default)]
pub(super) struct History {
    blocks: Vec<Arc<Block>>,
    bytes: usize,
}

#[derive(Default)]
pub(super) struct Spend {
    pub inputs: HashMap<OutPoint, UtxoData>,
    pub hashes: Vec<sha256::Hash>,
    pub proof: Proof,
}

struct View {
    forest: MemForest,
    coins: HashMap<OutPoint, (UtxoData, sha256::Hash)>,
}

fn node_hash(hash: &sha256::Hash) -> BitcoinNodeHash {
    BitcoinNodeHash::Some(hash.to_byte_array())
}

impl History {
    pub fn record(&mut self, block: Arc<Block>, chain: &impl ChainBackend) {
        let size = self.bytes + block.total_size();
        if self.blocks.len() >= 512
            || size > 4_000_000
            || chain.get_validation_index().ok() != Some(self.blocks.len() as u32 + 1)
            || self
                .blocks
                .last()
                .is_some_and(|p| p.block_hash() != block.header.prev_blockhash)
        {
            *self = Self::default();
            return;
        }
        self.bytes = size;
        self.blocks.push(block);
    }

    fn view(&self, chain: &impl ChainBackend, parent: BlockHash) -> Option<View> {
        if chain.get_params().network != Network::Regtest
            || self.blocks.last()?.block_hash() != parent
            || chain.get_best_block().ok()? != (self.blocks.len() as u32, parent)
            || chain.get_validation_index().ok()? != self.blocks.len() as u32
        {
            return None;
        }
        let mut forest = MemForest::new();
        let mut coins = HashMap::new();
        for (index, block) in self.blocks.iter().enumerate() {
            let height = index as u32 + 1;
            let block_hash = block.block_hash();
            let creation_time = chain.get_mtp_by_height(height - 1).ok()?;
            let spent: HashSet<_> = block
                .txdata
                .iter()
                .skip(1)
                .flat_map(|tx| tx.input.iter().map(|i| i.previous_output))
                .collect();
            let mut del = Vec::new();
            for point in spent.iter() {
                if let Some((_, hash)) = coins.remove(point) {
                    del.push(node_hash(&hash));
                }
            }
            let adds = get_block_adds(block, height, block_hash);
            forest.modify(&adds, &del).ok()?;
            for tx in &block.txdata {
                let txid = tx.compute_txid();
                for (vout, output) in tx.output.iter().enumerate() {
                    let prevout = OutPoint::new(txid, vout as u32);
                    if spent.contains(&prevout) || Consensus::is_unspendable(&output.script_pubkey)
                    {
                        continue;
                    }
                    let data = UtxoData {
                        txout: output.clone(),
                        is_coinbase: tx.is_coinbase(),
                        creation_height: height,
                        creation_time,
                    };
                    let leaf = LeafData {
                        block_hash,
                        prevout,
                        header_code: height * 2 + u32::from(data.is_coinbase),
                        utxo: output.clone(),
                    };
                    coins.insert(prevout, (data, leaf._get_leaf_hashes()));
                }
            }
        }
        if !forest
            .get_roots()
            .iter()
            .map(|n| n.get_data())
            .eq(chain.acc().roots)
        {
            return None;
        }
        Some(View { forest, coins })
    }

    pub fn spend(&self, chain: &impl ChainBackend, block: &Block) -> Option<Spend> {
        if block.txdata.len() == 1 {
            return Some(Spend::default());
        }
        let view = self.view(chain, block.header.prev_blockhash)?;
        view.prove(chain, &block.txdata[1..])
    }

    // Keep CPU bounded. Retry deferred children only after a parent was added.
    pub fn select(
        &self,
        chain: &impl ChainBackend,
        parent: BlockHash,
        mut pool: Vec<Transaction>,
    ) -> Option<Vec<(Transaction, u64)>> {
        if pool.is_empty() {
            return Some(vec![]);
        }
        let view = self.view(chain, parent)?;
        let height = self.blocks.len() as u32 + 1;
        let mtp = chain.get_mtp_by_height(height - 1).ok()?;
        let flags = chain
            .get_chain_params()
            .mining_script_flags(height, BlockHash::all_zeros())?;
        let mut coins: HashMap<_, _> = view
            .coins
            .iter()
            .map(|(p, (d, _))| (*p, d.clone()))
            .collect();
        let mut selected = Vec::new();
        let mut weight = 0;
        let mut sigops = 0;
        pool.sort_by_cached_key(|tx| tx.compute_txid());
        for _ in 0..pool.len() {
            let before = selected.len();
            pool.retain(|tx| {
                if weight + tx.weight().to_wu() > 60_000
                    || tx.is_coinbase()
                    || !Consensus::is_final_transaction(tx, height, LockTimeCutoff::Mtp(mtp))
                {
                    return false;
                }
                let Some(mut inputs) = tx
                    .input
                    .iter()
                    .map(|i| {
                        let p = i.previous_output;
                        Some((p, coins.get(&p)?.clone()))
                    })
                    .collect::<Option<HashMap<_, _>>>()
                else {
                    return true;
                };
                let cost =
                    tx.total_sigop_cost(|point| inputs.get(point).map(|coin| coin.txout.clone()));
                if sigops + cost > 76_000 {
                    return false;
                }
                let Ok((value, out)) = Consensus::verify_transaction(
                    tx,
                    &mut inputs,
                    height,
                    LockTimeCutoff::Mtp(mtp),
                    true,
                    flags,
                ) else {
                    return false;
                };
                for input in &tx.input {
                    coins.remove(&input.previous_output);
                }
                let id = tx.compute_txid();
                for (vout, output) in tx.output.iter().enumerate() {
                    if !Consensus::is_unspendable(&output.script_pubkey) {
                        coins.insert(
                            OutPoint::new(id, vout as u32),
                            UtxoData {
                                txout: output.clone(),
                                is_coinbase: false,
                                creation_height: height,
                                creation_time: mtp,
                            },
                        );
                    }
                }
                sigops += cost;
                weight += tx.weight().to_wu();
                selected.push((tx.clone(), (value - out).to_sat()));
                false
            });
            if selected.len() == before {
                break;
            }
        }
        let txs: Vec<_> = selected.iter().map(|(tx, _)| tx.clone()).collect();
        if !txs.is_empty() {
            view.prove(chain, &txs)?;
        }
        Some(selected)
    }
}

impl View {
    fn prove(&self, chain: &impl ChainBackend, txs: &[Transaction]) -> Option<Spend> {
        let mut spend = Spend::default();
        let mut seen = HashSet::new();
        let mut created = HashSet::new();
        for tx in txs {
            for input in &tx.input {
                let p = input.previous_output;
                if !seen.insert(p) {
                    return None;
                }
                if !created.contains(&p.txid) {
                    let (data, hash) = self.coins.get(&p)?;
                    spend.inputs.insert(p, data.clone());
                    spend.hashes.push(*hash);
                }
            }
            created.insert(tx.compute_txid());
        }
        let targets: Vec<_> = spend.hashes.iter().map(node_hash).collect();
        spend.proof = self.forest.prove(&targets).ok()?;
        chain
            .acc()
            .verify(&spend.proof, &targets)
            .ok()?
            .then_some(spend)
    }
}
