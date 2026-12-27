// SPDX-License-Identifier: MIT OR Apache-2.0

use bitcoin::Amount;
use bitcoin::Network;
use bitcoin::ScriptBuf;
use bitcoin::Sequence;
use bitcoin::TxIn;
use bitcoin::TxMerkleNode;
use bitcoin::TxOut;
use bitcoin::Witness;
use bitcoin::absolute::LockTime;
use bitcoin::constants::genesis_block;
use bitcoin::script::Builder;
use bitcoin::transaction::Version;
use tempfile::TempDir;

use super::*;
use crate::p2p_wire::tests::utils::mock_chain::MockChain;

/// Anyone can spend it: the tests are about coins, not signatures.
fn open_script() -> ScriptBuf {
    Builder::new().push_int(1).into_script()
}

fn tx(inputs: &[OutPoint], outputs: &[u64]) -> Transaction {
    let input = inputs.iter().map(|p| TxIn {
        previous_output: *p,
        script_sig: ScriptBuf::new(),
        sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
        witness: Witness::default(),
    });
    let output = outputs.iter().map(|value| TxOut {
        value: Amount::from_sat(*value),
        script_pubkey: open_script(),
    });
    Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: input.collect(),
        output: output.collect(),
    }
}

fn out(tx: &Transaction, vout: u32) -> OutPoint {
    OutPoint::new(tx.compute_txid(), vout)
}

struct Net {
    dir: TempDir,
    chain: MockChain,
    blocks: Vec<Block>,
    coins: RecentCoins,
    pool: TxPool,
}

impl Net {
    fn new(window: u32) -> Self {
        let genesis = genesis_block(Network::Regtest);
        let chain = MockChain::default();
        chain.set_hashes(vec![genesis.block_hash()]);
        let dir = TempDir::new().unwrap();
        let coins = RecentCoins::with_window(dir.path(), &chain, window, None);
        Self {
            dir,
            chain,
            blocks: vec![genesis],
            coins,
            pool: TxPool::default(),
        }
    }

    /// Appends a block to the chain, after removing `drop` blocks.
    fn mine(&mut self, drop: usize, txs: &[Transaction]) {
        self.blocks.truncate(self.blocks.len() - drop);
        let height = self.blocks.len() as u32;
        let mut coinbase = tx(&[OutPoint::null()], &[50_000]);
        // The number of blocks dropped makes each branch unique
        coinbase.input[0].script_sig = Builder::new()
            .push_int(i64::from(height))
            .push_int(drop as i64)
            .into_script();
        let mut block = self.blocks.last().unwrap().clone();
        block.header.prev_blockhash = block.block_hash();
        block.txdata = [&[coinbase], txs].concat();
        block.header.merkle_root = TxMerkleNode::all_zeros();
        block.header.merkle_root = block.compute_merkle_root().unwrap();
        self.coins.stage(&block, height).unwrap();
        self.blocks.push(block.clone());
        let hashes = self.blocks.iter().map(Block::block_hash).collect();
        self.chain.set_hashes(hashes);

        if drop == 0 {
            self.coins.connect(&self.chain, &block, height);
            self.pool.connect(&block);
        } else {
            let disconnected = self.coins.disconnected(&self.chain);
            self.coins.connect(&self.chain, &block, height);
            self.pool.replay(&self.chain, &self.coins, disconnected);
        }
        assert!(self.coins.matches(&self.chain));
    }

    /// A confirmed transaction with these outputs. The mock chain doesn't check its input.
    fn fund(&mut self, outputs: &[u64]) -> Transaction {
        let unknown = OutPoint::new(Txid::from_byte_array([9; 32]), self.blocks.len() as u32);
        let funding = tx(&[unknown], outputs);
        self.mine(0, std::slice::from_ref(&funding));
        funding
    }

    fn accept(&mut self, tx: &Transaction) -> Result<(), Refused> {
        self.pool.accept(&self.chain, &self.coins, tx.clone())
    }

    fn has(&self, p: &OutPoint) -> bool {
        self.coins.get(&self.chain, p).is_some()
    }

    fn selected(&self) -> Vec<Txid> {
        let tip = self.blocks.last().unwrap().block_hash();
        let picked = self.pool.select(&self.chain, &self.coins, tip).unwrap();
        picked.iter().map(|(tx, _)| tx.compute_txid()).collect()
    }
}

