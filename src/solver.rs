use ethers_core::types::{Address, U256};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use crate::pool::Pool;
use crate::errors::ArlandaError;

#[derive(Clone, Debug)]
pub struct SwapStep {
    pub pool_id: Address,
    pub token_in: Address,
    pub token_out: Address,
}

#[derive(Clone, Debug)]
pub struct ArbitragePath {
    pub steps: Vec<SwapStep>,
}

pub struct Solver {
    pub pools: Vec<Arc<dyn Pool>>,
    pub token_graph: HashMap<Address, Vec<usize>>, // token -> indices in self.pools
}

impl Solver {
    pub fn new(pools: Vec<Arc<dyn Pool>>) -> Self {
        let mut token_graph: HashMap<Address, Vec<usize>> = HashMap::new();
        for (idx, pool) in pools.iter().enumerate() {
            let meta = pool.metadata();
            token_graph.entry(meta.token0).or_default().push(idx);
            token_graph.entry(meta.token1).or_default().push(idx);
        }
        Self { pools, token_graph }
    }

    pub fn find_cycles(&self, start_token: Address, max_hops: usize) -> Vec<ArbitragePath> {
        let mut paths = Vec::new();
        let mut current_path = Vec::new();
        let mut visited_pools = HashSet::new();

        self.dfs(
            start_token,
            start_token,
            max_hops,
            &mut current_path,
            &mut visited_pools,
            &mut paths,
        );

        paths
    }

    fn dfs(
        &self,
        current_token: Address,
        target_token: Address,
        hops_left: usize,
        current_path: &mut Vec<SwapStep>,
        visited_pools: &mut HashSet<Address>,
        paths: &mut Vec<ArbitragePath>,
    ) {
        if hops_left == 0 {
            return;
        }

        if let Some(pool_indices) = self.token_graph.get(&current_token) {
            for &idx in pool_indices {
                let pool = &self.pools[idx];
                let meta = pool.metadata();

                if visited_pools.contains(&meta.id) {
                    continue;
                }

                let token_out = if meta.token0 == current_token {
                    meta.token1
                } else {
                    meta.token0
                };

                let step = SwapStep {
                    pool_id: meta.id,
                    token_in: current_token,
                    token_out,
                };

                current_path.push(step);
                visited_pools.insert(meta.id);

                if token_out == target_token {
                    paths.push(ArbitragePath {
                        steps: current_path.clone(),
                    });
                } else {
                    self.dfs(
                        token_out,
                        target_token,
                        hops_left - 1,
                        current_path,
                        visited_pools,
                        paths,
                    );
                }

                visited_pools.remove(&meta.id);
                current_path.pop();
            }
        }
    }

