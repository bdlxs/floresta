// SPDX-License-Identifier: MIT OR Apache-2.0

//! The tracked subset is compared with a full forest, which shares none of its update code.
use bitcoin::Amount;
use bitcoin::Block;
use bitcoin::CompactTarget;
use bitcoin::ScriptBuf;
use bitcoin::Sequence;
use bitcoin::Transaction;
use bitcoin::TxIn;
use bitcoin::TxMerkleNode;
use bitcoin::TxOut;
use bitcoin::Witness;
use bitcoin::absolute::LockTime;
use bitcoin::block::Header;
use bitcoin::block::Version;
use bitcoin::transaction;
use rustreexo::mem_forest::MemForest;

use super::*;

/// Deterministic xorshift, so failures can be replayed.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

fn script(id: u32) -> ScriptBuf {
    ScriptBuf::from_bytes([&[0x51, 0x20][..], &[7; 28], &id.to_le_bytes()].concat())
}

fn tx(inputs: Vec<OutPoint>, scripts: Vec<ScriptBuf>) -> Transaction {
    Transaction {
        version: transaction::Version::TWO,
        lock_time: LockTime::ZERO,
        input: inputs
            .into_iter()
            .map(|previous_output| TxIn {
                previous_output,
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            })
            .collect(),
        output: scripts
            .into_iter()
            .map(|script_pubkey| TxOut {
                value: Amount::from_sat(1000),
                script_pubkey,
            })
            .collect(),
    }
}

/// A chain of blocks along with the full forest of every unspent coin.
struct Model {
    forest: MemForest<BitcoinNodeHash>,
    unspent: Vec<LeafData>,
    /// A coin that is never picked as an input.
    frozen: Option<OutPoint>,
    state: Snapshot,
    ids: u32,
}

impl Model {
    fn new() -> Self {
        Self {
            forest: MemForest::new(),
            unspent: vec![],
            frozen: None,
            state: Snapshot {
                height: 0,
                tip: BlockHash::all_zeros(),
                stump: Stump::new(),
                coins: vec![],
                proof: Proof::default(),
            },
            ids: 0,
        }
    }

    fn next_script(&mut self) -> ScriptBuf {
        self.ids += 1;
        script(self.ids)
    }

    /// Mines `count` transactions, each spending two coins picked at random.
    fn mine(&mut self, rng: &mut Rng, count: usize, keep: &Retention, pay: Option<ScriptBuf>) {
        let height = self.state.height + 1;
        let mut coinbase = tx(vec![OutPoint::null()], vec![self.next_script()]);
        coinbase.input[0].script_sig = ScriptBuf::from_bytes(height.to_le_bytes().to_vec());
        coinbase.output.extend(pay.map(|script_pubkey| TxOut {
            value: Amount::from_sat(1),
            script_pubkey,
        }));
        let mut txdata = vec![coinbase];
        let mut spent = vec![];
        for _ in 0..count {
            let mut inputs = vec![];
            for _ in 0..2.min(self.unspent.len()) {
                let pick = rng.below(self.unspent.len());
                if Some(self.unspent[pick].prevout) == self.frozen {
                    continue;
                }
                let leaf = self.unspent.swap_remove(pick);
                inputs.push(leaf.prevout);
                spent.push(leaf);
            }
            let scripts = (0..1 + rng.below(4)).map(|_| self.next_script()).collect();
            let parent = tx(inputs, scripts);
            // Some coins are created and spent by the same block, others are unspendable.
            let child = OutPoint::new(parent.compute_txid(), 0);
            txdata.push(parent);
            if rng.below(3) == 0 {
                let op_return = ScriptBuf::from_bytes(vec![0x6a]);
                let scripts = vec![op_return, self.next_script()];
                txdata.push(tx(vec![child], scripts));
            }
        }
        let block = Block {
            header: Header {
                version: Version::TWO,
                prev_blockhash: self.state.tip,
                merkle_root: TxMerkleNode::all_zeros(),
                time: height,
                bits: CompactTarget::from_consensus(0x207f_ffff),
                nonce: 0,
            },
            txdata,
        };

        // Reference side: full forest and complete list of coins.
        let hashes: Vec<_> = spent.iter().map(|l| l._get_leaf_hashes()).collect();
        let dels: Vec<_> = hashes.iter().map(node_hash).collect();
        let proof = self.forest.prove(&dels).unwrap();
        let tip = block.block_hash();
        let adds = get_block_adds(&block, height, tip);
        self.forest.modify(&adds, &dels).unwrap();
        let consumed: HashSet<_> = block
            .txdata
            .iter()
            .flat_map(|t| t.input.iter().map(|i| i.previous_output))
            .collect();
        for t in &block.txdata {
            for (vout, utxo) in t.output.iter().enumerate() {
                let prevout = OutPoint::new(t.compute_txid(), vout as u32);
                if !consumed.contains(&prevout) && !Consensus::is_unspendable(&utxo.script_pubkey) {
                    self.unspent.push(LeafData {
                        block_hash: tip,
                        prevout,
                        header_code: height * 2 + u32::from(t.is_coinbase()),
                        utxo: utxo.clone(),
                    });
                }
            }
        }

        self.state = self.state.advance(&block, &proof, &hashes, keep).unwrap();
        self.check(keep);
    }

