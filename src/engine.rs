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
use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use crate::errors::ArlandaError;
use crate::enumerator::PoolEnumerator;
use crate::solver::{Solver, SolverConfig, TradeInstruction};
use crate::tx_decomposer;
use crate::pool::AnyPool;
use crate::discovery::AnyDiscovery;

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
    /// The instructions to execute, grouped by atomic cycle.
    pub instructions: Vec<Vec<TradeInstruction>>,
    /// The token in which profit is denominated.
    pub profit_token: Address,
    /// The estimated net profit (amount out - amount in across the entire route).
    pub estimated_net_profit: U256,
}

/// The main execution engine that orchestrates the discovery and optimization flow.
pub struct Engine<P: Provider> {
    pub enumerator: PoolEnumerator<P>,
    pub discovery_targets: Vec<AnyDiscovery>,
}

impl<P: Provider> Engine<P> {
    /// Create a new Engine with the provided JSON-RPC provider.
    pub fn new(provider: P) -> Self {
        Self {
            enumerator: PoolEnumerator::new(provider),
            discovery_targets: Vec::new(),
        }
    }

    /// Add a discovery target to the engine.
    pub fn add_discovery(&mut self, discovery: AnyDiscovery) {
        self.discovery_targets.push(discovery);
    }

    /// Orchestrates the end-to-end flow to find the best trade route.
    ///
    /// This is the primary method for bot developers.
    pub async fn find_best_route(
        &self,
        _chain: Chain,
        profit_token: Address,
    ) -> Result<RouteReport, ArlandaError> {
        let provider = &self.enumerator.provider;
        let mut pools: Vec<AnyPool> = vec![];

        // 1. Discover pools from all registered discovery targets.
        for discovery in &self.discovery_targets {
            let discovered = discovery.discover(provider, _chain).await?;
            pools.extend(discovered);
        }

        tracing::info!("discovered pools: {}", pools.len());
        for (i, pool) in pools.iter().take(5).enumerate() {
            let meta = pool.metadata();
            tracing::info!("  pool[{}]: id={:?}, token0={:?}, token1={:?}", i, meta.id, meta.token0, meta.token1);
        }

        if pools.is_empty() {
            return Ok(RouteReport {
                instructions: vec![],
                profit_token,
                estimated_net_profit: U256::ZERO,
            });
        }

        // --- BFS to filter out disconnected pools ---
        let mut adj_list: HashMap<Address, Vec<Address>> = HashMap::new();
        for pool in &pools {
            let meta = pool.metadata();
            adj_list.entry(meta.token0).or_default().push(meta.token1);
            adj_list.entry(meta.token1).or_default().push(meta.token0);
        }

        let mut reachable: HashSet<Address> = HashSet::new();
        let mut queue: VecDeque<Address> = VecDeque::new();

        reachable.insert(profit_token);
        queue.push_back(profit_token);

        while let Some(current) = queue.pop_front() {
            if let Some(neighbors) = adj_list.get(&current) {
                for &neighbor in neighbors {
                    if !reachable.contains(&neighbor) {
                        reachable.insert(neighbor);
                        queue.push_back(neighbor);
                    }
                }
            }
        }

        pools.retain(|pool| {
            let meta = pool.metadata();
            reachable.contains(&meta.token0) && reachable.contains(&meta.token1)
        });

        tracing::info!("pools after BFS filter: {}", pools.len());
        tracing::info!("reachable tokens: {}", reachable.len());

        if pools.is_empty() {
            return Ok(RouteReport {
                instructions: vec![],
                profit_token,
                estimated_net_profit: U256::ZERO,
            });
        }
        // --------------------------------------------

        // 2. Refresh all pools to get the latest reserves/state.
        self.enumerator.refresh_pools(&mut pools).await?;

        // 3. Initialize the Solver with the refreshed pools.
        let mut solver = Solver::new(pools, _chain)?;

        // Enable WGPU acceleration if we have a significant number of pools.
        if solver.pools.len() > 100 {
            if let Err(e) = solver.enable_acceleration().await {
                tracing::warn!("failed to enable GPU acceleration: {}. Falling back to CPU.", e);
            } else {
                tracing::info!("GPU acceleration enabled via WGPU");
            }
        }

        tracing::info!("solver initialized with {} tokens", solver.tokens.len());
        for &token in solver.tokens.iter().take(5) {
            tracing::info!("  token: {:?}", token);
        }

        // 4. Fetch initial log-prices with on-chain fallback (V3 TWAP → Chainlink → zero-init)
        // and execute Newton-Raphson.
        let config = SolverConfig::default();
        
        // Use Chainlink Feed Registry (mainnet) for dynamic base/quote resolution.
        let chainlink_registry = Solver::get_default_chainlink_feed_registry();
        tracing::info!("using chainlink feed registry: {:?}", chainlink_registry);

        let initial_log_prices_opt = match solver
            .fetch_initial_log_prices_with_fallback(provider, chainlink_registry, profit_token)
            .await
        {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!("failed to fetch initial prices with fallback: {}", e);
                None
            }
        };

