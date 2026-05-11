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
use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use crate::errors::ArlandaError;
use crate::enumerator::PoolEnumerator;
use crate::solver::{Solver, SolverConfig, TradeInstruction};
use crate::tx_decomposer;
use crate::pool::AnyPool;
use crate::discovery::{AnyDiscovery, DiscoveryConfig};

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
pub struct Engine<P: Provider + Clone + 'static> {
    pub enumerator: PoolEnumerator<P>,
    pub discovery_targets: Vec<AnyDiscovery>,
}

impl<P: Provider + Clone + 'static> Engine<P> {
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
        let discovery_config = DiscoveryConfig::unfiltered();
        for discovery in &self.discovery_targets {
            let discovered = discovery.discover(provider, _chain, &discovery_config).await?;
            pools.extend(discovered);
        }

        tracing::info!("discovered pools: {}", pools.len());
        for (i, pool) in pools.iter().take(5).enumerate() {
            let meta = pool.metadata();
            tracing::info!("  pool[{}]: id={:?}, token0={:?}, token1={:?}", i, meta.id, meta.tokens[0], meta.tokens[1]);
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
                    if !reachable.contains(&neighbor) {
                        reachable.insert(neighbor);
                        queue.push_back(neighbor);
                    }
                }
            }
        }

        pools.retain(|pool| {
            let meta = pool.metadata();
            reachable.contains(&meta.tokens[0]) && reachable.contains(&meta.tokens[1])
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

        let log_prices = solver
            .solve_marginal_prices(profit_token, config, initial_log_prices_opt.as_ref())
            .await?;

        let profit_idx = *solver
            .token_to_idx
            .get(&profit_token)
            .ok_or_else(|| ArlandaError::Internal("profit token not in solver mapping".to_string()))?;
        let prices_for_extract = solver.get_full_prices(&log_prices, profit_idx);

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
        let reconstructed_cycles = tx_decomposer::decompose_flow_with_pools(&instructions, &solver.pools);
        tracing::info!("decomposed flow into {} atomic cycles", reconstructed_cycles.len());

        let mut final_reconstructed_cycles = Vec::new();
        let mut estimated_net_profit_u256 = U256::ZERO;

        let mut num_not_closed = 0usize;
        let mut num_sim_failed = 0usize;
        let mut num_not_profitable = 0usize;
        let mut num_token_not_found = 0usize;
        let mut num_ok = 0usize;

        for cycle in reconstructed_cycles.iter() {
            let first_in = cycle[0].token_in;
            let last_out = cycle.last().map(|l| l.token_out);
            if last_out != Some(first_in) {
                num_not_closed += 1;
                continue;
            }

            if let Ok((final_out, simulated_legs)) = tx_decomposer::simulate_cycle_amount(cycle[0].amount_in, cycle, &solver.pools) {
                if final_out > cycle[0].amount_in {
                    let profit = final_out - cycle[0].amount_in;
                    let profit_f64 = crate::pool::u256_to_f64(profit);

                    let token_in = cycle[0].token_in;
                    if let Some(&idx) = solver.token_to_idx.get(&token_in) {
                        let price = prices_for_extract[idx];
                        let normalized_profit = profit_f64 * price;

                        let profit_u256 = U256::from(normalized_profit as u128);
                        estimated_net_profit_u256 = estimated_net_profit_u256.saturating_add(profit_u256);
                        final_reconstructed_cycles.push(simulated_legs);
                        num_ok += 1;
                    } else {
                        num_token_not_found += 1;
                    }
                } else {
                    num_not_profitable += 1;
                }
            } else {
                num_sim_failed += 1;
            }
        }

        tracing::info!(
            "cycle simulation: ok={} not_closed={} sim_failed={} not_profitable={} token_not_found={}",
            num_ok, num_not_closed, num_sim_failed, num_not_profitable, num_token_not_found
        );

        if !final_reconstructed_cycles.is_empty() {
            tracing::info!("estimated profit from simulated cycles: {}", estimated_net_profit_u256);
        }

        if final_reconstructed_cycles.is_empty() {
            return Err(ArlandaError::NoArbitrageFound);
        }

        Ok(RouteReport {
            instructions: final_reconstructed_cycles,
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
