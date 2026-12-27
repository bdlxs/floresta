// SPDX-License-Identifier: MIT OR Apache-2.0

//! The unspent coins created by the last validated blocks.
//!
//! A mined block travels without Utreexo proofs. To put a transaction in a template, we only
//! have to know that its coins exist and are unspent. This is certain for a coin created by a
//! block we validated, as long as no later validated block spent it. Older coins are unknown,
//! and the transactions that need them are left out.
//!
//! With a [`CoinBase`], older coins are known too: it holds every coin that was unspent at some
//! buried block, and the window covers all the blocks since. The node then validates blocks
//! without any Utreexo proof. A reorg only ever touches the window.
//!
//! The blocks of the window are kept on disk. They are the only state: their hash must be in
//! the validated chain and commit to their content, so a damaged file can't add a coin.
pub(super) mod base;

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::thread::JoinHandle;
use std::time::Instant;

use bitcoin::Amount;
use bitcoin::Block;
use bitcoin::BlockHash;
use bitcoin::Network;
use bitcoin::OutPoint;
use bitcoin::ScriptBuf;
use bitcoin::Transaction;
use bitcoin::TxOut;
use bitcoin::consensus::deserialize;
use bitcoin::consensus::serialize;
use floresta_chain::ChainBackend;
use floresta_chain::UtxoData;
use floresta_chain::pruned_utreexo::consensus::Consensus;

use self::base::CoinBase;

/// Whether peers should send us transactions, see [`RecentCoins::open`].
pub(crate) fn enabled() -> bool {
    let set = |name| std::env::var(name).is_ok_and(|v| !v.is_empty() && v != "0");
    set("FLORESTA_RECENT_BLOCKS") || set("FLORESTA_COIN_SNAPSHOT")
}

/// One day of blocks costs about 250 MB on disk and 200 to 300 MB of memory.
const MAX_WINDOW: usize = 1_008;

/// The window when there is a coin base and no other choice.
const DEFAULT_WINDOW: u32 = 144;

pub(super) struct Coin {
    value: u64,
    /// Twice the creation height, plus one for a coinbase.
    code: u32,
    script: Box<[u8]>,
}

impl Coin {
    fn new(output: &TxOut, height: u32, coinbase: bool) -> Self {
        Self {
            value: output.value.to_sat(),
            code: height * 2 + u32::from(coinbase),
            script: output.script_pubkey.as_bytes().into(),
        }
    }

    fn height(&self) -> u32 {
        self.code >> 1
    }
}

pub(crate) struct RecentCoins {
    dir: PathBuf,
    window: u32,
    /// The last block applied, or `None` until a block is.
    tip: Option<(u32, BlockHash)>,
    /// The oldest block applied without a gap up to the tip.
    first: u32,
    coins: HashMap<OutPoint, Coin>,
    /// Every coin at the block before the window, if we have them.
    base: Option<CoinBase>,
    /// The coins created before the block that spent them, with its height. Only used to hide
    /// the coins of the base.
    spent: HashMap<OutPoint, u32>,
    /// The height at which rebuilding failed, to not try again until it changes.
    failed: Option<u32>,
    /// The coin base moving forward in the background, see `start_settling`.
    settling: Option<JoinHandle<base::Result<(u32, BlockHash)>>>,
    /// A block that spends a coin we don't have. We stay before it.
    pub refused: Option<BlockHash>,
}

fn path(dir: &Path, height: u32, hash: BlockHash) -> PathBuf {
    dir.join(format!("{height}-{hash}"))
}

/// Reads a saved block, unless it is damaged.
fn read(dir: &Path, height: u32, hash: BlockHash) -> Option<Block> {
    let block: Block = deserialize(&fs::read(path(dir, height, hash)).ok()?).ok()?;
    (block.block_hash() == hash && block.check_merkle_root()).then_some(block)
}

