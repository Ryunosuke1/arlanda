//! Loop solver: enumerate negative-weight cycles and optimize the input amount
//! per cycle. A swappable alternative to the LM/MPO marginal-price solver.

use alloy::primitives::{Address, U256};
use std::collections::HashMap;
use crate::pool::{AnyPool, u256_to_f64};
use crate::solver::TradeInstruction;
use crate::topology::{self, CandidateCycle, TopologyConfig};
use crate::tx_decomposer;

#[derive(Debug, Clone)]
pub struct LoopSolverConfig {
    pub max_hops: usize,
    pub max_candidates: usize,
    pub search_budget: usize,
    pub size_search_iters: usize,
    /// Minimum optimal-input profit (in profit_token raw units / wei) for a cycle
    /// to be kept. 0.0 keeps every strictly-profitable cycle.
    pub min_profit: f64,
}

impl Default for LoopSolverConfig {
    fn default() -> Self {
        Self { max_hops: 8, max_candidates: 64, search_budget: 50_000, size_search_iters: 60, min_profit: 0.0 }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LoopSolution {
    pub cycles: Vec<Vec<TradeInstruction>>,
    pub raw_instructions: Vec<TradeInstruction>,
}

pub struct LoopSolver<'a> {
    pools: &'a [AnyPool],
    profit_token: Address,
    cfg: LoopSolverConfig,
}

impl<'a> LoopSolver<'a> {
    pub fn new(pools: &'a [AnyPool], profit_token: Address, cfg: LoopSolverConfig) -> Self {
        Self { pools, profit_token, cfg }
    }

    pub fn solve(&self) -> LoopSolution {
        let topo_cfg = TopologyConfig {
            max_candidates: self.cfg.max_candidates,
            max_hops: self.cfg.max_hops,
            search_budget: self.cfg.search_budget,
            overlap_threshold: 0.7,
            allowed_tokens: None,
        };
        let graph = topology::build_graph(self.pools, &topo_cfg);
        tracing::info!(
            "loop_solver: graph {} nodes / {} edges (from {} pools)",
            graph.tokens.len(), graph.edges.len(), self.pools.len()
        );
        let candidates = topology::discover_candidates_from(&graph, &topo_cfg, self.profit_token);
        tracing::info!(
            "loop_solver: {} profit_token-anchored candidate cycles",
            candidates.len()
        );

        let pool_idx = tx_decomposer::build_pool_index(self.pools);
        let mut out = LoopSolution::default();
        let mut no_profit_token = 0usize;
        let mut unprofitable = 0usize;
        for cand in &candidates {
            let Some(routing) = self.build_routing(cand) else { no_profit_token += 1; continue; };
            let Some(sized) = self.optimize_size(&routing, &pool_idx) else { unprofitable += 1; continue; };
            out.raw_instructions.extend(sized.iter().cloned());
            out.cycles.push(sized);
        }
        tracing::info!(
            "loop_solver: {} sized cycles ({} skipped: no profit_token, {} skipped: unprofitable size)",
            out.cycles.len(), no_profit_token, unprofitable
        );
        out
    }

    fn build_routing(&self, cand: &CandidateCycle) -> Option<Vec<TradeInstruction>> {
        let tp = &cand.token_path; // closed: tp.first() == tp.last()
        let pp = &cand.pool_path;
        let n = pp.len();
        if n == 0 || tp.len() != n + 1 {
            return None;
        }
        let nodes = &tp[..n];
        let start = (0..n).find(|&i| nodes[i] == self.profit_token)?;
        let mut legs = Vec::with_capacity(n);
        for k in 0..n {
            let i = (start + k) % n;
            let j = (start + k + 1) % n;
            legs.push(TradeInstruction {
                pool_id: pp[i],
                token_in: nodes[i],
                token_out: nodes[j],
                amount_in: U256::ZERO,
                amount_out: U256::ZERO,
            });
        }
        Some(legs)
    }

