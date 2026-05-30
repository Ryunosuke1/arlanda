//! Orchestration layer for the Arlanda DeFi solver.
//!
//! The Engine coordinates pool discovery, state refreshing, and the optimization process.
//! 
//! # RPC Transport and Failover
//!
//! The Engine accepts any provider implementing `alloy::providers::Provider`.
//! For production use with endpoint failover:
//!
//! ```ignore
//! use alloy::providers::ProviderBuilder;
//! 
//! let endpoints = vec![
//!     "https://eth-mainnet.alchemyapi.io/v2/KEY1".parse().unwrap(),
//!     "https://eth-mainnet.g.alchemy.com/v2/KEY2".parse().unwrap(),
//! ];
//! 
//! let provider = ProviderBuilder::new()
//!     .with_retry_provider(endpoints)
//!     .build();
//! 
//! let engine = Engine::new(provider);
//! ```
//!
//! Alternatively, use a custom transport layer wrapper that implements round-robin
//! or weighted endpoint selection for resilience.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use alloy::primitives::{Address, U256, B256};
use alloy::providers::Provider;
use alloy::rpc::types::Filter;
use alloy::sol;
use alloy::sol_types::SolEvent;
use crate::errors::ArlandaError;
use crate::enumerator::PoolEnumerator;
use crate::solver::TradeInstruction;
use crate::tx_decomposer;
use crate::pool::{AnyPool, DexType};
use crate::discovery::{AnyDiscovery, DiscoveryConfig};

sol! {
    /// UniswapV2 `Sync` — emitted on every reserve change; carries the NEW reserves.
    /// Event name must match exactly so the generated topic0 hash is correct.
    event Sync(uint112 reserve0, uint112 reserve1);
    /// UniswapV3 `Swap` — carries the new sqrtPriceX96, liquidity and tick.
    event Swap(
        address indexed sender,
        address indexed recipient,
        int256 amount0,
        int256 amount1,
        uint160 sqrtPriceX96,
        uint128 liquidity,
        int24 tick
    );
}

/// Supported blockchain networks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chain {
    Ethereum,
    Arbitrum,
    Optimism,
    Base,
    Polygon,
    Sepolia,
    /// Kaia mainnet (formerly Klaytn; chain id 8217).
    Kaia,
    /// Kaia Kairos testnet (formerly Baobab; chain id 1001).
    KaiaKairos,
    /// Kava EVM mainnet (chain id 2222).
    Kava,
    /// Kava EVM testnet (chain id 2221).
    KavaTestnet,
    /// Tempo mainnet (Stripe/Paradigm payments L1; chain id 4217).
    Tempo,
    /// Tempo Moderato testnet (chain id 42431).
    TempoTestnet,
}

/// Results of a successful route optimization.
#[derive(Debug, Clone)]
pub struct RouteReport {
    /// The instructions to execute, grouped by atomic cycle. Used by the
    /// cycle-by-cycle execution path (each cycle is a self-balancing loop).
    pub instructions: Vec<Vec<TradeInstruction>>,
    /// The raw per-pool δ instructions from MPO (`extract_arbitrage`), BEFORE
    /// cycle decomposition. Used by the MPO-direct execution path where all
    /// trades run in one atomic unlock() session — orphan trades that don't
    /// fit into any profit_token cycle are preserved here.
    pub raw_mpo_instructions: Vec<TradeInstruction>,
    /// The token in which profit is denominated.
    pub profit_token: Address,
    /// The estimated net profit (amount out - amount in across the entire route).
    pub estimated_net_profit: U256,
    /// DEX type + fee_bps lookup by pool_id (for calldata encoding).
    pub pool_info: HashMap<Address, (DexType, u32)>,
    /// Full pool snapshots — needed for accurate on-chain quote refinement
    /// (V3 QuoterV2 calls, V2 router getAmountsOut) before MPO DAG execution.
    pub pools: Vec<AnyPool>,
}