impl RecentCoins {
    /// Enabled by `FLORESTA_RECENT_BLOCKS`, the number of blocks to keep, or by a coin base.
    ///
    /// The first start with a base imports the snapshot `FLORESTA_COIN_SNAPSHOT`, taken at
    /// `FLORESTA_COIN_HEIGHT` and whose `hash_serialized_3` is `FLORESTA_COIN_HASH`.
    pub fn open(
        datadir: &Path,
        network: Network,
        chain: &impl ChainBackend,
    ) -> io::Result<Option<Self>> {
        let var = |name: &str| std::env::var(name).ok();
        let window = match var("FLORESTA_RECENT_BLOCKS").map(|v| v.parse::<usize>()) {
            None => None,
            Some(Ok(window)) if window <= MAX_WINDOW => Some(window as u32),
            Some(_) => {
                let e = format!("FLORESTA_RECENT_BLOCKS must be between 0 and {MAX_WINDOW}");
                return Err(io::Error::other(e));
            }
        };
        let dir = datadir.join("coins");
        let mut base = CoinBase::open(&dir).map_err(io::Error::other)?;
        if let (None, Some(snapshot)) = (&base, var("FLORESTA_COIN_SNAPSHOT")) {
            let height = var("FLORESTA_COIN_HEIGHT").and_then(|height| height.parse().ok());
            let (Some(height), Some(hash)) = (height, var("FLORESTA_COIN_HASH")) else {
                let e = "FLORESTA_COIN_HEIGHT and FLORESTA_COIN_HASH must describe the snapshot";
                return Err(io::Error::other(e));
            };
            let import = CoinBase::import(&dir, snapshot.as_ref(), network, height, &hash);
            base = Some(import.map_err(io::Error::other)?);
        }
        let window = match (window, &base) {
            (Some(0) | None, None) => return Ok(None),
            // Without its window, a base would be stuck at its first block
            (Some(0) | None, Some(_)) => DEFAULT_WINDOW,
            (Some(window), _) => window,
        };
        let new = Self::with_window(datadir, chain, window, base);
        if new.base.is_some() && var("FLORESTA_COIN_CHECK").is_some_and(|v| v == "1") {
            new.log_set_hash();
        }
        Ok(Some(new))
    }

    pub(super) fn with_window(
        datadir: &Path,
        chain: &impl ChainBackend,
        window: u32,
        base: Option<CoinBase>,
    ) -> Self {
        let mut new = Self {
            dir: datadir.join("recent_blocks"),
            window,
            tip: None,
            first: 0,
            coins: HashMap::new(),
            base,
            spent: HashMap::new(),
            failed: None,
            settling: None,
            refused: None,
        };
        new.rebuild(chain);
        new
    }

    /// The block of the coin base, where validation must start.
    pub fn base_tip(&self) -> Option<(u32, BlockHash)> {
        self.base.as_ref().map(CoinBase::tip)
    }

    /// Logs the hash of all the coins at the tip, to compare it with `gettxoutsetinfo` of Core.
    fn log_set_hash(&self) {
        let (Some(base), Some((height, block))) = (&self.base, self.tip) else {
            return;
        };
        match base.set_hash(self.coins.iter(), |p| self.spent.contains_key(p)) {
            Ok((hash, count)) => {
                tracing::info!("Coin set at {height} {block}: {count} coins, hash {hash}")
            }
            Err(e) => tracing::error!("Can't hash the coins: {e}"),
        }
    }

    fn path(&self, height: u32, hash: BlockHash) -> PathBuf {
        path(&self.dir, height, hash)
    }

