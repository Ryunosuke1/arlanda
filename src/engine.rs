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
use crate::pool::{AnyPool, DexType};
use crate::discovery::{AnyDiscovery, DiscoveryConfig};

/// Supported blockchain networks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chain {
    Ethereum,
    Arbitrum,
    Optimism,
    Base,
    Polygon,
    Avalanche,
    Mantle,
}

impl Chain {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "ethereum" => Some(Self::Ethereum),
            "arbitrum" => Some(Self::Arbitrum),
            "optimism" => Some(Self::Optimism),
            "base" => Some(Self::Base),
            "polygon" => Some(Self::Polygon),
            "avalanche" => Some(Self::Avalanche),
            "mantle" => Some(Self::Mantle),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ethereum => "ethereum",
            Self::Arbitrum => "arbitrum",
            Self::Optimism => "optimism",
            Self::Base => "base",
            Self::Polygon => "polygon",
            Self::Avalanche => "avalanche",
            Self::Mantle => "mantle",
        }
    }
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
    /// DEX type + fee_bps lookup by pool_id (for calldata encoding).
    pub pool_info: HashMap<Address, (DexType, u32)>,
    /// Ordered token slots by pool_id for protocol-specific swap direction.
    pub pool_tokens: HashMap<Address, [Address; 2]>,
}

/// The main execution engine that orchestrates the discovery and optimization flow.
pub struct Engine<P: Provider + Clone + 'static> {
    pub enumerator: PoolEnumerator<P>,
    pub discovery_targets: Vec<AnyDiscovery>,
}

#[cfg(test)]
mod chain_tests {
    use super::Chain;

    #[test]
    fn chain_names_parse_and_round_trip() {
        for chain in [
            Chain::Ethereum,
            Chain::Arbitrum,
            Chain::Optimism,
            Chain::Base,
            Chain::Polygon,
            Chain::Avalanche,
            Chain::Mantle,
        ] {
            assert_eq!(Chain::parse(chain.as_str()), Some(chain));
        }
        assert_eq!(Chain::parse("AVALANCHE"), Some(Chain::Avalanche));
        assert_eq!(Chain::parse("unknown"), None);
    }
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
    pub async fn find_best_route<C: Provider>(
        &self,
        _chain: Chain,
        profit_token: Address,
        chainlink_provider: &C,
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

        // Deduplicate: if same pool_id appears as both V2 and V3, keep V3.
        let mut seen: HashSet<Address> = HashSet::new();
        pools.retain(|p| {
            let id = p.metadata().id;
            let is_v2 = matches!(p, AnyPool::UniswapV2(_));
            if is_v2 && seen.contains(&id) {
                false // duplicate V2 — V3 already in
            } else {
                seen.insert(id);
                true
            }
        });

        if pools.is_empty() {
            return Ok(RouteReport {
                instructions: vec![],
                profit_token,
                estimated_net_profit: U256::ZERO,
                pool_info: HashMap::new(),
                pool_tokens: HashMap::new(),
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
                pool_info: HashMap::new(),
                pool_tokens: HashMap::new(),
            });
        }
        // --------------------------------------------

        // 2. Refresh all pools to get the latest reserves/state.
        self.enumerator.refresh_pools(&mut pools).await?;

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
        
        // Use Chainlink Feed Registry (mainnet) for dynamic base/quote resolution.
        let chainlink_registry = Solver::get_default_chainlink_feed_registry(_chain);
        tracing::info!("using chainlink feed registry: {:?}", chainlink_registry);

        let initial_log_prices_opt = match solver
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
        let reconstructed_cycles = tx_decomposer::decompose_flow_with_pools(&instructions, &solver.pools, profit_token);
        tracing::info!("decomposed flow into {} atomic cycles", reconstructed_cycles.len());

        let mut final_reconstructed_cycles = Vec::new();
        let mut estimated_net_profit_u256 = U256::ZERO;

        let mut num_not_closed = 0usize;
        let mut num_sim_failed = 0usize;
        let mut num_not_profitable = 0usize;
        let mut num_token_not_found = 0usize;
        let mut num_ok = 0usize;

        for cycle in reconstructed_cycles.iter() {
            // Rotate so the cycle starts with profit_token (for V4 take).
            let mut rotated = cycle.clone();
            if let Some(pos) = rotated.iter().position(|leg| leg.token_in == profit_token) {
                rotated.rotate_left(pos);
            }

            let first_in = rotated[0].token_in;
            let last_out = rotated.last().map(|l| l.token_out);
            if last_out != Some(first_in) {
                num_not_closed += 1;
                continue;
            }

            if let Ok((final_out, simulated_legs)) = tx_decomposer::simulate_cycle_amount(rotated[0].amount_in, &rotated, &solver.pools) {
                if final_out > rotated[0].amount_in {
                    let profit = final_out - rotated[0].amount_in;
                    let profit_f64 = crate::pool::u256_to_f64(profit);

                    let token_in = rotated[0].token_in;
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
        let pool_tokens = solver
            .pools
            .iter()
            .map(|pool| {
                let metadata = pool.metadata();
                (metadata.id, metadata.tokens)
            })
            .collect();

        Ok(RouteReport {
            instructions: final_reconstructed_cycles,
            profit_token,
            estimated_net_profit: estimated_net_profit_u256,
            pool_info,
            pool_tokens,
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
