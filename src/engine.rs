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
use std::fs;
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
use crate::solver::{Solver, SolverConfig, TradeInstruction};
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
    /// Last solver solution, keyed by token address → log-price (warm-start).
    last_solution: Option<HashMap<Address, f64>>,
    /// When oracle prices were last fetched (for TTL-based refresh).
    last_oracle_at: Option<Instant>,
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
    /// This is the primary (cold-start) method: full discovery + oracle fetch +
    /// solve every call. For a stateful, warm-started variant see
    /// [`find_best_route_async`](Self::find_best_route_async).
    pub async fn find_best_route<C: Provider>(
        &self,
        chain: Chain,
        profit_token: Address,
        chainlink_provider: &C,
    ) -> Result<RouteReport, ArlandaError> {
        let topology = self.discover_topology(chain, profit_token).await;
        if topology.is_empty() {
            return Ok(RouteReport {
                instructions: vec![],
                raw_mpo_instructions: vec![],
                profit_token,
                estimated_net_profit: U256::ZERO,
                pool_info: HashMap::new(),
                pools: vec![],
            });
        }
        let (report, _solution) = self
            .route_from_topology(topology, chain, profit_token, chainlink_provider, None, RefreshMode::Full)
            .await?;
        Ok(report)
    }

    /// Stateful, warm-started route finder. Reuses cached pool topology
    /// (discovery runs only once) and warm-starts the solver from the previous
    /// solution, refetching oracle prices only every `oracle_ttl`. Designed for
    /// the hot loop of a continuously-running bot — converges in a few solver
    /// iterations instead of 100+ once warmed up.
    pub async fn find_best_route_async<C: Provider>(
        &self,
        chain: Chain,
        profit_token: Address,
        chainlink_provider: &C,
        oracle_ttl: Duration,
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
            return Ok(RouteReport {
                instructions: vec![],
                raw_mpo_instructions: vec![],
                profit_token,
                estimated_net_profit: U256::ZERO,
                pool_info: HashMap::new(),
                pools: vec![],
            });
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

        // 5. Decide warm-start: use cached solution unless oracle TTL expired.
        let warm_start: Option<HashMap<Address, f64>> = {
            let state = self.incremental.lock().await;
            let oracle_fresh = state
                .last_oracle_at
                .map(|t| t.elapsed() < oracle_ttl)
                .unwrap_or(false);
            if oracle_fresh {
                state.last_solution.clone()
            } else {
                None
            }
        };

        // Pools are already refreshed → RefreshMode::Skip.
        let (report, solution) = self
            .route_from_topology(
                topology,
                chain,
                profit_token,
                chainlink_provider,
                warm_start.as_ref(),
                RefreshMode::Skip,
            )
            .await?;

        // 6. Cache the solution for next warm-start; mark oracle refresh time if we fetched.
        {
            let mut state = self.incremental.lock().await;
            state.last_solution = Some(solution);
            if warm_start.is_none() {
                state.last_oracle_at = Some(Instant::now());
            }
        }

        Ok(report)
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

    /// Given a (cached) topology, refresh reserves, solve (optionally
    /// warm-started), decompose and build the report. Returns the report and
    /// the solved log-prices keyed by token address (for next warm-start).
    async fn route_from_topology<C: Provider>(
        &self,
        mut pools: Vec<AnyPool>,
        chain: Chain,
        profit_token: Address,
        chainlink_provider: &C,
        warm_start: Option<&HashMap<Address, f64>>,
        refresh: RefreshMode,
    ) -> Result<(RouteReport, HashMap<Address, f64>), ArlandaError> {
        let _chain = chain;
        let provider = &self.enumerator.provider;

        // 2. Refresh all pools to get the latest reserves/state — unless the
        //    caller already refreshed them (incremental log path).
        if refresh == RefreshMode::Full {
            self.enumerator.refresh_pools(&mut pools).await?;
        }

        // 2b. Drop pools with negligible on-chain liquidity (dust).
        let min_v3_liquidity: u128 = 1_000_000_000_000u128; // 1e12
        pools.retain(|p| match p {
            AnyPool::UniswapV3(v3) => v3.liquidity >= min_v3_liquidity,
            _ => true,
        });
        tracing::info!("pools after liquidity filter: {}", pools.len());

        // 3. Initialize the Solver with the refreshed pools.
        let mut solver = Solver::new(pools, _chain)?;

        tracing::info!("solver initialized with {} tokens", solver.tokens.len());
        for &token in solver.tokens.iter().take(5) {
            tracing::info!("  token: {:?}", token);
        }

        // 4. Fetch initial log-prices with on-chain fallback (V3 TWAP → Chainlink → zero-init)
        // and execute Newton-Raphson.
        let mut config = SolverConfig::default();
        config.tolerance = 1e-10; // Tighten tolerance significantly for unitless residuals
        config.max_iterations = 300; // Provide enough iterations to traverse extreme price gaps
        let min_profit = config.min_profit_token_value;
        
        // Initial log-prices: warm-start from a cached solution if provided,
        // otherwise fetch from oracles (V3 TWAP → Chainlink → zero-init).
        // Warm-start maps by token ADDRESS so it survives token-set changes
        // (new tokens default to 0, removed tokens ignored).
        let initial_log_prices_opt: Option<nalgebra::DVector<f64>> = if let Some(ws) = warm_start {
            let n = solver.tokens.len().saturating_sub(1);
            let mut v = nalgebra::DVector::zeros(n);
            let mut k = 0usize;
            for &token in solver.tokens.iter() {
                if token == profit_token { continue; }
                v[k] = ws.get(&token).copied().unwrap_or(0.0);
                k += 1;
            }
            tracing::info!("solver warm-start from cached solution ({} tokens)", ws.len());
            Some(v)
        } else {
            let chainlink_registry = Solver::get_default_chainlink_feed_registry(_chain);
            tracing::info!("using chainlink feed registry: {:?}", chainlink_registry);
            match solver
                .fetch_initial_log_prices_with_fallback(
                    provider,
                    chainlink_provider,
                    chainlink_registry,
                    profit_token,
                )
                .await
            {
                Ok(v) => Some(v),
                Err(e) => {
                    tracing::warn!("failed to fetch initial prices with fallback: {}", e);
                    None
                }
            }
        };

        let t_solve = Instant::now();
        let log_prices = solver
            .solve_marginal_prices(profit_token, config, initial_log_prices_opt.as_ref())
            .await?;
        let solve_ms = t_solve.elapsed().as_millis();

        let profit_idx = *solver
            .token_to_idx
            .get(&profit_token)
            .ok_or_else(|| ArlandaError::Internal("profit token not in solver mapping".to_string()))?;
        let prices_for_extract = solver.get_full_prices(&log_prices, profit_idx);

        // Capture the solution keyed by token address for next warm-start.
        let mut solution_map: HashMap<Address, f64> = HashMap::new();
        {
            let mut k = 0usize;
            for &token in solver.tokens.iter() {
                if token == profit_token { continue; }
                if k < log_prices.len() {
                    solution_map.insert(token, log_prices[k]);
                }
                k += 1;
            }
        }

        // Dump solver diagnostics to JSON file for analysis
        if let Some(diag) = &solver.diagnostics {
            match serde_json::to_string_pretty(diag) {
                Ok(json) => {
                    let diag_path = "debug_solver_diagnostics.json";
                    if let Err(e) = fs::write(diag_path, &json) {
                        tracing::warn!("Failed to write solver diagnostics: {}", e);
                    } else {
                        tracing::info!("Wrote solver diagnostics to {}", diag_path);
                    }
                }
                Err(e) => tracing::warn!("Failed to serialize solver diagnostics: {}", e),
            }
        }

        // 5. Extract trade instructions.
        let instructions = solver.extract_arbitrage(&prices_for_extract, min_profit);

        tracing::info!("extracted {} trade instructions", instructions.len());

        if instructions.is_empty() {
            tracing::info!("no arbitrage instructions extracted for profit token {:?}", profit_token);
            return Err(ArlandaError::NoArbitrageFound);
        }

        // 6b. Decompose the aggregate flow into atomic cycles using the peeling method.
        // Uses the full pool graph to bridge disconnected instructions into complete cycles.
        let t_decompose = Instant::now();
        let reconstructed_cycles = tx_decomposer::decompose_flow_with_pools(&instructions, &solver.pools, profit_token);
        let decompose_ms = t_decompose.elapsed().as_millis();
        tracing::info!("decomposed flow into {} atomic cycles", reconstructed_cycles.len());

        let t_filter = Instant::now();

        let mut final_reconstructed_cycles = Vec::new();
        let mut estimated_net_profit_u256 = U256::ZERO;

        let mut num_not_closed = 0usize;
        let mut num_sim_failed = 0usize;
        let mut num_not_profitable = 0usize;
        let mut num_token_not_found = 0usize;
        let mut num_ok = 0usize;

        // Build pool index once for all per-cycle simulations below.
        let pool_idx = tx_decomposer::build_pool_index(&solver.pools);

        for cycle in reconstructed_cycles.iter() {
            // decompose_flow_with_pools guarantees the cycle is a
            // profit_token → … → profit_token loop with token-matched legs.
            // Reject anything that violates this — should never happen in
            // practice, so log loudly when it does.
            let valid = !cycle.is_empty()
                && cycle[0].token_in == profit_token
                && cycle.last().map(|l| l.token_out) == Some(profit_token)
                && cycle.windows(2).all(|w| w[0].token_out == w[1].token_in);
            if !valid {
                tracing::warn!(
                    "decomposer returned non-profit_token cycle: profit_token={:?}, cycle={:?}",
                    profit_token,
                    cycle
                );
                num_not_closed += 1;
                continue;
            }

            // Two-stage simulation:
            //   1. Fast in-memory (`simulate_cycle_amount_indexed`) — uses the
            //      pool's constant-product approximation. Cheap but inaccurate
            //      for V3 (no tick crossing) and for V2 with edge-case reserves.
            //   2. On-chain `eth_call` (`simulate_cycle_amount_onchain`) —
            //      uses V3 QuoterV2 and V2 router quotes. Accurate, ~1 RPC
            //      call per leg. Filters out cycles that the cheap quote
            //      misjudged as profitable.
            // Only the on-chain result is trusted for profitability.
            let in_memory_result =
                tx_decomposer::simulate_cycle_amount_indexed(cycle[0].amount_in, cycle, &pool_idx);
            if in_memory_result.is_err() {
                num_sim_failed += 1;
                continue;
            }

            let onchain_result =
                tx_decomposer::simulate_cycle_amount_onchain(cycle[0].amount_in, cycle, &solver.pools, provider).await;
            let (final_out, simulated_legs) = match onchain_result {
                Ok(v) => v,
                Err(e) => {
                    tracing::debug!("on-chain quote failed for cycle: {}", e);
                    num_sim_failed += 1;
                    continue;
                }
            };

            if final_out <= cycle[0].amount_in {
                num_not_profitable += 1;
                continue;
            }

            let profit = final_out - cycle[0].amount_in;
            let profit_f64 = crate::pool::u256_to_f64(profit);

            // The invariant guarantees cycle[0].token_in == profit_token.
            if let Some(&idx) = solver.token_to_idx.get(&profit_token) {
                let price = prices_for_extract[idx];
                let normalized_profit = profit_f64 * price;

                let profit_u256 = U256::from(normalized_profit as u128);
                estimated_net_profit_u256 = estimated_net_profit_u256.saturating_add(profit_u256);
                final_reconstructed_cycles.push(simulated_legs);
                num_ok += 1;
            } else {
                num_token_not_found += 1;
            }
        }

        let filter_ms = t_filter.elapsed().as_millis();
        tracing::info!(
            "cycle simulation: ok={} not_closed={} sim_failed={} not_profitable={} token_not_found={}",
            num_ok, num_not_closed, num_sim_failed, num_not_profitable, num_token_not_found
        );
        tracing::info!(
            "TIMING: solve={}ms, decompose={}ms, quoter_filter={}ms (cycles={})",
            solve_ms, decompose_ms, filter_ms, reconstructed_cycles.len()
        );

        if !final_reconstructed_cycles.is_empty() {
            tracing::info!("estimated profit from simulated cycles: {}", estimated_net_profit_u256);
        }

        if final_reconstructed_cycles.is_empty() {
            return Err(ArlandaError::NoArbitrageFound);
        }

        // Dump solver pool data + initial prices to JSON for unit tests.
        {
            use serde::Serialize;
            #[derive(Serialize)]
            struct PoolDump {
                dex: &'static str,
                id: String, t0: String, t1: String,
                d0: u8, d1: u8,
                #[serde(skip_serializing_if = "Option::is_none")] r0: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")] r1: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")] sp: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")] liq: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")] tick: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")] fee: Option<u32>,
            }
            #[derive(Serialize)]
            struct SolverDump {
                tokens: Vec<String>,
                initial_log_prices: Vec<f64>,
                pools: Vec<PoolDump>,
            }
            let hex = |a: Address| format!("{:?}", a);
            let pools_dump: Vec<PoolDump> = solver.pools.iter().map(|p| {
                let meta = p.metadata();
                match p {
                    AnyPool::UniswapV2(v2) => PoolDump {
                        dex: "V2", id: hex(meta.id), t0: hex(meta.tokens[0]), t1: hex(meta.tokens[1]),
                        d0: meta.token0_decimals, d1: meta.token1_decimals,
                        r0: Some(format!("{}", v2.reserve0)),
                        r1: Some(format!("{}", v2.reserve1)),
                        sp: None, liq: None, tick: None, fee: None,
                    },
                    AnyPool::UniswapV3(v3) => PoolDump {
                        dex: "V3", id: hex(meta.id), t0: hex(meta.tokens[0]), t1: hex(meta.tokens[1]),
                        d0: meta.token0_decimals, d1: meta.token1_decimals,
                        r0: None, r1: None,
                        sp: Some(format!("{}", v3.sqrt_price_x96)),
                        liq: Some(format!("{}", v3.liquidity)),
                        tick: Some(format!("{}", v3.tick)),
                        fee: Some(v3.fee_ppm),
                    },
                    _ => PoolDump {
                        dex: "?", id: hex(meta.id),
                        t0: hex(meta.tokens[0]), t1: hex(meta.tokens[1]),
                        d0: meta.token0_decimals, d1: meta.token1_decimals,
                        r0: None, r1: None, sp: None, liq: None, tick: None, fee: None,
                    },
                }
            }).collect();
            let init_prices: Vec<f64> = match &initial_log_prices_opt {
                Some(v) => v.iter().copied().collect(),
                None => vec![],
            };
            let dump = SolverDump {
                tokens: solver.tokens.iter().map(|t| hex(*t)).collect(),
                initial_log_prices: init_prices,
                pools: pools_dump,
            };
            if let Ok(json) = serde_json::to_string_pretty(&dump) {
                let _ = fs::write("debug_solver_pools.json", &json);
                tracing::info!("Wrote {} solver pools + prices to debug_solver_pools.json", dump.pools.len());
            }
        }

        let pool_info: HashMap<Address, (DexType, u32)> = solver.pools.iter().map(|p| {
            let meta = p.metadata();
            let fee = match meta.dex_type {
                DexType::UniswapV3 => {
                    if let AnyPool::UniswapV3(v3) = p { v3.fee_ppm } else { 0 }
                }
                _ => 0,
            };
            (meta.id, (meta.dex_type, fee))
        }).collect();

        let report = RouteReport {
            instructions: final_reconstructed_cycles,
            raw_mpo_instructions: instructions,
            profit_token,
            estimated_net_profit: estimated_net_profit_u256,
            pool_info,
            pools: solver.pools.clone(),
        };
        Ok((report, solution_map))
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
    pub fn new<P, C>(
        engine: Engine<P>,
        chain: Chain,
        profit_token: Address,
        chainlink_provider: C,
        interval: Duration,
    ) -> Self
    where
        P: Provider + Clone + 'static,
        C: Provider + Clone + 'static,
    {
        let cache: Arc<RwLock<Option<CachedRoute>>> = Arc::new(RwLock::new(None));
        let cache_writer = cache.clone();
        let generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let gen_writer = generation.clone();

        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            // Don't burst-fire at startup if the first refresh outlasts the interval.
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Oracle prices refetched at most every 5 minutes; otherwise warm-start.
            let oracle_ttl = Duration::from_secs(300);
            loop {
                ticker.tick().await;
                let started = Instant::now();
                match engine.find_best_route_async(chain, profit_token, &chainlink_provider, oracle_ttl).await {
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
