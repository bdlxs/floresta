// SPDX-License-Identifier: MIT OR Apache-2.0

//! Local regtest append, serialized with inbound blocks by the node event loop.
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use super::local_proofs::History;
use bitcoin::Block;
use bitcoin::Network;
use bitcoin::script::Builder;
use floresta_chain::ChainBackend;
use floresta_chain::pruned_utreexo::consensus::Consensus;
use floresta_chain::pruned_utreexo::consensus::LockTimeCutoff;

pub(super) fn append(
    chain: &impl ChainBackend,
    block: &Block,
    history: &History,
) -> Result<(), &'static str> {
    let params = chain.get_chain_params();
    if params.network != Network::Regtest {
        return Err("regtest-only");
    }
    let (parent_height, parent) = chain.get_best_block().map_err(|_| "chain-read")?;
    if block.block_hash() == parent {
        return Err("duplicate");
    }
    if block.header.prev_blockhash != parent
        || chain.get_validation_index().map_err(|_| "chain-read")? != parent_height
    {
        return Err("inconclusive-not-best-prevblk");
    }
    let height = parent_height.checked_add(1).ok_or("height-overflow")?;
    let mtp = chain
        .get_mtp_by_height(parent_height)
        .map_err(|_| "chain-read")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "clock")?
        .as_secs();
    if block.header.time <= mtp {
        return Err("time-too-old");
    }
    if u64::from(block.header.time) > now + 7200 {
        return Err("time-too-new");
    }
    if block.header.version.to_consensus() < 4 {
        return Err("bad-version");
    }
    let target = params.params.max_attainable_target.to_compact_lossy();
    if block.header.bits != target {
        return Err("bad-diffbits");
    }
    block
        .header
        .validate_pow(target.into())
        .map_err(|_| "high-hash")?;
    let cb = block.txdata.first().ok_or("bad-cb-missing")?;
    if block.txdata.len() > 65
        || block
            .txdata
            .iter()
            .skip(1)
            .map(|tx| tx.weight().to_wu())
            .sum::<u64>()
            > 60_000
    {
        return Err("regtest-package-limit");
    }
    if !cb.is_coinbase() || cb.output.is_empty() {
        return Err("bad-cb-missing");
    }
    // rust-bitcoin skips the commitment check if all witnesses are empty.
    if cb.input[0].witness.is_empty()
        && cb.output.iter().any(|o| {
            let script = o.script_pubkey.as_bytes();
            script.len() >= 38 && script.starts_with(&[0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed])
        })
    {
        return Err("bad-witness-nonce-size");
    }
    let prefix = Builder::new().push_int(i64::from(height)).into_script();
    if !cb.input[0]
        .script_sig
        .as_bytes()
        .starts_with(prefix.as_bytes())
    {
        return Err("bad-cb-height");
    }
    let consensus = Consensus { parameters: params };
    consensus
        .check_block(block, height)
        .map_err(|_| "bad-block-structure")?;
    let spend = history
        .spend(chain, block)
        .ok_or("unavailable-utreexo-proof")?;
    let flags = consensus
        .parameters
        .mining_script_flags(height, block.block_hash())
        .ok_or("script-validation-unavailable")?;
    Consensus::verify_block_transactions(
        height,
        LockTimeCutoff::Mtp(mtp),
        spend.inputs.clone(),
        &block.txdata,
        consensus.get_subsidy(height),
        true,
        flags,
    )
    .map_err(|_| "bad-block-transactions")?;
    // Preflight the accumulator before publishing the header.
    Consensus::update_acc(
        &chain.acc(),
        block,
        height,
        spend.proof.clone(),
        spend.hashes.clone(),
    )
    .map_err(|_| "accumulator")?;
    chain
        .accept_header(block.header)
        .map_err(|_| "header-rejected")?;
    chain
        .connect_block(block, spend.proof, spend.inputs, spend.hashes)
        .map_err(|_| "connect-failed")?;
    chain.flush().map_err(|_| "flush-failed")?;
    if chain.get_validation_index().map_err(|_| "chain-read")? != height
        || chain.get_best_block().map_err(|_| "chain-read")? != (height, block.block_hash())
    {
        return Err("inconclusive");
    }
    Ok(())
}