    /// Saves a block about to be connected, so that a restart never finds a validated block
    /// missing from the window.
    pub fn stage(&self, block: &Block, height: u32) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let path = self.path(height, block.block_hash());
        let partial = path.with_extension("tmp");
        fs::write(&partial, serialize(block))?;
        fs::rename(partial, path)
    }

    /// Applies a block that the chain has just validated.
    pub fn connect(&mut self, chain: &impl ChainBackend, block: &Block, height: u32) {
        let parent = height
            .checked_sub(1)
            .map(|h| (h, block.header.prev_blockhash));
        if self.tip.is_some() && self.tip == parent {
            self.apply(block, height);
            self.expire(chain);
        } else {
            // First block of the window, or the previous ones were replaced
            self.rebuild(chain);
        }
    }

    /// Makes sure that the coins follow the validated chain, before validating the next block.
    pub fn prepare(&mut self, chain: &impl ChainBackend) -> bool {
        if self.matches(chain) {
            return true;
        }
        if self.failed.is_none() || self.failed != chain.get_validation_index().ok() {
            self.rebuild(chain);
        }
        self.matches(chain)
    }

    fn clear(&mut self) {
        self.coins.clear();
        self.spent.clear();
        self.tip = None;
    }

    /// Starts again from the saved blocks that are still in the validated chain.
    fn rebuild(&mut self, chain: &impl ChainBackend) {
        self.clear();
        let Ok(best) = chain.get_validation_index() else {
            return;
        };
        self.failed = Some(best);
        let first = match self.base_tip() {
            Some((height, hash)) => {
                // Not synced up to the base yet
                if best < height {
                    return;
                }
                if chain.get_block_hash(height).ok() != Some(hash) {
                    tracing::error!("The coin base at {height} {hash} isn't in the chain");
                    return;
                }
                self.tip = Some((height, hash));
                self.first = height + 1;
                height + 1
            }
            None => {
                let oldest = best.saturating_sub(self.window - 1).max(1);
                let known = |height: &u32| {
                    chain
                        .get_block_hash(*height)
                        .is_ok_and(|hash| self.path(*height, hash).exists())
                };
                // A coin may have been spent in a missing block, so older blocks are useless
                let first = (oldest..=best).rev().take_while(known).last();
                let Some(first) = first else { return };
                first
            }
        };
        for height in first..=best {
            match self.load(chain, height) {
                Some(block) => {
                    if self.tip.is_none() {
                        self.first = height;
                    }
                    self.apply(&block, height);
                }
                None if self.base.is_some() => {
                    tracing::error!("Block {height} is missing or damaged, import the coins again");
                    self.clear();
                    return;
                }
                None => {
                    tracing::warn!("Ignoring the damaged recent block {height}");
                    self.clear();
                }
            }
        }
        self.failed = None;
        self.expire(chain);
        if let Some((height, _)) = self.tip {
            let (first, coins) = (self.first, self.coins.len());
            tracing::info!("Recent coins ready: blocks {first} to {height}, {coins} coins");
        }
    }

    /// The transactions of our last blocks that a reorg took out of the chain, oldest first.
    pub fn disconnected(&self, chain: &impl ChainBackend) -> Vec<Transaction> {
        let mut blocks = Vec::new();
        let mut next = self.tip;
        while let Some((height, hash)) = next {
            if chain.get_block_hash(height).ok() == Some(hash) {
                break;
            }
            let Some(block) = self.read(height, hash) else {
                break;
            };
            next = (height.checked_sub(1)).map(|h| (h, block.header.prev_blockhash));
            blocks.push(block);
        }
        let txs = blocks.into_iter().rev().flat_map(|block| block.txdata);
        txs.filter(|tx| !tx.is_coinbase()).collect()
    }

    fn load(&self, chain: &impl ChainBackend, height: u32) -> Option<Block> {
        self.read(height, chain.get_block_hash(height).ok()?)
    }

    fn read(&self, height: u32, hash: BlockHash) -> Option<Block> {
        read(&self.dir, height, hash)
    }

    fn apply(&mut self, block: &Block, height: u32) {
        for tx in &block.txdata {
            for input in tx.input.iter().filter(|_| !tx.is_coinbase()) {
                let p = input.previous_output;
                let recent = self.coins.remove(&p);
                if self.base.is_some() && recent.is_none_or(|coin| coin.height() != height) {
                    self.spent.insert(p, height);
                }
            }
            let txid = tx.compute_txid();
            for (vout, output) in tx.output.iter().enumerate() {
                if !Consensus::is_unspendable(&output.script_pubkey) {
                    let coin = Coin::new(output, height, tx.is_coinbase());
                    self.coins.insert(OutPoint::new(txid, vout as u32), coin);
                }
            }
        }
        self.tip = Some((height, block.block_hash()));
    }

    /// Forgets the blocks that left the window, and those of abandoned branches.
    fn expire(&mut self, chain: &impl ChainBackend) {
        let Some((height, _)) = self.tip else { return };
        let mut oldest = (height + 1).saturating_sub(self.window);
        if let Some((saved, _)) = self.base_tip() {
            // Writing a few blocks at once skips the coins that live less than that. Writing more
            // saves little, as coins are spread over the whole file
            if oldest > saved + (self.window / 4).max(1) {
                self.finish_settling();
                if self.settling.is_none() && self.base_tip().is_some_and(|tip| tip.0 == saved) {
                    if let Err(e) = self.start_settling(chain, oldest - 1) {
                        tracing::error!("Can't update the coin base: {e}");
                    }
                }
            }
            oldest = self.base_tip().map_or(0, |(saved, _)| saved + 1);
            if oldest == self.first {
                return;
            }
            self.first = oldest;
        } else if oldest > self.first + self.window / 16 {
            // Scanning every coin is slow, so let a few extra blocks pile up
            self.coins.retain(|_, coin| coin.height() >= oldest);
            self.first = oldest;
        }
        let Ok(files) = fs::read_dir(&self.dir) else {
            return;
        };
        for file in files.flatten() {
            let name = file.file_name();
            let saved = name.to_str().and_then(|name| name.split_once('-'));
            // Only touch our own files
            let saved = saved.and_then(|(height, _)| height.parse::<u32>().ok());
            if saved.is_some_and(|saved| saved < oldest) {
                let _ = fs::remove_file(file.path());
            }
        }
    }

    /// Moves the coin base forward to `last`, the last block that left the window.
    ///
    /// This takes minutes on a slow disk, so it runs in its own thread. Until it is done, the
    /// window keeps the blocks concerned and the base is read at its previous block.
    fn start_settling(&mut self, chain: &impl ChainBackend, last: u32) -> base::Result<()> {
        let Some(base) = &self.base else {
            return Ok(());
        };
        let (db, tip) = base.writer();
        let blocks = (tip.0 + 1..=last)
            .map(|height| Some((height, chain.get_block_hash(height).ok()?)))
            .collect::<Option<Vec<_>>>()
            .ok_or("unknown block")?;
        // After a crash, the chain must not restart behind the base
        chain.flush()?;
        let dir = self.dir.clone();
        let work = move || {
            let start = Instant::now();
            // One at a time: many decoded blocks take a lot of memory
            let blocks = (blocks.into_iter())
                .map(|(height, hash)| read(&dir, height, hash).ok_or("missing block".into()));
            let tip = base::advance(&db, tip, blocks)?;
            tracing::info!(
                "Coin base moved to block {} in {:?}",
                tip.0,
                start.elapsed()
            );
            Ok(tip)
        };
        let thread = std::thread::Builder::new().name("coin-base".into());
        self.settling = Some(thread.spawn(work)?);
        Ok(())
    }

    /// Whether new blocks must wait for the disk, or the memory would grow forever. This only
    /// happens when catching up. The node still answers in the meantime.
    pub fn lagging(&mut self) -> bool {
        self.finish_settling();
        let (Some((height, _)), Some((saved, _))) = (self.tip, self.base_tip()) else {
            return false;
        };
        self.settling.is_some() && height > saved + 2 * self.window
    }

    /// Uses the new coin base if it is ready.
    pub fn finish_settling(&mut self) {
        let ready = (self.settling.as_ref()).is_some_and(|thread| thread.is_finished());
        let Some(thread) = self.settling.take_if(|_| ready) else {
            return;
        };
        let result = match thread.join() {
            Ok(result) => result,
            Err(_) => Err("the thread panicked".into()),
        };
        let done = result.and_then(|tip| {
            if let Some(base) = &mut self.base {
                base.reload(tip)?;
            }
            Ok(tip.0)
        });
        match done {
            Ok(last) => {
                self.coins.retain(|_, coin| coin.height() > last);
                self.spent.retain(|_, height| *height > last);
            }
            Err(e) => tracing::error!("Can't update the coin base: {e}"),
        }
    }

    /// Whether every coin is up to date with the validated chain.
    pub fn matches(&self, chain: &impl ChainBackend) -> bool {
        self.tip.is_some_and(|(height, hash)| {
            chain.get_validation_index().ok() == Some(height)
                && chain.get_block_hash(height).ok() == Some(hash)
        })
    }

    pub fn get(&self, chain: &impl ChainBackend, outpoint: &OutPoint) -> Option<UtxoData> {
        let old;
        let coin = match (self.coins.get(outpoint), &self.base) {
            (Some(coin), _) => coin,
            (None, Some(base)) if !self.spent.contains_key(outpoint) => {
                old = base
                    .get(outpoint)
                    .inspect_err(|e| tracing::error!("Can't read the coin base: {e}"));
                old.as_ref().ok()?.as_ref()?
            }
            _ => return None,
        };
        let creation_height = coin.height();
        Some(UtxoData {
            txout: TxOut {
                value: Amount::from_sat(coin.value),
                script_pubkey: ScriptBuf::from_bytes(coin.script.to_vec()),
            },
            is_coinbase: coin.code & 1 != 0,
            creation_height,
            creation_time: chain
                .get_mtp_by_height(creation_height.checked_sub(1)?)
                .ok()?,
        })
    }

    /// The coins that a block spends, except those it creates itself.
    pub fn inputs(
        &self,
        chain: &impl ChainBackend,
        block: &Block,
    ) -> Result<HashMap<OutPoint, UtxoData>, OutPoint> {
        let mut created = HashSet::new();
        let mut inputs = HashMap::new();
        for tx in &block.txdata {
            for input in tx.input.iter().filter(|_| !tx.is_coinbase()) {
                let p = input.previous_output;
                if !created.contains(&p.txid) {
                    inputs.insert(p, self.get(chain, &p).ok_or(p)?);
                }
            }
            created.insert(tx.compute_txid());
        }
        Ok(inputs)
    }

    pub fn tip(&self) -> Option<(u32, BlockHash)> {
        self.tip
    }

    pub fn window(&self) -> u32 {
        self.window
    }

    /// The oldest block of the window and the number of coins.
    pub fn stats(&self) -> (u32, usize) {
        (self.first, self.coins.len())
    }
}
