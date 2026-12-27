// SPDX-License-Identifier: MIT OR Apache-2.0

use std::time::Instant;

use bitcoin::Block;
use bitcoin::p2p::ServiceFlags;
use floresta_chain::ChainBackend;
use tokio::sync::oneshot;
use tracing::debug;
use tracing::info;
use tracing::warn;

use super::NodeRequest;
use super::UtreexoNode;
use crate::block_proof::Bitmap;
use crate::node::WitnessMode;
use crate::node::running_ctx::RunningNode;
use crate::node_context::NodeContext;
use crate::node_handle::NodeHandle;
use crate::node_handle::NodeResponse;
use crate::node_handle::UserRequest;
use crate::p2p_wire::error::WireError;

impl<T, Chain> UtreexoNode<Chain, T>
where
    T: 'static + Default + NodeContext,
    Chain: ChainBackend + 'static,
    WireError: From<Chain::Error>,
{
    /// Returns a handle to the node interface that we can use to request data from our
    /// node. This struct is thread safe, so we can use it from multiple threads and have
    /// multiple handles. It also doesn't require a mutable reference to the node, or any
    /// synchronization mechanism.
    pub fn get_handle(&self) -> NodeHandle {
        let mut handle = NodeHandle::new(self.common.node_tx.clone());
        handle.revision = self.common.revision.clone();
        handle
    }

    /// Handles getpeerinfo requests, returning a list of all connected peers and some useful
    /// information about it.
    fn handle_get_peer_info(&self, responder: oneshot::Sender<NodeResponse>) {
        let mut peers = Vec::new();
        for peer in self.peer_ids.iter() {
            peers.push(self.get_peer_info(peer));
        }

        let peers = peers.into_iter().flatten().collect();
        // TODO(#1449): replace with `try_and_debug!` once floresta-common is bumped
        if let Err(error) = responder.send(NodeResponse::GetPeerInfo(peers)) {
            debug!(
                "{}: {} - GetPeerInfo responder dropped before reply: {:?}",
                line!(),
                file!(),
                error
            );
        }
    }

    /// Actually perform the user request
    ///
    /// These are requests made by some consumer of `floresta-wire` using the [`NodeHandle`], and may
    /// be a mempool transaction, a block, or a connection request.
    pub(crate) async fn perform_user_request(
        &mut self,
        user_req: UserRequest,
        responder: oneshot::Sender<NodeResponse>,
    ) {
        if self.inflight.len() >= RunningNode::MAX_INFLIGHT_REQUESTS {
            return;
        }

        debug!("Performing user request {user_req:?}");

        let req = match user_req {
            UserRequest::Config => {
                let config = self.common.config.clone();
                let _ = responder.send(NodeResponse::Config(config));

                return;
            }

            UserRequest::Ping => {
                self.broadcast_to_peers(NodeRequest::Ping);
                // TODO(#1449): replace with `try_and_debug!` once floresta-common is bumped
                if let Err(error) = responder.send(NodeResponse::Ping(true)) {
                    debug!(
                        "{}: {} - Ping responder dropped before reply: {:?}",
                        line!(),
                        file!(),
                        error
                    );
                }
                return;
            }

            UserRequest::Block(block_hash) => {
                NodeRequest::GetBlock(vec![block_hash], WitnessMode::Full)
            }

            UserRequest::UtreexoProof(block_hash) => {
                NodeRequest::GetBlockProof((block_hash, Bitmap::default(), Bitmap::default()))
            }

            UserRequest::MempoolTransaction(txid) => NodeRequest::MempoolTransaction(txid),

            UserRequest::GetPeerInfo => {
                self.handle_get_peer_info(responder);
                return;
            }

            UserRequest::ProofStatus => {
                let status = self.common.history.status(&self.common.chain);
                let _ = responder.send(NodeResponse::ProofStatus(status));
                return;
            }

            UserRequest::TxPoolStatus => {
                let common = &self.common;
                let status = common.recent.as_ref().map(|recent| {
                    let (first, coins) = recent.stats();
                    let pool = &common.tx_pool;
                    crate::p2p_wire::node_handle::TxPoolStatus {
                        ready: recent.matches(&common.chain),
                        first_block: first,
                        last_block: recent.tip().map_or(0, |tip| tip.0),
                        coins,
                        transactions: pool.len(),
                        bytes: pool.bytes(),
                        accepted: pool.counters.accepted,
                        replaced: pool.counters.replaced,
                        unknown_coin: pool.counters.unknown_coin,
                        invalid: pool.counters.invalid,
                        conflict: pool.counters.conflict,
                    }
                });
                let _ = responder.send(NodeResponse::TxPoolStatus(status));
                return;
            }

            UserRequest::MiningTransactions(parent) => {
                if let Some(recent) = &self.common.recent {
                    let common = &self.common;
                    let picked = common.tx_pool.select(&common.chain, recent, parent);
                    let _ = responder
                        .send(NodeResponse::MiningTransactions(picked.unwrap_or_default()));
                    return;
                }
                let pool = {
                    let mempool = self.mempool.lock().await;
                    mempool
                        .list_mempool()
                        .into_iter()
                        .filter_map(|id| mempool.get_from_mempool(id))
                        .cloned()
                        .collect()
                };
                let package = self
                    .common
                    .history
                    .select(&self.chain, parent, pool, true)
                    .unwrap_or_default();
                let _ = responder.send(NodeResponse::MiningTransactions(package));
                return;
            }
            UserRequest::SubmitBlock(block) if self.common.recent.is_some() => {
                let result = self.publish_block(block.0.clone());
                let _ = responder.send(NodeResponse::Submitted(result));
                return;
            }
            UserRequest::SubmitBlock(block) => {
                let result = super::mining::append(
                    &self.common.chain,
                    block.0.clone(),
                    &mut self.common.history,
                );
                if result.is_ok() {
                    let mut pool = self.common.mempool.lock().await;
                    let mut candidates = std::mem::take(&mut self.common.history.disconnected);
                    pool.consume_block(&block.0);
                    if !candidates.is_empty() || !pool.list_mempool().is_empty() {
                        candidates.extend(
                            pool.list_mempool()
                                .into_iter()
                                .filter_map(|id| pool.get_from_mempool(id).cloned()),
                        );
                        let selected = self.common.history.select(
                            &self.common.chain,
                            block.0.block_hash(),
                            candidates,
                            false,
                        );
                        if let Some(selected) = selected {
                            pool.clear_for_reorg();
                            for (tx, _) in selected {
                                let _ = pool.accept_to_mempool(tx);
                            }
                        }
                    }
                    drop(pool);
                    for peer in self.common.peers.values_mut() {
                        if peer.state == super::PeerStatus::Ready && peer.kind.is_long_lived() {
                            peer.announce(block.0.clone());
                        }
                    }
                }
                let _ = responder.send(NodeResponse::Submitted(result));
                return;
            }
            UserRequest::ListMempool => {
                let ids = self.mempool.lock().await.list_mempool();
                let _ = responder.send(NodeResponse::ListMempool(ids));
                return;
            }

            UserRequest::GetConnectionCount => {
                let count = self.connected_peers();
                // TODO(#1449): replace with `try_and_debug!` once floresta-common is bumped
                if let Err(error) = responder.send(NodeResponse::GetConnectionCount(count)) {
                    debug!(
                        "{}: {} - GetConnectionCount responder dropped before reply: {:?}",
                        line!(),
                        file!(),
                        error
                    );
                }
                return;
            }

            UserRequest::Add((addr, v2transport)) => {
                let node_response = match self.handle_addnode_add_peer(addr.clone(), v2transport) {
                    Ok(_) => {
                        info!("Added peer {addr}");
                        NodeResponse::Add(true)
                    }
                    Err(err) => {
                        warn!("{err:?}");
                        NodeResponse::Add(false)
                    }
                };

                let _ = responder.send(node_response);
                return;
            }

            UserRequest::Remove(addr) => {
                let node_response = match self.handle_addnode_remove_peer(addr.clone()) {
                    Ok(_) => {
                        info!("Removed peer {addr}");
                        NodeResponse::Remove(true)
                    }
                    Err(err) => {
                        warn!("{err:?}");
                        NodeResponse::Remove(false)
                    }
                };

                let _ = responder.send(node_response);
                return;
            }

            UserRequest::Onetry((addr, v2transport)) => {
                let node_response = match self.handle_addnode_onetry_peer(addr.clone(), v2transport)
                {
                    Ok(_) => {
                        info!("Connected to peer {addr}");
                        NodeResponse::Onetry(true)
                    }
                    Err(err) => {
                        warn!("{err:?}");
                        NodeResponse::Onetry(false)
                    }
                };

                let _ = responder.send(node_response);
                return;
            }

            UserRequest::Disconnect(addr) => {
                let node_response = match self.handle_disconnect_peer(addr.clone()) {
                    Ok(_) => {
                        info!("Disconnected from peer {addr}");
                        NodeResponse::Disconnect(true)
                    }
                    Err(err) => {
                        warn!("Failed to disconnect from peer {addr}: {err:?}");
                        NodeResponse::Disconnect(false)
                    }
                };

                let _ = responder.send(node_response);
                return;
            }

            UserRequest::GetAddrManInfo => {
                let info = self.address_man.get_connection_stats();
                // TODO(#1449): replace with `try_and_debug!` once floresta-common is bumped
                if let Err(error) = responder.send(NodeResponse::GetAddrManInfo(info)) {
                    debug!(
                        "{}: {} - GetAddrManInfo responder dropped before reply: {:?}",
                        line!(),
                        file!(),
                        error
                    );
                }
                return;
            }

            UserRequest::SendTransaction(transaction) => {
                let txid = transaction.compute_txid();
                {
                    let common = &mut self.common;
                    if let Some(coins) = &common.recent {
                        let _ = (common.tx_pool).accept(&common.chain, coins, transaction.clone());
                    }
                }
                let mut mempool = self.mempool.lock().await;

                if let Err(e) = mempool.accept_to_mempool(transaction) {
                    warn!("Could not broadcast transaction {txid} due to {e}");
                    let _ = responder.send(NodeResponse::TransactionBroadcastResult(Err(e)));
                    return;
                }

                drop(mempool);

                self.common
                    .revision
                    .fetch_add(1, std::sync::atomic::Ordering::Release);
                // Announce the transaction to our peers, broadcast from mempool if requested
                self.broadcast_to_peers(NodeRequest::BroadcastTransaction(txid));
                let _ = responder.send(NodeResponse::TransactionBroadcastResult(Ok(txid)));
                return;
            }

            UserRequest::GetCFilterHeaders {
                start_height,
                stop_hash,
            } => {
                let req = NodeRequest::GetCFHeaders {
                    start_height,
                    stop_hash,
                };

                let peer = self.send_to_fast_peer(req, ServiceFlags::COMPACT_FILTERS);
                if let Ok(peer) = peer {
                    self.inflight_user_requests
                        .insert(user_req, (peer, Instant::now(), responder));
                }

                return;
            }
        };

        let peer = self.send_to_fast_peer(req, ServiceFlags::NONE);
        if let Ok(peer) = peer {
            self.inflight_user_requests
                .insert(user_req, (peer, Instant::now(), responder));
        }
    }

    /// Check if this block request is made by a user through the user interface and answer it
    /// back to the user if so.
    ///
    /// This function will return the given block if it isn't a user request. This is to avoid cloning
    /// the block.
    pub(crate) fn check_is_user_block_and_reply(
        &mut self,
        block: Block,
    ) -> Result<Option<Block>, WireError> {
        // If this block is a request made through the user interface, send it back to the
        // user.
        if let Some(request) = self
            .inflight_user_requests
            .remove(&UserRequest::Block(block.block_hash()))
        {
            debug!("answering user request for block {}", block.block_hash());
            request
                .2
                .send(NodeResponse::Block(Some(block)))
                .map_err(|_| WireError::ResponseSendError)?;

            return Ok(None);
        }

        Ok(Some(block))
    }
}