    pub fn simulate_path(&self, path: &ArbitragePath, amount_in: U256) -> Result<U256, ArlandaError> {
        let mut current_amount = amount_in;
        for step in &path.steps {
            let pool = self.pools.iter().find(|p| p.metadata().id == step.pool_id)
                .ok_or_else(|| ArlandaError::Solver("Pool not found".to_string()))?;

            let quote = pool.quote_swap(step.token_in, step.token_out, current_amount)
                .map_err(ArlandaError::Pool)?;

            current_amount = quote.amount_out;
        }
        Ok(current_amount)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pools::UniswapV2Pool;

    fn addr(n: u8) -> Address {
        let mut bytes = [0u8; 20];
        bytes[19] = n;
        Address::from(bytes)
    }

    #[test]
    fn test_find_cycles() {
        let p1 = Arc::new(UniswapV2Pool::new(addr(10), addr(1), addr(2), U256::from(1000), U256::from(1000)));
        let p2 = Arc::new(UniswapV2Pool::new(addr(11), addr(2), addr(1), U256::from(1000), U256::from(1000)));

        let solver = Solver::new(vec![p1, p2]);
        let cycles = solver.find_cycles(addr(1), 2);

        assert_eq!(cycles.len(), 2); // (1->2->1) and (1->2->1) from both pools since they are same pair
    }

    #[test]
    fn test_simulate_path() {
        let p1 = Arc::new(UniswapV2Pool::new(addr(10), addr(1), addr(2), U256::from(1000000), U256::from(1000000)));
        let p2 = Arc::new(UniswapV2Pool::new(addr(11), addr(2), addr(1), U256::from(1000000), U256::from(1000000)));

        let solver = Solver::new(vec![p1, p2]);
        let path = ArbitragePath {
            steps: vec![
                SwapStep { pool_id: addr(10), token_in: addr(1), token_out: addr(2) },
                SwapStep { pool_id: addr(11), token_in: addr(2), token_out: addr(1) },
            ]
        };

        let amount_out = solver.simulate_path(&path, U256::from(1000)).unwrap();
        assert!(amount_out < U256::from(1000)); // due to fees
    }

    #[test]
    fn test_find_cycles_complex() {
        // 1 -> 2 -> 3 -> 1
        let p1 = Arc::new(UniswapV2Pool::new(addr(10), addr(1), addr(2), U256::from(1000), U256::from(1000)));
        let p2 = Arc::new(UniswapV2Pool::new(addr(11), addr(2), addr(3), U256::from(1000), U256::from(1000)));
        let p3 = Arc::new(UniswapV2Pool::new(addr(12), addr(3), addr(1), U256::from(1000), U256::from(1000)));

        let solver = Solver::new(vec![p1, p2, p3]);
        let cycles = solver.find_cycles(addr(1), 3);

        // Should find 1 cycle of length 3 (1->2->3->1)
        let cycle_len_3 = cycles.iter().find(|c| c.steps.len() == 3);
        assert!(cycle_len_3.is_some());
    }

    #[test]
    fn test_find_cycles_max_hops() {
        let p1 = Arc::new(UniswapV2Pool::new(addr(10), addr(1), addr(2), U256::from(1000), U256::from(1000)));
        let p2 = Arc::new(UniswapV2Pool::new(addr(11), addr(2), addr(3), U256::from(1000), U256::from(1000)));
        let p3 = Arc::new(UniswapV2Pool::new(addr(12), addr(3), addr(1), U256::from(1000), U256::from(1000)));

        let solver = Solver::new(vec![p1, p2, p3]);

        // max_hops = 2, can't complete 1->2->3->1
        let cycles = solver.find_cycles(addr(1), 2);
        assert_eq!(cycles.len(), 0);
    }

    #[test]
    fn test_find_cycles_no_cycles() {
        let p1 = Arc::new(UniswapV2Pool::new(addr(10), addr(1), addr(2), U256::from(1000), U256::from(1000)));
        let p2 = Arc::new(UniswapV2Pool::new(addr(11), addr(2), addr(3), U256::from(1000), U256::from(1000)));

        let solver = Solver::new(vec![p1, p2]);
        let cycles = solver.find_cycles(addr(1), 3);
        assert_eq!(cycles.len(), 0);
    }

    #[test]
    fn test_solver_empty() {
        let solver = Solver::new(vec![]);
        let cycles = solver.find_cycles(addr(1), 3);
        assert_eq!(cycles.len(), 0);
    }

    #[test]
    fn test_simulate_path_not_found() {
        let solver = Solver::new(vec![]);
        let path = ArbitragePath {
            steps: vec![SwapStep { pool_id: addr(10), token_in: addr(1), token_out: addr(2) }]
        };
        let res = solver.simulate_path(&path, U256::from(100));
        assert!(res.is_err());
    }

    #[test]
    fn test_find_cycles_multiple_starts() {
        let p1 = Arc::new(UniswapV2Pool::new(addr(10), addr(1), addr(2), U256::from(1000), U256::from(1000)));
        let p2 = Arc::new(UniswapV2Pool::new(addr(11), addr(2), addr(1), U256::from(1000), U256::from(1000)));

        let solver = Solver::new(vec![p1, p2]);

        let cycles1 = solver.find_cycles(addr(1), 2);
        let cycles2 = solver.find_cycles(addr(2), 2);

        assert_eq!(cycles1.len(), 2);
        assert_eq!(cycles2.len(), 2);
    }
}