/// Apply a single Sync/Swap log to the matching pool in `pools`, using the
/// prebuilt `idx` (pool_id → index). Returns true if a pool was updated.
/// Shared by the polling (`refresh_via_logs`) and WS-streaming paths.
fn apply_log_to_pools(
    pools: &mut [AnyPool],
    idx: &HashMap<Address, usize>,
    log: &alloy::rpc::types::Log,
) -> bool {
    let Some(&i) = idx.get(&log.address()) else { return false };
    let Some(topic0) = log.topic0() else { return false };

    if *topic0 == Sync::SIGNATURE_HASH {
        if let AnyPool::UniswapV2(v2) = &mut pools[i] {
            if let Ok(decoded) = Sync::decode_log_data(log.data()) {
                v2.reserve0 = U256::from(decoded.reserve0);
                v2.reserve1 = U256::from(decoded.reserve1);
                v2.stale = false;
                return true;
            }
        }
    } else if *topic0 == Swap::SIGNATURE_HASH {
        if let AnyPool::UniswapV3(v3) = &mut pools[i] {
            if let Ok(decoded) = Swap::decode_log_data(log.data()) {
                v3.sqrt_price_x96 = U256::from(decoded.sqrtPriceX96);
                v3.liquidity = decoded.liquidity;
                v3.tick = decoded.tick.as_i32();
                v3.stale = false;
                return true;
            }
        }
    }
    false
}

/// Mutable state for the incremental (`find_best_route_async`) path.
#[derive(Default)]
struct IncrementalState {
    /// Cached discovery + BFS topology, with reserves kept up to date by
    /// incremental log application (Sync/Swap events) across calls.
    topology: Option<Vec<AnyPool>>,
    /// Last block scanned for Sync/Swap logs. `None` → do a full refresh next.
    last_block: Option<u64>,
    /// True when a WebSocket subscription is keeping `topology` fresh in real
    /// time — `find_best_route_async` then skips its own polling refresh.
    ws_active: bool,
}

/// How `route_from_topology` should obtain fresh pool reserves.
#[derive(Clone, Copy, PartialEq)]
enum RefreshMode {
    /// Full per-pool RPC refresh (cold path / first call).
    Full,
    /// Pools were already refreshed by the caller (incremental log path).
    Skip,
}

/// The main execution engine that orchestrates the discovery and optimization flow.
pub struct Engine<P: Provider + Clone + 'static> {
    pub enumerator: PoolEnumerator<P>,
    pub discovery_targets: Vec<AnyDiscovery>,
    incremental: tokio::sync::Mutex<IncrementalState>,
}

