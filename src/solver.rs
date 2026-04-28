//! Marginal Price Optimization Solver.
//!
//! Based on: "Marginal Price Optimization: A new framework for arbitrage and routing in AMM driven markets"
//! https://arxiv.org/html/2502.08258v1

use ethers::prelude::*;
use std::collections::{HashMap, HashSet};
use nalgebra::{DMatrix, DVector};
use crate::pool::Pool;
use crate::errors::ArlandaError;

#[derive(Debug, Clone)]
pub struct TradeInstruction {
    pub pool_id: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in: U256,
    pub amount_out: U256,
}

pub struct Solver {
    pub pools: Vec<Box<dyn Pool>>,
    pub tokens: Vec<Address>,
    token_to_idx: HashMap<Address, usize>,
}

#[derive(Debug, Clone)]
pub struct SolverConfig {
    /// Maximum number of Newton-Raphson iterations.
    pub max_iterations: usize,
    /// Convergence tolerance for the residual norm.
    pub tolerance: f64,
    /// Step size multiplier. A value of 0.5 is used by default to improve stability
    /// near discontinuities or high-curvature regions common in AMM invariants.
    pub learning_rate: f64,
}

impl Default for SolverConfig {
    fn default() -> Self {
        Self {
            max_iterations: 100,
            tolerance: 1e-4,
            learning_rate: 0.5,
        }
    }
}

impl Solver {
    /// Create a new solver instance with a set of pools.
    /// Returns an error if the pool list is empty.
    pub fn new(pools: Vec<Box<dyn Pool>>) -> Result<Self, ArlandaError> {
        if pools.is_empty() {
            return Err(ArlandaError::InvalidState("pool list cannot be empty".to_string()));
        }

        let mut tokens_set = HashSet::new();
        for pool in &pools {
            let meta = pool.metadata();
            tokens_set.insert(meta.token0);
            tokens_set.insert(meta.token1);
        }

        let mut tokens: Vec<Address> = tokens_set.into_iter().collect();
        tokens.sort();

        let token_to_idx = tokens.iter().enumerate().map(|(i, &t)| (t, i)).collect();

        Ok(Self {
            pools,
            tokens,
            token_to_idx,
        })
    }

    /// Compute the aggregated output for each token given a price vector π.
    pub fn compute_output(&self, prices: &DVector<f64>) -> Result<DVector<f64>, ArlandaError> {
        let mut total_output = DVector::zeros(self.tokens.len());

        for pool in &self.pools {
            let meta = pool.metadata();
            let idx0 = *self.token_to_idx.get(&meta.token0)
                .ok_or_else(|| ArlandaError::Internal("token0 not found in index".to_string()))?;
            let idx1 = *self.token_to_idx.get(&meta.token1)
                .ok_or_else(|| ArlandaError::Internal("token1 not found in index".to_string()))?;

            let p0 = *prices.get(idx0)
                .ok_or_else(|| ArlandaError::Internal("price index out of bounds (token0)".to_string()))?;
            let p1 = *prices.get(idx1)
                .ok_or_else(|| ArlandaError::Internal("price index out of bounds (token1)".to_string()))?;

            let (delta0, delta1) = pool.compute_delta(p0, p1);

            total_output[idx0] += delta0;
            total_output[idx1] += delta1;
        }

        Ok(total_output)
    }

    pub fn compute_residuals(&self, prices: &DVector<f64>, target_token_idx: usize) -> Result<DVector<f64>, ArlandaError> {
        let output = self.compute_output(prices)?;
        let mut residuals = Vec::with_capacity(self.tokens.len() - 1);
        for i in 0..self.tokens.len() {
            if i == target_token_idx {
                continue;
            }
            residuals.push(output[i]);
        }
        Ok(DVector::from_vec(residuals))
    }

