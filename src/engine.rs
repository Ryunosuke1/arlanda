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
use crate::solver::{Solver, TradeInstruction};
use crate::topology::{self, TopologyConfig};
use crate::tx_decomposer;
use crate::pool::AnyPool;

/// Supported blockchain networks.
use crate::discovery::{AnyDiscovery, DiscoveryConfig};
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
    pub discovery_config: DiscoveryConfig,
    pub topology_config: TopologyConfig,
}

impl<P: Provider + Clone + 'static> Engine<P> {
    /// Create a new Engine with the provided JSON-RPC provider.
    pub fn new(provider: P) -> Self {
        Self {
            enumerator: PoolEnumerator::new(provider),
            discovery_targets: Vec::new(),
            discovery_config: DiscoveryConfig::default(),
            topology_config: TopologyConfig::default(),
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
        let mut discovery_config = self.discovery_config.clone();
        let mut topology_config = self.topology_config.clone();

        if _chain != Chain::Ethereum {
            discovery_config.allowed_tokens = None;
            topology_config.allowed_tokens = None;
        }

        // 1. Discover pools from all registered discovery targets.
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

        run_topology_first_pipeline(pools, _chain, profit_token, topology_config)
    }
}

fn run_topology_first_pipeline(
    pools: Vec<AnyPool>,
    chain: Chain,
    profit_token: Address,
    topo_config: TopologyConfig,
) -> Result<RouteReport, ArlandaError> {
    // 3. Initialize the Solver with the refreshed pools.
    let solver = Solver::new(pools, chain)?;

    tracing::info!("solver initialized with {} tokens", solver.tokens.len());
    for &token in solver.tokens.iter().take(5) {
        tracing::info!("  token: {:?}", token);
    }

    // 4. Build global marginal graph and discover candidate cycles (topology-first).
    let graph = topology::build_graph(&solver.pools, &topo_config);
    tracing::info!(
        "topology graph built: nodes={}, edges={}",
        graph.tokens.len(),
        graph.edges.len()
    );
    let (candidates, topo_report) = topology::discover_candidates(&graph, &topo_config);
    tracing::info!(
        "topology candidates: raw={}, dedup={}, topk={}, budget_exhausted={}, max_hops={}",
        topo_report.raw_cycle_count,
        topo_report.dedup_cycle_count,
        topo_report.topk_cycle_count,
        topo_report.budget_exhausted,
        topo_config.max_hops
    );

    if candidates.is_empty() {
        tracing::info!("no candidate cycle found for profit token {:?}", profit_token);
        return Err(ArlandaError::NoArbitrageFound);
    }

    // 5. Per-candidate local optimization and exact simulation.
    let mut profitable_cycles: Vec<(U256, Vec<TradeInstruction>)> = Vec::new();
    for candidate in &candidates {
        tracing::info!(
            "candidate cycle: hops={}, weight={:.6e}, multiplier={:.6e}, pools={:?}",
            candidate.hop_count,
            candidate.total_weight,
            candidate.estimated_multiplier,
            candidate.pool_path
        );
        let local = match solver.optimize_candidate_cycle(candidate) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("local optimization failed: {}", e);
                continue;
            }
        };
        tracing::info!(
            "local optimization: converged={}, iterations={}, estimated_profit={}",
            local.converged,
            local.iterations,
            local.estimated_profit
        );

        if local.instructions.is_empty() {
            continue;
        }

        let exact_template: Vec<TradeInstruction> = local.instructions.iter().map(|leg| TradeInstruction {
            pool_id: leg.pool_id,
            token_in: leg.token_in,
            token_out: leg.token_out,
            amount_in: U256::ZERO,
            amount_out: U256::ZERO,
        }).collect();
        let initial_in = local.instructions[0].amount_in;
        if let Ok((final_out, simulated_legs)) = tx_decomposer::simulate_cycle_amount(initial_in, &exact_template, &solver.pools) {
            if final_out > initial_in {
                profitable_cycles.push((final_out - initial_in, simulated_legs));
            }
        }
    }

    if profitable_cycles.is_empty() {
        return Err(ArlandaError::NoArbitrageFound);
    }

    profitable_cycles.sort_by(|a, b| b.0.cmp(&a.0));
    // NOTE: This sum assumes cycle independence; overlapping pools can reduce realized
    // profit if executed sequentially due to reserve state interactions.
    let estimated_net_profit_u256 = profitable_cycles.iter().fold(U256::ZERO, |acc, (p, _)| acc.saturating_add(*p));
    let final_reconstructed_cycles: Vec<Vec<TradeInstruction>> = profitable_cycles.into_iter().map(|(_, c)| c).collect();

    tracing::info!("estimated profit from simulated cycles: {}", estimated_net_profit_u256);

    Ok(RouteReport {
        instructions: final_reconstructed_cycles,
        profit_token,
        estimated_net_profit: estimated_net_profit_u256,
    })
}