impl<P: Provider + Clone + 'static> Engine<P> {
    /// Create a new Engine with the provided JSON-RPC provider.
    pub fn new(provider: P) -> Self {
        Self {
            enumerator: PoolEnumerator::new(provider),
            discovery_targets: Vec::new(),
            incremental: tokio::sync::Mutex::new(IncrementalState::default()),
        }
    }

    /// Add a discovery target to the engine.
    pub fn add_discovery(&mut self, discovery: AnyDiscovery) {
        self.discovery_targets.push(discovery);
    }

    /// Orchestrates the end-to-end flow to find the best trade route.
    ///
    /// This is the primary (cold-start) method: full discovery + loop solver
    /// every call. For a stateful, warm-started variant see
    /// [`find_best_route_async`](Self::find_best_route_async).
    pub async fn find_best_route(
        &self,
        chain: Chain,
        profit_token: Address,
    ) -> Result<RouteReport, ArlandaError> {
        let topology = self.discover_topology(chain, profit_token).await;
        if topology.is_empty() {
            return Err(ArlandaError::NoArbitrageFound);
        }
        self.route_from_topology(topology, profit_token, RefreshMode::Full).await
    }

    /// Stateful route finder. Reuses cached pool topology (discovery runs only
    /// once) and applies incremental log refresh. Designed for the hot loop of a
    /// continuously-running bot. Oracle/warm-start removed; the loop solver is
    /// used on every call.
    pub async fn find_best_route_async(
        &self,
        chain: Chain,
        profit_token: Address,
    ) -> Result<RouteReport, ArlandaError> {
        // 1. Topology: discover once, then reuse.
        {
            let state = self.incremental.lock().await;
            if state.topology.is_none() {
                drop(state);
                let topo = self.discover_topology(chain, profit_token).await;
                self.incremental.lock().await.topology = Some(topo);
            }
        }
        // 2. Snapshot cached topology + last block + WS flag out of the lock.
        let (mut topology, last_block, ws_active) = {
            let state = self.incremental.lock().await;
            (state.topology.clone().unwrap_or_default(), state.last_block, state.ws_active)
        };
        if topology.is_empty() {
            return Err(ArlandaError::NoArbitrageFound);
        }

        // 3. Refresh:
        //    - WS active: a background subscription already keeps `topology`
        //      fresh, so the snapshot we took is current → no refresh here.
        //    - Else first call (no last_block): full per-pool refresh.
        //    - Else: incremental Sync/Swap log poll for the changed pools only.
        if !ws_active {
            let new_block = match last_block {
                None => {
                    self.enumerator.refresh_pools(&mut topology).await?;
                    self.enumerator
                        .provider
                        .get_block_number()
                        .await
                        .map_err(|e| ArlandaError::RpcError(format!("get_block_number: {}", e)))?
                }
                Some(b) => {
                    let (nb, _updated) = self.refresh_via_logs(&mut topology, b).await?;
                    nb
                }
            };
            // Store the freshly-refreshed topology + block back into the cache.
            let mut state = self.incremental.lock().await;
            state.topology = Some(topology.clone());
            state.last_block = Some(new_block);
        }

        // Pools are already refreshed → RefreshMode::Skip.
        self.route_from_topology(topology, profit_token, RefreshMode::Skip).await
    }

    /// Discovery + dedup + BFS reachability filter. Returns the unrefreshed
    /// pool set (reserves are stale; caller refreshes). Cacheable across calls
    /// because pool topology rarely changes.
    async fn discover_topology(&self, chain: Chain, profit_token: Address) -> Vec<AnyPool> {
        let provider = &self.enumerator.provider;
        let mut pools: Vec<AnyPool> = vec![];

        let discovery_config = DiscoveryConfig::unfiltered();
        for (i, discovery) in self.discovery_targets.iter().enumerate() {
            match discovery.discover(provider, chain, &discovery_config).await {
                Ok(discovered) => {
                    tracing::info!("discovery[{}] produced {} pools", i, discovered.len());
                    pools.extend(discovered);
                }
                Err(e) => {
                    tracing::warn!("discovery[{}] failed: {} — continuing", i, e);
                }
            }
        }
        tracing::info!("discovered pools: {}", pools.len());

        // Deduplicate: if same pool_id appears as both V2 and V3, keep V3.
        let mut seen: HashSet<Address> = HashSet::new();
        pools.retain(|p| {
            let id = p.metadata().id;
            let is_v2 = matches!(p, AnyPool::UniswapV2(_));
            if is_v2 && seen.contains(&id) {
                false
            } else {
                seen.insert(id);
                true
            }
        });
        if pools.is_empty() {
            return vec![];
        }

        // BFS reachability from profit_token.
        let mut adj_list: HashMap<Address, Vec<Address>> = HashMap::new();
        for pool in &pools {
            let meta = pool.metadata();
            adj_list.entry(meta.tokens[0]).or_default().push(meta.tokens[1]);
            adj_list.entry(meta.tokens[1]).or_default().push(meta.tokens[0]);
        }
        let mut reachable: HashSet<Address> = HashSet::new();
        let mut queue: VecDeque<Address> = VecDeque::new();
        reachable.insert(profit_token);
        queue.push_back(profit_token);
        while let Some(current) = queue.pop_front() {
            if let Some(neighbors) = adj_list.get(&current) {
                for &neighbor in neighbors {
                    if reachable.insert(neighbor) {
                        queue.push_back(neighbor);
                    }
                }
            }
        }
        pools.retain(|pool| {
            let meta = pool.metadata();
            reachable.contains(&meta.tokens[0]) && reachable.contains(&meta.tokens[1])
        });
        tracing::info!("pools after BFS filter: {} (reachable tokens: {})", pools.len(), reachable.len());
        pools
    }

    /// Incremental refresh via on-chain logs. Fetches `Sync`(V2) / `Swap`(V3)
    /// events in `(from_block, latest]` and applies the new state directly from
    /// the event payload — no per-pool RPC reads. Returns the latest block
    /// scanned and the number of pools actually updated.
    ///
    /// In production this would be fed by a WebSocket `eth_subscribe("logs")`
    /// stream; here we poll `eth_getLogs` for the block range, which works the
    /// same way over HTTP and against an anvil fork.
    async fn refresh_via_logs(
        &self,
        pools: &mut [AnyPool],
        from_block: u64,
    ) -> Result<(u64, usize), ArlandaError> {
        let provider = &self.enumerator.provider;
        let latest = provider
            .get_block_number()
            .await
            .map_err(|e| ArlandaError::RpcError(format!("get_block_number: {}", e)))?;
        if latest <= from_block {
            return Ok((latest, 0));
        }

        // pool_id → index for O(1) application.
        let mut idx: HashMap<Address, usize> = HashMap::with_capacity(pools.len());
        for (i, p) in pools.iter().enumerate() {
            idx.insert(p.metadata().id, i);
        }

        let sync_sig: B256 = Sync::SIGNATURE_HASH;
        let swap_sig: B256 = Swap::SIGNATURE_HASH;

        let filter = Filter::new()
            .from_block(from_block + 1)
            .to_block(latest)
            .event_signature(vec![sync_sig, swap_sig]);

        let logs = provider
            .get_logs(&filter)
            .await
            .map_err(|e| ArlandaError::RpcError(format!("get_logs: {}", e)))?;

        let mut updated = 0usize;
        for log in &logs {
            if apply_log_to_pools(pools, &idx, log) {
                updated += 1;
            }
        }

        tracing::info!(
            "refresh_via_logs: blocks ({}, {}] → {} logs, {} pools updated",
            from_block, latest, logs.len(), updated
        );
        Ok((latest, updated))
    }

    /// Spawn a **WebSocket** log subscription that keeps the cached topology
    /// fresh in real time (push, not poll). `ws_provider` must be a pubsub-capable
    /// provider (built with `ProviderBuilder::new().on_ws(WsConnect::new(url))`).
    ///
    /// While running, `find_best_route_async` skips its own log polling and reads
    /// the continuously-updated topology directly — the lowest-latency path.
    ///
    /// Discovers + does an initial full refresh first, then streams Sync/Swap
    /// events and applies each to the shared cache. The task aborts when the
    /// returned handle is dropped.
    pub async fn spawn_log_subscription<W>(
        self: Arc<Self>,
        ws_provider: W,
        chain: Chain,
        profit_token: Address,
    ) -> Result<tokio::task::JoinHandle<()>, ArlandaError>
    where
        // Fully-qualified `core::marker::Sync` — the bare `Sync` is shadowed by
        // the `Sync` event struct generated by the sol! macro above.
        W: Provider + Clone + Send + core::marker::Sync + 'static,
    {
        // Ensure topology exists + is fully refreshed before streaming deltas.
        {
            let need_init = { self.incremental.lock().await.topology.is_none() };
            if need_init {
                let mut topo = self.discover_topology(chain, profit_token).await;
                self.enumerator.refresh_pools(&mut topo).await?;
                let blk = self
                    .enumerator
                    .provider
                    .get_block_number()
                    .await
                    .map_err(|e| ArlandaError::RpcError(format!("get_block_number: {}", e)))?;
                let mut state = self.incremental.lock().await;
                state.topology = Some(topo);
                state.last_block = Some(blk);
            }
            self.incremental.lock().await.ws_active = true;
        }

        let filter = Filter::new()
            .event_signature(vec![Sync::SIGNATURE_HASH, Swap::SIGNATURE_HASH]);

        let sub = ws_provider
            .subscribe_logs(&filter)
            .await
            .map_err(|e| ArlandaError::RpcError(format!("subscribe_logs: {}", e)))?;

        let engine = self.clone();
        let task = tokio::spawn(async move {
            use futures::StreamExt;
            let mut stream = sub.into_stream();
            tracing::info!("WS log subscription active (Sync/Swap)");
            while let Some(log) = stream.next().await {
                let mut state = engine.incremental.lock().await;
                if let Some(topo) = state.topology.as_mut() {
                    // Rebuild idx lazily — pool set is stable, so cache could be
                    // hoisted, but per-log cost is negligible vs network latency.
                    let idx: HashMap<Address, usize> =
                        topo.iter().enumerate().map(|(i, p)| (p.metadata().id, i)).collect();
                    if apply_log_to_pools(topo, &idx, &log) {
                        if let Some(bn) = log.block_number {
                            state.last_block = Some(bn);
                        }
                        tracing::debug!("WS: applied log for pool {:?}", log.address());
                    }
                }
            }
            tracing::warn!("WS log subscription stream ended");
        });

        Ok(task)
    }

    /// Refresh the pool set, run the loop solver, validate cycles on-chain, build
    /// the RouteReport. This is the only routing path (MPO/LM removed).
    async fn route_from_topology(
        &self,
        mut pools: Vec<AnyPool>,
        profit_token: Address,
        refresh: RefreshMode,
    ) -> Result<RouteReport, ArlandaError> {
        let provider = &self.enumerator.provider;

        if refresh == RefreshMode::Full {
            self.enumerator.refresh_pools(&mut pools).await?;
        }
        let min_v3_liquidity: u128 = 1_000_000_000_000u128;
        pools.retain(|p| match p {
            AnyPool::UniswapV3(v3) => v3.liquidity >= min_v3_liquidity,
            AnyPool::UniswapV4(v4) => v4.liquidity > 0,
            _ => true,
        });
        tracing::info!("pools after liquidity filter: {}", pools.len());

        let sol = crate::loop_solver::LoopSolver::new(
            &pools, profit_token, crate::loop_solver::LoopSolverConfig::default(),
        ).solve();
        tracing::info!("loop solver produced {} candidate cycles", sol.cycles.len());

        // Validate every candidate cycle on-chain concurrently — we don't know
        // which will still be profitable on-chain, so simulate them all in
        // parallel and keep the ones that come back profitable.
        let pools_ref = &pools;
        let debug_cycles = std::env::var("DEBUG_CYCLES").is_ok();
        let mut final_cycles: Vec<Vec<TradeInstruction>> = Vec::new();
        let mut estimated_net_profit = U256::ZERO;
        for chunk in sol.cycles.chunks(8) {
            let results = futures::future::join_all(chunk.iter().map(|cycle| async move {
                let seed = cycle[0].amount_in;
                let r = tx_decomposer::optimize_cycle_size_onchain(
                    seed, cycle, pools_ref, provider,
                ).await;
                (cycle, seed, r)
            }))
            .await;
            for (cycle, seed, res) in results {
                if debug_cycles {
                    let path: Vec<String> = cycle.iter()
                        .map(|l| format!("{}", &format!("{:?}", l.pool_id)[..10]))
                        .collect();
                    tracing::info!(
                        "cand seed={} path={:?} -> {:?}",
                        seed, path, res.as_ref().map(|(i, o, _)| (i.to_string(), o.to_string()))
                    );
                }
                if let Some((best_in, best_out, legs)) = res {
                    estimated_net_profit = estimated_net_profit.saturating_add(best_out - best_in);
                    final_cycles.push(legs);
                }
            }
        }
        tracing::info!("on-chain validated {} profitable cycles", final_cycles.len());
        if final_cycles.is_empty() {
            return Err(ArlandaError::NoArbitrageFound);
        }

        let pool_info: HashMap<Address, (DexType, u32)> = pools.iter().map(|p| {
            let meta = p.metadata();
            let fee = if let AnyPool::UniswapV3(v3) = p { v3.fee_ppm } else { 0 };
            (meta.id, (meta.dex_type, fee))
        }).collect();

        Ok(RouteReport {
            instructions: final_cycles,
            raw_mpo_instructions: sol.raw_instructions,
            profit_token,
            estimated_net_profit,
            pool_info,
            pools,
        })
    }
}