#[test]
fn coins_follow_the_chain() {
    let mut net = Net::new(32);
    let funding = net.fund(&[1_000, 2_000]);
    let (a, b) = (out(&funding, 0), out(&funding, 1));
    let coin = net.coins.get(&net.chain, &a).unwrap();
    assert_eq!(coin.txout.value.to_sat(), 1_000);
    assert_eq!((coin.creation_height, coin.is_coinbase), (1, false));

    let spend = tx(&[a], &[900]);
    net.mine(0, std::slice::from_ref(&spend));
    assert!(!net.has(&a) && net.has(&b) && net.has(&out(&spend, 0)));

    // Another branch without the spend: the coin is back, what it created is gone
    net.mine(1, &[]);
    assert!(net.has(&a) && net.has(&b) && !net.has(&out(&spend, 0)));
}

#[test]
fn coins_survive_a_restart_but_not_a_damaged_file() {
    let mut net = Net::new(32);
    let old = net.fund(&[1_000]);
    let middle = net.fund(&[1_000]);
    let new = net.fund(&[1_000]);
    let (before, _) = net.coins.stats();
    let open = |net: &Net| RecentCoins::with_window(net.dir.path(), &net.chain, 32, None);
    let coins = open(&net);
    assert_eq!(coins.stats(), net.coins.stats());
    assert_eq!(before, 1);

    // The middle block may have spent the old coin: without it, only the last block is sure
    let hash = net.blocks[2].block_hash();
    let path = net.dir.path().join(format!("recent_blocks/2-{hash}"));
    let mut data = std::fs::read(&path).unwrap();
    let last = data.len() - 10;
    data[last] ^= 1;
    std::fs::write(&path, data).unwrap();
    net.coins = open(&net);
    assert!(net.coins.matches(&net.chain));
    assert!(!net.has(&out(&old, 0)) && !net.has(&out(&middle, 0)) && net.has(&out(&new, 0)));
}

#[test]
fn old_coins_expire() {
    let mut net = Net::new(16);
    let funding = net.fund(&[1_000]);
    for _ in 0..20 {
        net.mine(0, &[]);
    }
    assert!(!net.has(&out(&funding, 0)));
    assert_eq!(
        net.accept(&tx(&[out(&funding, 0)], &[900])),
        Err(Refused::UnknownCoin)
    );
    let files = std::fs::read_dir(net.dir.path().join("recent_blocks")).unwrap();
    assert_eq!(files.count(), 16);
}

#[test]
fn accepts_only_what_can_be_mined() {
    let mut net = Net::new(32);
    let funding = net.fund(&[10_000, 10_000]);
    let (a, b) = (out(&funding, 0), out(&funding, 1));

    assert_eq!(net.accept(&tx(&[a], &[10_001])), Err(Refused::Invalid));
    let absent = OutPoint::new(a.txid, 7);
    assert_eq!(net.accept(&tx(&[absent], &[1])), Err(Refused::UnknownCoin));
    let coinbase = OutPoint::new(net.blocks[1].txdata[0].compute_txid(), 0);
    assert_eq!(net.accept(&tx(&[coinbase], &[1])), Err(Refused::Invalid));
    let mut locked = tx(&[a], &[9_000]);
    locked.lock_time = LockTime::from_consensus(1_000);
    assert_eq!(net.accept(&locked), Err(Refused::Invalid));

    let parent = tx(&[a], &[9_000]);
    let child = tx(&[out(&parent, 0), b], &[10_000]);
    assert_eq!(net.accept(&child), Err(Refused::UnknownCoin));
    assert_eq!(net.accept(&parent), Ok(()));
    assert_eq!(net.accept(&parent), Err(Refused::Known));
    // Remembered until the next block
    assert_eq!(net.accept(&child), Err(Refused::Known));
    let other = tx(&[out(&parent, 0), b], &[10_001]);
    assert_eq!(net.accept(&other), Ok(()));
    assert_eq!(
        net.selected(),
        [parent.compute_txid(), other.compute_txid()]
    );
}

#[test]
fn a_wrong_witness_does_not_block_the_right_one() {
    let mut net = Net::new(32);
    let funding = net.fund(&[10_000]);
    let good = tx(&[out(&funding, 0)], &[9_000]);
    let mut bad = good.clone();
    // A witness on a script that takes none is invalid, and leaves the txid unchanged
    bad.input[0].witness.push([1]);
    assert_eq!(bad.compute_txid(), good.compute_txid());
    assert_eq!(net.accept(&bad), Err(Refused::Invalid));
    assert_eq!(net.accept(&good), Ok(()));
    assert!(net.pool.verified(&good).is_some());
    assert!(net.pool.verified(&bad).is_none());
}