        let prices = solver.newton_raphson(profit_token, config, initial_log_prices_opt.as_ref()).await?;

        // 5. Extract trade instructions.
        let instructions = solver.extract_arbitrage(&prices);

        if instructions.is_empty() {
            tracing::info!("no arbitrage instructions extracted for profit token {:?}", profit_token);
            return Err(ArlandaError::NoArbitrageFound);
        }

        // 6. Optionally simulate instructions (eth_call semantics) using local pool quotes.
        // This intentionally does not send transactions — it only simulates outcomes.
        let _sim_results = tx_decomposer::simulate_calls(provider, &instructions, &solver.pools).await?;

        // 6b. Reconstruct each instruction as a non-negative combination of cycles
        // and simulate the composed (reconstructed) set to obtain an on-simulator
        // estimate of net profit without broadcasting transactions.
        let cycles = tx_decomposer::find_cycles_from_instructions(&instructions, 4);
        let mut reconstructed_cycles: Vec<Vec<TradeInstruction>> = Vec::new();
        for instr in &instructions {
            if let Ok(mut legs_list) = tx_decomposer::reconstruct_instruction_nnls(instr, &cycles, &solver.pools, 500) {
                reconstructed_cycles.append(&mut legs_list);
            }
        }

        let reconstructed_flat: Vec<TradeInstruction> = reconstructed_cycles.iter().flatten().cloned().collect();

        let mut estimated_net_profit_u256 = U256::ZERO;
        if !reconstructed_flat.is_empty() {
            let recon_results = tx_decomposer::simulate_calls(provider, &reconstructed_flat, &solver.pools).await?;
            // sum net change in `profit_token` across reconstructed legs
            let mut total_out = U256::ZERO;
            let mut total_in = U256::ZERO;
            for (leg, res) in reconstructed_flat.iter().zip(recon_results.iter()) {
                if leg.token_out == profit_token {
                    if res.success {
                        if let Some(aout) = res.amount_out { 
                            total_out = total_out.saturating_add(aout); 
                        }
                    }
                }
                if leg.token_in == profit_token {
                    total_in = total_in.saturating_add(leg.amount_in);
                }
            }
            if total_out > total_in {
                estimated_net_profit_u256 = total_out - total_in;
            }
        }

        // 7. Calculate net profit for the bot's decision making. Prefer the simulated
        // reconstructed estimate (no on-chain send). Fall back to the solver's
        // internal model if reconstruction produced no composite.
        if estimated_net_profit_u256.is_zero() {
            let output_vector = solver.compute_output(&prices)?;
            
            // Log normalized flows for debugging
            for (i, &val) in output_vector.iter().enumerate() {
                let token = solver.tokens[i];
                // Simple decimal map for key tokens
                let decimals = match token.to_string().to_lowercase().as_str() {
                    t if t.contains("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48") => 6, // USDC
                    t if t.contains("0xdac17f958d2ee523a2206206994597c13d831ec7") => 6, // USDT
                    t if t.contains("0x2260fac5e5542a773aa44fbcfedf7c193bc2c599") => 8, // WBTC
                    _ => 18,
                };
                let normalized = val / 10f64.powi(decimals);
                if normalized.abs() > 0.01 {
                    let price = prices.get(i).copied().unwrap_or(0.0);
                    tracing::info!("Token Flow: {:?} -> {:.4} tokens (price: {:.6e} USD)", token, normalized, price);
                }
            }

            if let Some(&idx) = solver.token_to_idx.get(&profit_token) {
                let raw_profit = output_vector[idx];
                let decimals = if profit_token.to_string().to_lowercase().contains("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48") { 6 } else { 18 };
                let profit_f = raw_profit / 10f64.powi(decimals);
                let profit_usd = profit_f * prices[idx];
                tracing::info!("Total Estimated Profit: {:.6} tokens (~{:.2} USD)", profit_f, profit_usd);
                estimated_net_profit_u256 = U256::from(raw_profit.max(0.0) as u128);
            }
        }

        Ok(RouteReport {
            instructions: reconstructed_cycles,
            profit_token,
            estimated_net_profit: estimated_net_profit_u256,
        })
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
