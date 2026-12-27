// SPDX-License-Identifier: MIT OR Apache-2.0

//! Local regtest append, serialized with inbound blocks by the node event loop.
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use super::local_proofs::ProofManager;
use super::local_proofs::Retention;
use super::local_proofs::Snapshot;
use super::local_proofs::Spend;
use bitcoin::Block;
use bitcoin::Network;
use bitcoin::script::Builder;
use floresta_chain::ChainBackend;
use floresta_chain::pruned_utreexo::consensus::Consensus;
use floresta_chain::pruned_utreexo::consensus::LockTimeCutoff;
use std::sync::Arc;

fn check(
    chain: &impl ChainBackend,
    state: &Snapshot,
    block: &Block,
    mtp: u32,
    keep: &Retention,
    context: &[(u32, bitcoin::BlockHash, u32)],
) -> Result<(Snapshot, Spend), &'static str> {
    let params = chain.get_chain_params();
    let height = state.height.checked_add(1).ok_or("height-overflow")?;
    if block.header.prev_blockhash != state.tip {
        return Err("bad-prevblk");
    }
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
    let spend = state
        .spend(chain, &block.txdata[1..], context)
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
    let next = state
        .advance(block, &spend.proof, &spend.hashes, keep)
        .ok_or("accumulator")?;
    Ok((next, spend))
}

fn connect(
    chain: &impl ChainBackend,
    manager: &mut ProofManager,
    block: Arc<Block>,
    next: Snapshot,
    spend: Spend,
) -> Result<(), &'static str> {
    if !manager.current.matches(chain) {
        return Err("proof-state-mismatch");
    }
    chain
        .connect_block(&block, spend.proof, spend.inputs, spend.hashes)
        .map_err(|_| "connect-failed")?;
    chain.flush().map_err(|_| "flush-failed")?;
    manager.commit(next, block, chain)
}

pub(super) fn append(
    chain: &impl ChainBackend,
    block: Arc<Block>,
    manager: &mut ProofManager,
) -> Result<(), &'static str> {
    if chain.get_params().network != Network::Regtest {
        return Err("regtest-only");
    }
    if !manager.current.matches(chain) {
        manager.restore(chain);
    }
    let (height, tip) = chain.get_best_block().map_err(|_| "chain-read")?;
    if block.block_hash() == manager.current.tip {
        return Err("duplicate");
    }
    if block.header.prev_blockhash == manager.current.tip {
        let mtp = chain
            .get_mtp_by_height(manager.current.height)
            .map_err(|_| "chain-read")?;
        let (next, spend) = check(chain, &manager.current, &block, mtp, &manager.keep, &[])?;
        if height > manager.current.height
            && chain.get_block_hash(next.height).ok() != Some(next.tip)
        {
            return Err("inconclusive-not-best-prevblk");
        }
        manager.stage(&next, &block)?;
        if tip == manager.current.tip {
            chain
                .accept_header(block.header)
                .map_err(|_| "header-rejected")?;
        }
        connect(chain, manager, block, next, spend)?;
        return Ok(());
    }
    if height != manager.current.height {
        return Err("headers-ahead");
    }
    // One bounded competing branch. Never publish its headers until the
    // complete branch has passed contextual checks and has more regtest work.
    if manager
        .fork
        .last()
        .is_some_and(|b| b.block_hash() != block.header.prev_blockhash)
    {
        manager.fork.clear();
    }
    let base = manager.fork.first().unwrap_or(&block).header.prev_blockhash;
    let fork = chain
        .get_block_height(&base)
        .ok()
        .flatten()
        .ok_or("unknown-parent")?;
    if fork == 0
        || fork >= height
        || height - fork > manager.depth()
        || chain.get_block_hash(fork).ok() != Some(base)
    {
        return Err("reorg-history-unavailable");
    }
    let (ancestor, _) = manager.load(fork).ok_or("reorg-history-unavailable")?;
    if ancestor.tip != base || chain.mining_stump(fork) != Some(ancestor.stump.clone()) {
        return Err("reorg-proof-mismatch");
    }
    if manager.fork.iter().map(|b| b.total_size()).sum::<usize>() + block.total_size() > 16_000_000
    {
        return Err("reorg-memory-limit");
    }
    let mut times = Vec::new();
    for h in fork.saturating_sub(10)..=fork {
        let hash = chain.get_block_hash(h).map_err(|_| "chain-read")?;
        times.push(
            chain
                .get_block_header(&hash)
                .map_err(|_| "chain-read")?
                .time,
        );
    }
    let mut state = ancestor.clone();
    let mut branch = manager.fork.clone();
    branch.push(block.clone());
    let mut context = Vec::new();
    for candidate in &branch {
        let mut sorted = times.clone();
        sorted.sort_unstable();
        (state, _) = check(
            chain,
            &state,
            candidate,
            sorted[sorted.len() / 2],
            &manager.keep,
            &context,
        )?;
        context.push((state.height, state.tip, sorted[sorted.len() / 2]));
        times.push(candidate.header.time);
        if times.len() > 11 {
            times.remove(0);
        }
    }
    if state.height <= height {
        manager.fork = branch;
        return Err("inconclusive-not-best-prevblk");
    }
    let mut disconnected = Vec::new();
    let mut bytes = 0;
    for h in fork + 1..=height {
        let (_, old) = manager.load(h).ok_or("reorg-history-unavailable")?;
        if chain.get_block_hash(h).ok() != Some(old.block_hash()) {
            return Err("reorg-history-unavailable");
        }
        bytes += old.total_size();
        if bytes > 16_000_000 {
            return Err("reorg-memory-limit");
        }
        disconnected.extend(old.txdata.iter().skip(1).cloned());
    }
    manager.stage(&state, &block)?;
    for item in &branch {
        chain
            .accept_header(item.header)
            .map_err(|_| "header-rejected")?;
    }
    if chain.get_best_block().ok() != Some((state.height, state.tip)) || !ancestor.matches(chain) {
        return Err("reorg-inconclusive");
    }
    manager.current = ancestor;
    manager.fork.clear();
    manager.recent.clear();
    for item in branch {
        let mtp = chain
            .get_mtp_by_height(manager.current.height)
            .map_err(|_| "chain-read")?;
        let (next, spend) = check(chain, &manager.current, &item, mtp, &manager.keep, &[])?;
        manager.stage(&next, &item)?;
        connect(chain, manager, item, next, spend)?;
    }
    manager.disconnected = disconnected;
    Ok(())
}