    fn check(&self, keep: &Retention) {
        let state = &self.state;
        assert!(state.valid() && state.coins.len() <= keep.limit);
        let roots: Vec<_> = self
            .forest
            .get_roots()
            .iter()
            .map(|r| r.get_data())
            .collect();
        let filled = |roots: &[BitcoinNodeHash]| -> HashSet<_> { roots.iter().copied().collect() };
        assert_eq!(filled(&state.stump.roots), filled(&roots));
        assert_eq!(state.stump.leaves, self.forest.leaves);
        // Same proof as the full forest, for the very same coins.
        let hashes = state.hashes();
        let reference = self.forest.prove(&hashes).unwrap();
        assert_eq!(state.proof, reference);
        // Nothing spent, nothing invented.
        let unspent: HashSet<_> = self.unspent.iter().map(|l| l.prevout).collect();
        assert!(state.coins.iter().all(|l| unspent.contains(&l.prevout)));
    }
}

fn rolling(limit: usize) -> Retention {
    Retention {
        limit,
        rolling: true,
        watch: HashSet::new(),
    }
}

#[test]
fn rolling_window_matches_full_forest() {
    for seed in 1..=4 {
        let (mut rng, mut model) = (Rng(seed * 0x9e37_79b9), Model::new());
        let keep = rolling(40);
        for _ in 0..60 {
            let count = rng.below(12);
            model.mine(&mut rng, count, &keep, None);
        }
        assert!(model.unspent.len() > keep.limit);
        assert_eq!(model.state.coins.len(), keep.limit);
        // Exactly the newest coins survive.
        let mut heights: Vec<_> = model.unspent.iter().map(|l| l.header_code >> 1).collect();
        heights.sort_unstable_by(|a, b| b.cmp(a));
        let mut kept: Vec<_> = model
            .state
            .coins
            .iter()
            .map(|l| l.header_code >> 1)
            .collect();
        kept.sort_unstable_by(|a, b| b.cmp(a));
        assert_eq!(kept, heights[..keep.limit]);
    }
}

#[test]
fn block_larger_than_the_window() {
    let (mut rng, mut model, keep) = (Rng(11), Model::new(), rolling(16));
    for _ in 0..5 {
        model.mine(&mut rng, 60, &keep, None);
        assert_eq!(model.state.coins.len(), keep.limit);
    }
}

#[test]
fn unlimited_window_tracks_every_coin() {
    let (mut rng, mut model, keep) = (Rng(5), Model::new(), rolling(usize::MAX));
    for _ in 0..40 {
        model.mine(&mut rng, 8, &keep, None);
        assert_eq!(model.state.coins.len(), model.unspent.len());
    }
}

#[test]
fn watched_scripts_outlive_the_window() {
    let (mut rng, mut model, mut keep) = (Rng(3), Model::new(), rolling(20));
    let payout = script(u32::MAX);
    keep.watch.insert(payout.clone());
    model.mine(&mut rng, 0, &keep, Some(payout.clone()));
    let coin = model.unspent.last().unwrap().prevout;
    model.frozen = Some(coin);
    for _ in 0..30 {
        model.mine(&mut rng, 6, &keep, None);
        assert!(model.state.coins.iter().any(|l| l.prevout == coin));
    }
    // Every other coin is recent, so the payout only survived because it is watched.
    assert!(
        model
            .state
            .coins
            .iter()
            .all(|l| l.prevout == coin || l.header_code >> 1 > 20)
    );
}

#[test]
fn a_forged_proof_never_advances() {
    let (mut rng, mut model, keep) = (Rng(9), Model::new(), rolling(30));
    for _ in 0..10 {
        model.mine(&mut rng, 5, &keep, None);
    }
    let coin = &model.unspent[0];
    let hash = coin._get_leaf_hashes();
    let mut proof = model.forest.prove(&[node_hash(&hash)]).unwrap();
    let block = Block {
        header: Header {
            version: Version::TWO,
            prev_blockhash: model.state.tip,
            merkle_root: TxMerkleNode::all_zeros(),
            time: 0,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: 0,
        },
        txdata: vec![
            tx(vec![OutPoint::null()], vec![script(1)]),
            tx(vec![coin.prevout], vec![script(2)]),
        ],
    };
    assert!(
        model
            .state
            .advance(&block, &proof, &[hash], &keep)
            .is_some()
    );
    proof.hashes[0] = BitcoinNodeHash::Some([1; 32]);
    assert!(
        model
            .state
            .advance(&block, &proof, &[hash], &keep)
            .is_none()
    );
}