    pub fn compute_jacobian(&self, log_prices: &DVector<f64>, target_token_idx: usize) -> Result<DMatrix<f64>, ArlandaError> {
        let n = log_prices.len();
        let mut jacobian = DMatrix::zeros(n, n);

        for j in 0..n {
            let h = 1e-6 * (1.0 + log_prices[j].abs());
            let mut lp_plus = log_prices.clone();
            lp_plus[j] += h;
            let res_plus = self.compute_residuals(&self.get_full_prices(&lp_plus, target_token_idx), target_token_idx)?;

            let mut lp_minus = log_prices.clone();
            lp_minus[j] -= h;
            let res_minus = self.compute_residuals(&self.get_full_prices(&lp_minus, target_token_idx), target_token_idx)?;

            let col = (res_plus - res_minus) / (2.0 * h);
            for i in 0..n {
                jacobian[(i, j)] = col[i];
            }
        }

        for i in 0..n {
            jacobian[(i, i)] += 1e-7; // Regularization
        }

        Ok(jacobian)
    }

    fn get_full_prices(&self, log_prices: &DVector<f64>, target_token_idx: usize) -> DVector<f64> {
        let mut full_prices = DVector::zeros(self.tokens.len());
        let mut k = 0;
        for i in 0..self.tokens.len() {
            if i == target_token_idx {
                full_prices[i] = 1.0;
            } else {
                full_prices[i] = log_prices[k].exp();
                k += 1;
            }
        }
        full_prices
    }

    /// Solve for arbitrage-free prices using Newton-Raphson.
    pub fn newton_raphson(&self, target_token: Address, config: SolverConfig) -> Result<DVector<f64>, ArlandaError> {
        let target_idx = *self.token_to_idx.get(&target_token).ok_or_else(|| ArlandaError::Internal("target token not found".to_string()))?;
        let n = self.tokens.len() - 1;
        if n == 0 {
            return Ok(DVector::from_element(1, 1.0));
        }

        let mut log_prices = DVector::zeros(n);

        for _ in 0..config.max_iterations {
            let full_prices = self.get_full_prices(&log_prices, target_idx);
            let residuals = self.compute_residuals(&full_prices, target_idx)?;

            if residuals.norm() < config.tolerance {
                return Ok(full_prices);
            }

            let jacobian = self.compute_jacobian(&log_prices, target_idx)?;
            let step = jacobian.lu().solve(&residuals).ok_or_else(|| ArlandaError::SolverError("singular jacobian".to_string()))?;

            log_prices -= step * config.learning_rate;
        }

        Err(ArlandaError::SolverError("Newton-Raphson failed to converge".to_string()))
    }

    /// Extract trade instructions from the optimal price vector.
    pub fn extract_arbitrage(&self, prices: &DVector<f64>) -> Result<Vec<TradeInstruction>, ArlandaError> {
        let mut instructions = Vec::new();
        for pool in &self.pools {
            let meta = pool.metadata();
            let idx0 = *self.token_to_idx.get(&meta.token0)
                .ok_or_else(|| ArlandaError::Internal("token0 not found in index".to_string()))?;
            let idx1 = *self.token_to_idx.get(&meta.token1)
                .ok_or_else(|| ArlandaError::Internal("token1 not found in index".to_string()))?;
            let p0 = *prices.get(idx0)
                .ok_or_else(|| ArlandaError::Internal("price index out of bounds (token0)".to_string()))?;
            let p1 = *prices.get(idx1)
                .ok_or_else(|| ArlandaError::Internal("price index out of bounds (token1)".to_string()))?;

            let (delta0, delta1) = pool.compute_delta(p0, p1);

            if !delta0.is_finite() || !delta1.is_finite() {
                continue;
            }

            if delta0 > 1.0 && delta1 < -1.0 {
                instructions.push(TradeInstruction {
                    pool_id: meta.id, token_in: meta.token0, token_out: meta.token1,
                    amount_in: U256::from(delta0.clamp(0.0, u128::MAX as f64) as u128),
                    amount_out: U256::from((-delta1).clamp(0.0, u128::MAX as f64) as u128),
                });
            } else if delta1 > 1.0 && delta0 < -1.0 {
                instructions.push(TradeInstruction {
                    pool_id: meta.id, token_in: meta.token1, token_out: meta.token0,
                    amount_in: U256::from(delta1.clamp(0.0, u128::MAX as f64) as u128),
                    amount_out: U256::from((-delta0).clamp(0.0, u128::MAX as f64) as u128),
                });
            }
        }
        Ok(instructions)
    }
}