#[test]
fn replacement_must_pay_more() {
    let mut net = Net::new(32);
    let funding = net.fund(&[100_000]);
    let coin = out(&funding, 0);
    let first = tx(&[coin], &[99_000]);
    let child = tx(&[out(&first, 0)], &[97_000]);
    assert_eq!(net.accept(&first), Ok(()));
    assert_eq!(net.accept(&child), Ok(()));
    // Better than the first one, but not than both
    assert_eq!(net.accept(&tx(&[coin], &[98_000])), Err(Refused::Conflict));
    let best = tx(&[coin], &[90_000]);
    assert_eq!(net.accept(&best), Ok(()));
    assert_eq!(net.selected(), [best.compute_txid()]);
    assert_eq!((net.pool.len(), net.pool.counters.replaced), (1, 2));
    assert_eq!(net.pool.bytes(), best.total_size());
}

#[test]
fn blocks_confirm_and_conflict() {
    let mut net = Net::new(32);
    let funding = net.fund(&[10_000, 10_000]);
    let (a, b) = (out(&funding, 0), out(&funding, 1));
    let parent = tx(&[a], &[9_000]);
    let child = tx(&[out(&parent, 0)], &[8_000]);
    let doomed = tx(&[b], &[9_000]);
    let doomed_child = tx(&[out(&doomed, 0)], &[8_000]);
    for tx in [&parent, &child, &doomed, &doomed_child] {
        assert_eq!(net.accept(tx), Ok(()));
    }
    net.mine(0, &[parent, tx(&[b], &[5_000])]);
    assert_eq!(net.selected(), [child.compute_txid()]);
    assert_eq!(net.pool.len(), 1);
}

#[test]
fn a_reorg_gives_transactions_back() {
    let mut net = Net::new(32);
    let funding = net.fund(&[10_000, 10_000]);
    let mined = tx(&[out(&funding, 0)], &[9_000]);
    let later = tx(&[out(&mined, 0)], &[8_000]);
    let rival = tx(&[out(&funding, 1)], &[9_000]);
    net.mine(0, std::slice::from_ref(&mined));
    net.mine(0, &[]);
    assert_eq!(net.accept(&later), Ok(()));
    assert_eq!(net.accept(&rival), Ok(()));

    // The new branch confirms something else instead
    net.mine(2, &[tx(&[out(&funding, 1)], &[7_000])]);
    assert_eq!(net.selected(), [mined.compute_txid(), later.compute_txid()]);
}

#[test]
fn a_removed_witness_does_not_block_the_right_one() {
    let mut net = Net::new(32);
    // Pay to the hash of a script that anyone can spend, but only with its witness
    let mut funding = tx(
        &[OutPoint::new(Txid::from_byte_array([8; 32]), 0)],
        &[10_000],
    );
    funding.output[0].script_pubkey = open_script().to_p2wsh();
    net.mine(0, std::slice::from_ref(&funding));
    let mut good = tx(&[out(&funding, 0)], &[9_000]);
    let stripped = good.clone();
    good.input[0].witness.push(open_script().as_bytes());
    assert_eq!(net.accept(&stripped), Err(Refused::Invalid));
    assert_eq!(net.accept(&good), Ok(()));
}

#[test]
fn fees_have_a_floor_and_replacements_pay_for_themselves() {
    let mut net = Net::new(32);
    let funding = net.fund(&[100_000, 100_000]);
    assert_eq!(
        net.accept(&tx(&[out(&funding, 1)], &[100_000])),
        Err(Refused::LowFee)
    );
    let first = tx(&[out(&funding, 0)], &[99_000]);
    assert_eq!(net.accept(&first), Ok(()));
    let one_more = tx(&[out(&funding, 0)], &[98_999]);
    assert_eq!(net.accept(&one_more), Err(Refused::Conflict));
}

#[test]
fn a_replacement_respects_the_size_limit() {
    let mut net = Net::new(32);
    let funding = net.fund(&[1_000_000, 1_000_000]);
    let first = tx(&[out(&funding, 0)], &[999_000]);
    let other = tx(&[out(&funding, 1)], &[900_000]);
    assert_eq!(net.accept(&first), Ok(()));
    assert_eq!(net.accept(&other), Ok(()));
    // Pretend that the pool is full of transactions that pay more
    net.pool.bytes = MAX_BYTES;
    let mut bigger = tx(&[out(&funding, 0)], &[980_000]);
    bigger.output.extend(tx(&[], &[1; 20]).output);
    assert_eq!(net.accept(&bigger), Err(Refused::Unavailable));
}