// ---------------------------------------------------------------------------
// Background route updater
// ---------------------------------------------------------------------------

/// Cached snapshot of the latest route plus the time it was computed at.
#[derive(Debug, Clone)]
pub struct CachedRoute {
    pub report: RouteReport,
    pub computed_at: Instant,
    pub generation: u64,
}

/// Periodically recomputes `find_best_route` in a background task and
/// exposes the latest snapshot for immediate consumption.
///
/// Typical use: HFT-style bot that wants to consult "what's the best arb right
/// now?" cheaply, with the heavy work (pool refresh, solver, decomposer,
/// V3 Quoter filtering) happening off the critical path.
///
/// The background task aborts when this struct is dropped.
pub struct BackgroundRouteFinder {
    cache: Arc<RwLock<Option<CachedRoute>>>,
    task: tokio::task::JoinHandle<()>,
    generation: Arc<std::sync::atomic::AtomicU64>,
}

impl BackgroundRouteFinder {
    /// Spawn the background refresh loop. `interval` is the *minimum* delay
    /// between attempts — if a refresh takes longer, the next one starts
    /// immediately after.
    pub fn new<P>(
        engine: Engine<P>,
        chain: Chain,
        profit_token: Address,
        interval: Duration,
    ) -> Self
    where
        P: Provider + Clone + 'static,
    {
        let cache: Arc<RwLock<Option<CachedRoute>>> = Arc::new(RwLock::new(None));
        let cache_writer = cache.clone();
        let generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let gen_writer = generation.clone();

        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            // Don't burst-fire at startup if the first refresh outlasts the interval.
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let started = Instant::now();
                match engine.find_best_route_async(chain, profit_token).await {
                    Ok(report) => {
                        let g = gen_writer.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        let snapshot = CachedRoute {
                            report,
                            computed_at: started,
                            generation: g,
                        };
                        *cache_writer.write().await = Some(snapshot);
                        tracing::info!(
                            "background route updater: snapshot #{} ready in {:?}",
                            g, started.elapsed()
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            "background route updater: refresh failed after {:?}: {}",
                            started.elapsed(), e
                        );
                    }
                }
            }
        });

        Self { cache, task, generation }
    }

    /// Read the latest snapshot. Returns `None` until the first refresh
    /// completes. The read is non-blocking (RwLock read), so safe to call
    /// from a hot loop.
    pub async fn latest(&self) -> Option<CachedRoute> {
        self.cache.read().await.clone()
    }

    /// Total number of successful refreshes since startup.
    pub fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Block (synchronously) until the first snapshot lands. Useful at
    /// startup before entering the hot loop.
    pub async fn wait_for_first(&self, timeout: Duration) -> Option<CachedRoute> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(snap) = self.latest().await {
                return Some(snap);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        None
    }
}

impl Drop for BackgroundRouteFinder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::providers::ProviderBuilder;

    #[tokio::test]
    async fn test_engine_init() {
        let provider = ProviderBuilder::new().connect_http("http://localhost:8545".parse().unwrap());
        let _engine = Engine::new(provider);
    }
}