    fn profit_token_decimals(&self) -> u8 {
        for p in self.pools {
            let m = p.metadata();
            if m.tokens[0] == self.profit_token { return m.token0_decimals; }
            if m.tokens[1] == self.profit_token { return m.token1_decimals; }
        }
        18
    }

    fn optimize_size(
        &self,
        routing: &[TradeInstruction],
        pool_idx: &HashMap<Address, &AnyPool>,
    ) -> Option<Vec<TradeInstruction>> {
        let profit = |x: U256| -> f64 {
            match tx_decomposer::simulate_cycle_amount_indexed(x, routing, pool_idx) {
                Ok((out, _)) => u256_to_f64(out) - u256_to_f64(x),
                Err(_) => f64::NEG_INFINITY,
            }
        };

        let dec = self.profit_token_decimals();
        let base = U256::from(10u64).pow(U256::from((dec as u32).saturating_sub(6))).max(U256::from(1u64));

        const MAX_K: usize = 60;
        let mut best_k = 0usize;
        let mut best_p = f64::NEG_INFINITY;
        for k in 0..MAX_K {
            let x = base << k;
            let p = profit(x);
            if p > best_p {
                best_p = p;
                best_k = k;
            }
        }
        if best_p <= 0.0 || best_p < self.cfg.min_profit {
            return None;
        }

        let mut lo = base << best_k.saturating_sub(1);
        let mut hi = base << (best_k + 1).min(MAX_K);
        let three = U256::from(3u64);
        for _ in 0..self.cfg.size_search_iters {
            if hi <= lo { break; }
            let span = hi - lo;
            let m1 = lo + span / three;
            let m2 = hi - span / three;
            if profit(m1) < profit(m2) { lo = m1; } else { hi = m2; }
        }
        let x_star = lo + (hi - lo) / U256::from(2u64);

        let (out, legs) = tx_decomposer::simulate_cycle_amount_indexed(x_star, routing, pool_idx).ok()?;
        if out <= x_star {
            return None;
        }
        Some(legs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::AnyPool;
    use crate::pools::UniswapV2Pool;
    use crate::engine::Chain;
    use alloy::primitives::{Address, U256};

    fn v2(id: u8, t0: u8, t1: u8, r0: u128, r1: u128) -> AnyPool {
        AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum,
            Address::repeat_byte(id),
            Address::repeat_byte(t0),
            Address::repeat_byte(t1),
            18, 18,
            U256::from(r0), U256::from(r1),
        ))
    }

    #[test]
    fn test_sizes_profitable_triangle() {
        let profit_token = Address::repeat_byte(1); // token A
        let pools = vec![
            v2(1, 1, 2, 1_000_000_000_000_000_000_000u128, 1_050_000_000_000_000_000_000u128),
            v2(2, 2, 3, 1_000_000_000_000_000_000_000u128, 1_050_000_000_000_000_000_000u128),
            v2(3, 3, 1, 1_000_000_000_000_000_000_000u128, 1_050_000_000_000_000_000_000u128),
        ];
        let solver = LoopSolver::new(&pools, profit_token, LoopSolverConfig::default());
        let sol = solver.solve();
        assert!(!sol.cycles.is_empty(), "expected a sized cycle");
        let cyc = &sol.cycles[0];
        assert_eq!(cyc.first().unwrap().token_in, profit_token);
        assert_eq!(cyc.last().unwrap().token_out, profit_token);
        assert!(cyc[0].amount_in > U256::ZERO);
    }

    #[test]
    fn test_no_arbitrage_returns_empty() {
        let profit_token = Address::repeat_byte(1);
        let pools = vec![
            v2(1, 1, 2, 1_000_000_000_000_000_000_000u128, 1_000_000_000_000_000_000_000u128),
            v2(2, 2, 1, 1_000_000_000_000_000_000_000u128, 1_000_000_000_000_000_000_000u128),
        ];
        let solver = LoopSolver::new(&pools, profit_token, LoopSolverConfig::default());
        assert!(solver.solve().cycles.is_empty());
    }
}
