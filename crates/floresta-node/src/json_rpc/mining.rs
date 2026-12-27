// SPDX-License-Identifier: MIT OR Apache-2.0

use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use bitcoin::Block;
use bitcoin::Network;
use bitcoin::WitnessMerkleNode;
use bitcoin::Wtxid;
use bitcoin::consensus::deserialize;
use bitcoin::consensus::encode::serialize_hex;
use bitcoin::hashes::Hash;
use bitcoin::hashes::hex::FromHex;
use floresta_chain::pruned_utreexo::consensus::Consensus;
use serde_json::Value;
use serde_json::json;

use super::request::arg_parser::get_at;
use super::res::jsonrpc_interface::JsonRpcError as Error;
use super::server::RpcChain;
use super::server::RpcImpl;

/// Whether mainnet templates may be built, to compare them with real blocks. Never to mine.
fn template_dry_run() -> bool {
    std::env::var("FLORESTA_TEMPLATE_DRY_RUN").is_ok_and(|v| v == "1")
}

/// Whether blocks may be mined and published on mainnet. Off unless explicitly asked for.
fn mainnet_mining() -> bool {
    std::env::var("FLORESTA_MAINNET_MINING").is_ok_and(|v| v == "1")
}

impl<C: RpcChain> RpcImpl<C> {
    pub(super) async fn block_template(&self, params: &Value) -> Result<Value, Error> {
        let mainnet = self.network == Network::Bitcoin;
        let dry_run = mainnet && !mainnet_mining() && template_dry_run();
        if self.network != Network::Regtest && !dry_run && !(mainnet && mainnet_mining()) {
            return Err(Error::MethodNotFound);
        }
        let options: Value = get_at(params, 0, "template_request")?;
        if options.get("mode").is_some_and(|m| m != "template")
            || !options["rules"]
                .as_array()
                .is_some_and(|rules| rules.iter().any(|r| r == "segwit"))
        {
            return Err(Error::InvalidParameterStructure(
                "Expected template with segwit".into(),
            ));
        }
        let chain = &self.chain;
        let revision = || self.node.mining_revision();
        if let Some(id) = options.get("longpollid") {
            static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
            let _slot = SLOTS
                .try_acquire()
                .map_err(|_| Error::Node("Longpoll capacity".into()))?;
            let id = id
                .as_str()
                .ok_or_else(|| Error::InvalidParameterType("longpollid".into()))?;
            let start = std::time::Instant::now();
            while start.elapsed().as_secs() < 30 {
                let (_, tip) = chain.get_best_block().map_err(|_| Error::Chain)?;
                if id != format!("{tip}:{}", revision()) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
        let (index, prev) = chain.get_best_block().map_err(|_| Error::Chain)?;
        let longpollid = format!("{prev}:{}", revision());
        let height = index.checked_add(1).ok_or(Error::Chain)?;
        let mintime = chain
            .get_mtp_by_height(index)
            .map_err(|_| Error::Chain)?
            .checked_add(1)
            .ok_or(Error::InvalidSystemTime)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::InvalidSystemTime)?
            .as_secs();
        if u64::from(mintime) > now + 7200
            || chain.get_validation_index().map_err(|_| Error::Chain)? != index
            || chain.get_best_block().map_err(|_| Error::Chain)? != (index, prev)
        {
            return Err(Error::Node("No validated tip available".into()));
        }
        let curtime = u32::try_from(now)
            .map_err(|_| Error::InvalidSystemTime)?
            .max(mintime);
        let target = chain.get_next_target(curtime).map_err(|_| Error::Chain)?;
        let consensus = Consensus {
            parameters: chain.get_chain_params(),
        };
        let package = self
            .node
            .mining_transactions(prev)
            .await
            .map_err(|e| Error::Node(e.to_string()))?;
        if chain.get_best_block().map_err(|_| Error::Chain)? != (index, prev) {
            return Err(Error::Node("Parent changed during selection".into()));
        }
        let mut positions = std::collections::HashMap::new();
        let mut reward = consensus.get_subsidy(height).to_sat();
        let mut transactions = Vec::new();
        for (tx, fee) in &package {
            let txid = tx.compute_txid();
            let depends: std::collections::BTreeSet<usize> = tx
                .input
                .iter()
                .filter_map(|i| positions.get(&i.previous_output.txid).copied())
                .collect();
            transactions.push(
                json!({"data": serialize_hex(tx), "txid": txid, "hash": tx.compute_wtxid(),
                "fee": fee, "depends": depends, "weight": tx.weight().to_wu()}),
            );
            positions.insert(txid, transactions.len());
            reward = reward.checked_add(*fee).ok_or(Error::Chain)?;
        }
        let leaves = std::iter::once(Wtxid::all_zeros().to_raw_hash()).chain(
            package
                .iter()
                .map(|(tx, _)| tx.compute_wtxid().to_raw_hash()),
        );
        let root = WitnessMerkleNode::from_raw_hash(
            bitcoin::merkle_tree::calculate_root(leaves).ok_or(Error::Chain)?,
        );
        let commitment = Block::compute_witness_commitment(&root, &[0; 32]);
        let mut template = json!({
            "longpollid":longpollid, "version": 0x20000000, "previousblockhash": prev, "height": height,
            "bits": format!("{:08x}", target.to_compact_lossy().to_consensus()),
            "target": serialize_hex(&target.to_be_bytes()),
            "mintime": mintime, "curtime": curtime,
            "transactions": transactions, "coinbaseaux": {}, "coinbasevalue": reward,
            "rules": ["csv", "!segwit", "taproot"], "vbavailable": {}, "vbrequired": 0,
            "mutable": ["time"], "noncerange": "00000000ffffffff",
            "weightlimit": 4000000, "sigoplimit": 80000, "sizelimit": 4000000,
            "default_witness_commitment": format!("6a24aa21a9ed{}", serialize_hex(&commitment.to_byte_array()))
        });
        if dry_run {
            // `submitblock` stays unavailable: these templates are only meant to be checked
            template["dryrun"] = json!(true);
        }
        Ok(template)
    }

    /// What this node can prove without asking a Utreexo peer.
    pub(super) async fn utreexo_proof_status(&self) -> Result<Value, Error> {
        let s = self
            .node
            .proof_status()
            .await
            .map_err(|e| Error::Node(e.to_string()))?;
        Ok(json!({
            "enabled": s.enabled, "synced": s.synced, "height": s.height,
            "coins": s.coins, "limit": s.limit, "oldest_coin_height": s.oldest_coin,
            "watched_scripts": s.watched_scripts,
            "blocks": s.blocks, "empty_blocks": s.empty_blocks,
            "provable_blocks": s.provable_blocks, "local_blocks": s.local_blocks,
            "txs": s.txs, "provable_txs": s.provable_txs,
            "inputs": s.inputs, "provable_inputs": s.provable_inputs,
            "shadow_txs": s.shadow_txs, "shadow_selected": s.shadow_selected,
            "failures": s.failures,
        }))
    }

    /// The transactions that templates choose from.
    pub(super) async fn tx_pool_status(&self) -> Result<Value, Error> {
        let status = self.node.tx_pool_status().await;
        let Some(s) = status.map_err(|e| Error::Node(e.to_string()))? else {
            return Ok(json!({"enabled": false}));
        };
        Ok(json!({
            "enabled": true, "ready": s.ready,
            "first_block": s.first_block, "last_block": s.last_block, "coins": s.coins,
            "transactions": s.transactions, "bytes": s.bytes,
            "accepted": s.accepted, "replaced": s.replaced,
            "unknown_coin": s.unknown_coin, "invalid": s.invalid, "conflict": s.conflict,
        }))
    }

    pub(super) async fn submit_block(&self, params: &Value) -> Result<Value, Error> {
        if self.network != Network::Regtest
            && !(self.network == Network::Bitcoin && mainnet_mining())
        {
            return Err(Error::MethodNotFound);
        }
        let hex: String = get_at(params, 0, "hexdata")?;
        let raw = Vec::from_hex(&hex).map_err(|_| Error::InvalidHex)?;
        let block = deserialize(&raw).map_err(|e| Error::Decode(e.to_string()))?;
        match self
            .node
            .submit_block(block)
            .await
            .map_err(|e| Error::Node(e.to_string()))?
        {
            Ok(()) => Ok(Value::Null),
            Err(reason) => Ok(json!(reason)),
        }
    }
}