#[test]
fn children_wait_for_their_parents() {
    let mut net = Net::new(32);
    let funding = net.fund(&[100_000, 100_000]);
    let parents = [
        tx(&[out(&funding, 0)], &[99_000]),
        tx(&[out(&funding, 1)], &[98_000]),
    ];
    let child = tx(&[out(&parents[0], 0), out(&parents[1], 0)], &[190_000]);
    let grandchild = tx(&[out(&child, 0)], &[180_000]);
    let ids = |txs: &[Transaction]| {
        let mut ids: Vec<_> = txs.iter().map(Transaction::compute_txid).collect();
        ids.sort();
        ids
    };
    let mut receive =
        |tx: &Transaction, peer| (net.pool).receive(&net.chain, &net.coins, tx.clone(), peer);
    let asked = |txs: &[Transaction]| {
        let ids = ids(txs).into_iter();
        ids.map(|id| (1, id)).collect::<Vec<_>>()
    };
    let only_child = asked(std::slice::from_ref(&child));
    assert_eq!(receive(&grandchild, 1), only_child);
    assert_eq!(receive(&child, 1), asked(&parents));
    assert_eq!(receive(&parents[0], 1), []);
    assert_eq!(receive(&parents[1], 1), []);
    assert_eq!(net.pool.len(), 4);
    assert!(net.pool.orphans.is_empty());
}

#[test]
fn a_peer_can_not_fill_the_waiting_room() {
    let mut net = Net::new(32);
    net.fund(&[1_000]);
    let orphan = |n: u32| {
        let parent = Txid::hash(&n.to_le_bytes());
        tx(&[OutPoint::new(parent, 0)], &[1_000])
    };
    for n in 0..1_000 {
        net.pool.receive(&net.chain, &net.coins, orphan(n), 1);
    }
    let waiting = |pool: &TxPool, range: std::ops::Range<u32>| {
        range
            .filter(|n| pool.orphans.contains(&orphan(*n).compute_txid()))
            .count()
    };
    assert_eq!(waiting(&net.pool, 0..1_000), 100);
    // Another peer still has its own room, and gets asked for the parent
    let asked = net.pool.receive(&net.chain, &net.coins, orphan(2_000), 2);
    assert_eq!(asked.len(), 1);
    net.pool.retries(Some(1));
    assert_eq!(waiting(&net.pool, 0..1_000), 0);
    assert_eq!(waiting(&net.pool, 2_000..2_001), 1);
}

#[test]
fn a_wrong_copy_waiting_does_not_hide_the_right_one() {
    let mut net = Net::new(32);
    let funding = net.fund(&[100_000]);
    let mut parent = tx(&[out(&funding, 0)], &[99_000]);
    parent.output[0].script_pubkey = open_script().to_p2wsh();
    let mut good = tx(&[out(&parent, 0)], &[98_000]);
    let wrong = good.clone();
    good.input[0].witness.push(open_script().as_bytes());
    let (parent_id, id) = (parent.compute_txid(), good.compute_txid());

    let pool = &mut net.pool;
    let asked = pool.receive(&net.chain, &net.coins, wrong, 1);
    assert_eq!(asked, [(1, parent_id)]);
    assert_eq!(pool.request(2, vec![id]), [], "remembered for later");
    // The parent arrives, the copy of peer 1 is wrong: ask peer 2
    let asked = pool.receive(&net.chain, &net.coins, parent, 1);
    assert_eq!(asked, [(2, id)]);
    assert_eq!(pool.receive(&net.chain, &net.coins, good, 2), []);
    assert_eq!(pool.len(), 2);
}

#[test]
fn others_are_asked_when_a_peer_leaves() {
    let mut net = Net::new(32);
    net.fund(&[1_000]);
    let orphan = tx(&[OutPoint::new(Txid::hash(&[7]), 0)], &[1_000]);
    let id = orphan.compute_txid();
    net.pool.receive(&net.chain, &net.coins, orphan, 1);
    assert_eq!(net.pool.request(2, vec![id]), []);
    assert_eq!(net.pool.retries(Some(1)), [(2, id)]);
}

#[test]
fn a_full_waiting_room_refuses_nothing_for_others() {
    let mut net = Net::new(32);
    net.fund(&[1_000]);
    let orphan = |n: u32| {
        let parent = Txid::hash(&n.to_le_bytes());
        tx(&[OutPoint::new(parent, 0)], &[1_000])
    };
    for n in 0..200 {
        net.pool.receive(&net.chain, &net.coins, orphan(n), 1);
    }
    let id = orphan(199).compute_txid();
    assert_eq!(net.pool.request(2, vec![id]), [id]);
}