#[cfg(test)]
mod tests {
    use alloy::providers::ProviderBuilder;
    use super::*;
    use crate::pools::UniswapV2Pool;
    use crate::pool::AnyPool;

    fn addr(n: u8) -> Address {
        let mut bytes = [0u8; 20];
        bytes[19] = n;
        Address::from(bytes)
    }

    fn units(v: u64) -> U256 {
        U256::from(v) * U256::from(10u128.pow(18))
    }

    fn make_two_cycle_fixture() -> (Vec<AnyPool>, Address) {
        let a = addr(1);
        let b = addr(2);
        let c = addr(3);
        let d = addr(4);
        let e = addr(5);

        let pools = vec![
            // Cycle 1: A->B->C->A
            AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(21), a, b, 18, 18, units(1_000_000), units(1_400_000))),
            AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(22), b, c, 18, 18, units(1_000_000), units(1_350_000))),
            AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(23), c, a, 18, 18, units(1_000_000), units(650_000))),
            // Cycle 2: A->D->E->A
            AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(24), a, d, 18, 18, units(1_000_000), units(1_450_000))),
            AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(25), d, e, 18, 18, units(1_000_000), units(1_300_000))),
            AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(26), e, a, 18, 18, units(1_000_000), units(700_000))),
        ];
        (pools, a)
    }

    #[tokio::test]
    async fn test_engine_init() {
        let provider = ProviderBuilder::new().connect_http("http://localhost:8545".parse().unwrap());
        let _engine = Engine::new(provider);
    }

    #[test]
    fn test_topology_pipeline_respects_candidate_limit() {
        let (pools, profit_token) = make_two_cycle_fixture();
        let cfg = TopologyConfig {
            max_candidates: 1,
            max_hops: 8,
            search_budget: 10_000,
            overlap_threshold: 0.8,
            allowed_tokens: None,
        };

        let report = run_topology_first_pipeline(pools, Chain::Ethereum, profit_token, cfg).unwrap();
        assert!(!report.instructions.is_empty());
        assert!(report.instructions.len() <= 1);
        assert!(report.estimated_net_profit > U256::ZERO);
    }

    #[test]
    fn test_topology_pipeline_budget_controls_candidate_discovery() {
        let (pools, profit_token) = make_two_cycle_fixture();
        let cfg = TopologyConfig {
            max_candidates: 8,
            max_hops: 8,
            search_budget: 0,
            overlap_threshold: 0.8,
            allowed_tokens: None,
        };

        let err = run_topology_first_pipeline(pools, Chain::Ethereum, profit_token, cfg).unwrap_err();
        assert!(matches!(err, ArlandaError::NoArbitrageFound));
    }
}

#[cfg(test)]
mod discovery_filter_tests {
    use super::*;
    use crate::pools::UniswapV2Pool;

    fn addr(n: u8) -> Address {
        let mut bytes = [0u8; 20];
        bytes[19] = n;
        Address::from(bytes)
    }

    fn units(v: u64) -> U256 {
        U256::from(v) * U256::from(10u128.pow(18))
    }

    #[test]
    fn test_topology_defensive_filter() {
        let a = addr(1);
        let b = addr(2);
        let c = addr(3);

        let pools = vec![
            AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(21), a, b, 18, 18, units(1000), units(1000))),
            AnyPool::UniswapV2(UniswapV2Pool::new(Chain::Ethereum, addr(22), b, c, 18, 18, units(1000), units(1000))),
        ];

        // Only allow A and B. Pool B-C should be filtered out.
        let mut allowed = HashSet::new();
        allowed.insert(a);
        allowed.insert(b);

        let mut config = TopologyConfig::default();
        config.allowed_tokens = Some(allowed);

        let graph = topology::build_graph(&pools, &config);

        // Token C should not be in the graph
        assert!(graph.tokens.contains(&a));
        assert!(graph.tokens.contains(&b));
        assert!(!graph.tokens.contains(&c));

        // Only 2 edges (A->B and B->A) should exist. B-C edges should be gone.
        assert_eq!(graph.edges.len(), 2);
    }
}
