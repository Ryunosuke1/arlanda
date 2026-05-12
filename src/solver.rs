//! Marginal Price Optimization Solver.
//!
//! Based on: "Marginal Price Optimization: A new framework for arbitrage and routing in AMM driven markets"
//! https://arxiv.org/html/2502.08258v1

use alloy::primitives::{Address, U256};
use std::collections::{HashMap, HashSet, VecDeque};
use nalgebra::{DMatrix, DVector};
use sprs::{CsMat};
use alloy::providers::Provider;
use alloy::sol;
use serde::Serialize;
use crate::pool::AnyPool;
use crate::errors::ArlandaError;
use crate::accelerator::wgpu_backend::WgpuAccelerator;
use crate::accelerator::GpuPool;
use crate::constants;
use rayon::prelude::*;
use alloy::sol_types::SolCall;

#[cfg(feature = "ipopt-solver")]
use ipopt::{BasicProblem, ConstrainedProblem, Index, Ipopt, Number, SolveStatus};

// ABI for Chainlink Feed Registry
sol! {
    #[sol(rpc)]
    interface IChainlinkFeedRegistry {
        function latestRoundData(address base, address quote) external view returns (
            uint80 roundId,
            int256 answer,
            uint256 startedAt,
            uint256 updatedAt,
            uint80 answeredInRound
        );
        function decimals(address base, address quote) external view returns (uint8);
    }
}

// ABI for Uniswap V3 Pool and Factory
sol! {
    #[sol(rpc)]
    interface IUniswapV3Pool {
        function observe(uint32[] calldata secondsAgos)
            external
            view
            returns (int56[] memory tickCumulatives, uint160[] memory secondsPerLiquidityCumulativeX128s);
        function token0() external view returns (address);
        function token1() external view returns (address);
    }

    #[sol(rpc)]
    interface IUniswapV3Factory {
        function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address);
    }
}

// ABI for Multicall3
sol! {
    #[sol(rpc)]
    interface IMulticall3 {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }
        struct Result {
            bool success;
            bytes returnData;
        }
        function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory returnData);
    }
}

#[derive(Debug, Clone)]
pub struct TradeInstruction {
    pub pool_id: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in: U256,
    pub amount_out: U256,
}

pub struct Solver {
    pub pools: Vec<AnyPool>,
    pub tokens: Vec<Address>,
    pub token_to_idx: HashMap<Address, usize>,
    pub scales: Vec<f64>,
    pub accelerator: Option<WgpuAccelerator>,
    pub chain: crate::engine::Chain,
    pub diagnostics: Option<SolverDiagnostics>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SolverConfig {
    /// Maximum number of iterations for the Newton-Raphson solver.
    pub max_iterations: usize,
    /// Convergence tolerance for the residual norm.
    pub tolerance: f64,
    /// Damping factor for the Newton step.
    ///
    /// A value of 0.5 is a conservative default as suggested in Section 4.2
    /// of the Marginal Price Optimization paper to improve stability on levered curves.
    pub learning_rate: f64,
    /// Minimum net value (in profit_token units) for a trade to be included.
    /// Trades with profit below this threshold are filtered as phantom/noise.
    pub min_profit_token_value: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct IterationDiagnostics {
    pub iteration: usize,
    pub residual_norm: f64,
    pub rms_norm: f64,
    pub jacobian_condition_number: f64,
    pub step_norm: f64,
    pub step_max_delta: f64,
    pub step_clipped: bool,
    pub learning_rate: f64,
    pub backtrack_count: usize,
    pub accepted: bool,
    pub top_residuals: Vec<(usize, f64, String)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SolverDiagnostics {
    pub n_tokens: usize,
    pub n_pools: usize,
    pub config: SolverConfig,
    pub iterations: Vec<IterationDiagnostics>,
    pub converged: bool,
    pub final_residual_norm: f64,
}

impl Default for SolverConfig {
    fn default() -> Self {
        Self {
            max_iterations: 100,
            tolerance: 1e-6,
            learning_rate: 0.2,
            min_profit_token_value: 0.001,
        }
    }
}

fn estimate_condition_number(mat: &DMatrix<f64>) -> f64 {
    let svd = mat.clone().svd(true, true);
    let s = svd.singular_values;
    if s.len() < 2 || s[s.len() - 1] <= 0.0 {
        return f64::INFINITY;
    }
    s[0] / s[s.len() - 1]
}

impl Solver {
    /// Get default Chainlink Feed Registry contract address for Ethereum mainnet.
    pub fn get_default_chainlink_feed_registry() -> Address {
        constants::CHAINLINK_FEED_REGISTRY
    }

    /// Get Chainlink USD quote denomination address used by Feed Registry.
    pub fn get_chainlink_usd_quote_address() -> Address {
        constants::CHAINLINK_USD_QUOTE
    }

    pub fn new(pools: Vec<AnyPool>, chain: crate::engine::Chain) -> Result<Self, ArlandaError> {
        if pools.is_empty() {
            return Err(ArlandaError::SolverError("pool list cannot be empty".to_string()));
        }

        let mut tokens_set = HashSet::new();
        for pool in &pools {
            let meta = pool.metadata();
            tokens_set.insert(meta.tokens[0]);
            tokens_set.insert(meta.tokens[1]);
        }

        let mut tokens: Vec<Address> = tokens_set.into_iter().collect();
        tokens.sort();

        let token_to_idx: HashMap<Address, usize> = tokens.iter().enumerate().map(|(i, &t)| (t, i)).collect();

        let mut scales = vec![0.0; tokens.len()];
        for pool in &pools {
            let meta = pool.metadata();
            let idx0 = token_to_idx[&meta.tokens[0]];
            let idx1 = token_to_idx[&meta.tokens[1]];

            let (r0, r1) = pool.reserves();
            scales[idx0] += crate::pool::u256_to_f64(r0);
            scales[idx1] += crate::pool::u256_to_f64(r1);
        }
        
        for s in scales.iter_mut() {
            if *s < 1.0 { *s = 1.0; }
        }

        Ok(Self {
            pools,
            tokens,
            token_to_idx,
            scales,
            accelerator: None,
            chain,
            diagnostics: None,
        })
    }

    /// Enable WGPU acceleration for this solver.
    pub async fn enable_acceleration(&mut self) -> Result<(), ArlandaError> {
        self.accelerator = Some(WgpuAccelerator::new().await?);
        Ok(())
    }

    fn pools_to_gpu(&self) -> Vec<GpuPool> {
        self.pools.iter().map(|p| {
            let meta = p.metadata();
            let (r0, r1) = p.reserves();
            GpuPool {
                pool_type: match meta.dex_type {
                    crate::pool::DexType::UniswapV2 => 0,
                    crate::pool::DexType::Curve => 1,
                    crate::pool::DexType::UniswapV3 => 2,
                    _ => 99, // Unknown
                },
                token0_idx: self.token_to_idx[&meta.tokens[0]] as u32,
                token1_idx: self.token_to_idx[&meta.tokens[1]] as u32,
                fee_bps: meta.fee_bps,
                reserve0: match p {
                    crate::pool::AnyPool::UniswapV3(v3) => v3.liquidity as f32,
                    _ => crate::pool::u256_to_f64(r0) as f32,
                },
                reserve1: crate::pool::u256_to_f64(r1) as f32,
                extra_param: match p {
                    crate::pool::AnyPool::Curve(c) => c.amp as f32,
                    crate::pool::AnyPool::UniswapV3(v3) => (crate::pool::u256_to_f64(v3.sqrt_price_x96) / 2.0f64.powi(96)) as f32,
                    _ => 0.0,
                },
                padding: 0,
            }
        }).collect()
    }

    /// Compute the aggregated output for each token given a price vector π.
    pub fn compute_output(&self, prices: &DVector<f64>) -> Result<DVector<f64>, ArlandaError> {
        let mut total_output = DVector::zeros(self.tokens.len());

        for pool in &self.pools {
            let meta = pool.metadata();
            let idx0 = *self.token_to_idx.get(&meta.tokens[0]).ok_or_else(|| ArlandaError::Internal("token0 not found".to_string()))?;
            let idx1 = *self.token_to_idx.get(&meta.tokens[1]).ok_or_else(|| ArlandaError::Internal("token1 not found".to_string()))?;

            let p0 = prices[idx0];
            let p1 = prices[idx1];

            let (delta0, delta1) = pool.compute_delta(p0, p1);

            let (r0, r1) = pool.reserves();
            let r0_f = crate::pool::u256_to_f64(r0);
            let r1_f = crate::pool::u256_to_f64(r1);

            if delta0.abs() > r0_f * 2.0 || delta1.abs() > r1_f * 2.0 {
                tracing::debug!("Pool produced extreme delta (uncapped): id={:?}, d0={:.4e}, d1={:.4e}, p0={:.4e}, p1={:.4e}", 
                    meta.id, delta0, delta1, p0, p1);
            }

            total_output[idx0] += delta0;
            total_output[idx1] += delta1;
        }

        Ok(total_output)
    }

    pub async fn batch_compute_residuals(&self, price_vectors: &[DVector<f64>], target_token_idx: usize) -> Result<Vec<DVector<f64>>, ArlandaError> {
        if price_vectors.is_empty() { return Ok(vec![]); }

        if let Some(acc) = &self.accelerator {
            let gpu_pools = self.pools_to_gpu();
            let mut flat_prices = Vec::with_capacity(price_vectors.len() * self.tokens.len());
            for pv in price_vectors {
                for &p in pv.iter() {
                    flat_prices.push(p as f32);
                }
            }

            let res_f32_batches = acc.batch_compute_residuals(&gpu_pools, &flat_prices, self.tokens.len()).await?;
            
            let mut results = Vec::with_capacity(price_vectors.len());
            for (res_f32, pv) in res_f32_batches.iter().zip(price_vectors.iter()) {
                let mut residuals = Vec::with_capacity(self.tokens.len() - 1);
                for i in 0..self.tokens.len() {
                    if i == target_token_idx { continue; }
                    let scale = self.scales[i].max(1.0);
                    residuals.push((res_f32[i] as f64 * pv[i] / scale).asinh());
                }
                results.push(DVector::from_vec(residuals));
            }
            return Ok(results);
        }

        // CPU Parallel Fallback: Use Rayon for parallelizing across price vectors
        let results: Vec<DVector<f64>> = price_vectors
            .par_iter()
            .map(|pv| {
                let output = self.compute_output(pv).unwrap_or_else(|_| DVector::zeros(self.tokens.len()));
                let mut residuals = Vec::with_capacity(self.tokens.len() - 1);
                for i in 0..self.tokens.len() {
                    if i == target_token_idx { continue; }
                    let scale = self.scales[i].max(1.0);
                    residuals.push((output[i] * pv[i] / scale).asinh());
                }
                DVector::from_vec(residuals)
            })
            .collect();

        Ok(results)
    }

    pub async fn compute_residuals(&self, prices: &DVector<f64>, target_token_idx: usize) -> Result<DVector<f64>, ArlandaError> {
        let res = self.batch_compute_residuals(&[prices.clone()], target_token_idx).await?;
        Ok(res[0].clone())
    }

    pub async fn compute_jacobian(&self, log_prices: &DVector<f64>, target_token_idx: usize) -> Result<DMatrix<f64>, ArlandaError> {
        let n = log_prices.len();
        let mut jacobian = DMatrix::zeros(n, n);

        // Prepare a batch of 2*n price vectors for finite differences
        let mut price_vectors = Vec::with_capacity(2 * n);
        let mut h_values = Vec::with_capacity(n);

        for j in 0..n {
            let h = Self::log_price_fd_step(log_prices[j]);
            h_values.push(h);

            let mut lp_plus = log_prices.clone();
            lp_plus[j] += h;
            price_vectors.push(self.get_full_prices(&lp_plus, target_token_idx));

            let mut lp_minus = log_prices.clone();
            lp_minus[j] -= h;
            price_vectors.push(self.get_full_prices(&lp_minus, target_token_idx));
        }

        // Evaluate all price vectors in one or more batches on GPU
        let all_residuals = self.batch_compute_residuals(&price_vectors, target_token_idx).await?;

        for j in 0..n {
            let res_plus = &all_residuals[2 * j];
            let res_minus = &all_residuals[2 * j + 1];
            let h = h_values[j];

            let col = (res_plus - res_minus) / (2.0 * h);
            for i in 0..n {
                jacobian[(i, j)] = col[i];
            }
        }

        // Use median instead of mean to prevent massive outlier diagonals from ruining regularization
        let mut diags: Vec<f64> = (0..n).map(|i| jacobian[(i, i)].abs()).collect();
        diags.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let median_abs_diag = if n > 0 { diags[n / 2] } else { 1.0 };
        let lambda = (0.01 * median_abs_diag.max(1e-10)).max(1e-6);
        for i in 0..n {
            jacobian[(i, i)] += lambda;
        }
        tracing::info!("  Jacobian regularization lambda={:.4e}, median_diag={:.4e}, cond_estimate={:.4e}",
            lambda, median_abs_diag, estimate_condition_number(&jacobian));

        Ok(jacobian)
    }

    pub fn get_full_prices(&self, log_prices: &DVector<f64>, target_token_idx: usize) -> DVector<f64> {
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

    /// Finite-difference step for log-price Jacobian columns (`compute_jacobian` style).
    fn log_price_fd_step(log_v: f64) -> f64 {
        1e-7 * (1.0 + log_v.abs())
    }

    /// Build full linear price vector from free log-prices (CPU, no async).
    pub fn full_prices_from_log_slice(
        &self,
        log_prices: &[f64],
        target_token_idx: usize,
    ) -> Result<DVector<f64>, ArlandaError> {
        let n_free = self.tokens.len().saturating_sub(1);
        if log_prices.len() != n_free {
            return Err(ArlandaError::SolverError("log_prices length mismatch".to_string()));
        }
        let mut full_prices = DVector::zeros(self.tokens.len());
        let mut k = 0usize;
        for i in 0..self.tokens.len() {
            if i == target_token_idx {
                full_prices[i] = 1.0;
            } else {
                full_prices[i] = log_prices[k].exp();
                k += 1;
            }
        }
        Ok(full_prices)
    }

    /// Asinh-scaled residuals from log-prices alone (CPU, no RPC / GPU batching).
    pub fn residual_from_log_prices_sync(
        &self,
        log_prices: &[f64],
        target_token_idx: usize,
    ) -> Result<Vec<f64>, ArlandaError> {
        let full_prices = self.full_prices_from_log_slice(log_prices, target_token_idx)?;
        let output = self.compute_output(&full_prices)?;
        let mut residuals = Vec::with_capacity(self.tokens.len().saturating_sub(1));
        for i in 0..self.tokens.len() {
            if i == target_token_idx {
                continue;
            }
            let scale = self.scales[i].max(1.0);
            residuals.push((output[i] * full_prices[i] / scale).asinh());
        }
        Ok(residuals)
    }

    /// Fetch prices from Uniswap V3 TWAP (Time-Weighted Average Price).
    ///
    /// Attempts to query USDC-denominated pools for each token to derive TWAP prices
    /// over a 30-minute window.
    ///
    /// Returns a map of token addresses to prices in USD.
    /// If a token cannot be queried, it is skipped (per-token error handling).
    async fn fetch_twap_from_uniswap_v3<P: Provider>(
        &self,
        provider: &P,
        usdc_token: Address,
    ) -> Result<HashMap<Address, f64>, ArlandaError> {
        let mut prices: HashMap<Address, f64> = HashMap::new();
        prices.insert(usdc_token, 1.0);

        let factory_address: Address = "0x1F98431c8aD98523631AE4a59f267346ea31F984".parse().unwrap();
        let multicall_address: Address = "0xcA11bde05977b3631167028862bE2a173976CA11".parse().unwrap();
        let multicall = IMulticall3::new(multicall_address, provider);

        // Stage 1: Find pool addresses (Token-USDC) using multiple fee tiers
        let mut get_pool_calls = Vec::new();
        let mut tokens_to_query = Vec::new();
        let tiers = vec![500u32, 3000u32, 10000u32];

        for &token in &self.tokens {
            if token == usdc_token { continue; }
            for &fee in &tiers {
                tokens_to_query.push((token, fee));
                get_pool_calls.push(IMulticall3::Call3 {
                    target: factory_address,
                    allowFailure: true,
                    callData: IUniswapV3Factory::getPoolCall { tokenA: token, tokenB: usdc_token, fee: fee.try_into().unwrap() }.abi_encode().into(),
                });
            }
        }

        if get_pool_calls.is_empty() { return Ok(prices); }

        let mut pool_results = Vec::new();
        for chunk in get_pool_calls.chunks(100) {
            let res = multicall.aggregate3(chunk.to_vec()).call().await
                .map_err(|e| ArlandaError::RpcError(format!("V3 Factory Multicall failed: {}", e)))?;
            pool_results.extend(res);
        }

        // Stage 2: Call observe([1800, 0]) on found pools
        let mut observe_calls = Vec::new();
        let mut pool_info = Vec::new();

        for (i, res) in pool_results.iter().enumerate() {
            if !res.success || res.returnData.len() < 32 { continue; }
            let pool_addr = Address::from_slice(&res.returnData[12..32]);
            if pool_addr.is_zero() { continue; }

            let (token, _fee) = tokens_to_query[i];
            // We need to know token decimals to normalize the price later
            // For now, we'll try to find decimals in our pool list or use 18 as default
            let mut decimals = 18u8;
            for pool in &self.pools {
                let meta = pool.metadata();
                if meta.tokens[0] == token { decimals = meta.token0_decimals; break; }
                if meta.tokens[1] == token { decimals = meta.token1_decimals; break; }
            }

            pool_info.push((token, token < usdc_token, decimals));
            observe_calls.push(IMulticall3::Call3 {
                target: pool_addr,
                allowFailure: true,
                callData: IUniswapV3Pool::observeCall { secondsAgos: vec![1800, 0] }.abi_encode().into(),
            });
        }

        if observe_calls.is_empty() { return Ok(prices); }

        let mut twap_results = Vec::new();
        for chunk in observe_calls.chunks(100) {
            let res = multicall.aggregate3(chunk.to_vec()).call().await
                .map_err(|e| ArlandaError::RpcError(format!("V3 Observe Multicall failed: {}", e)))?;
            twap_results.extend(res);
        }

        for (i, res) in twap_results.iter().enumerate() {
            if !res.success { continue; }
            if let Ok(obs) = IUniswapV3Pool::observeCall::abi_decode_returns(&res.returnData) {
                let tick_0 = i128::try_from(obs.tickCumulatives[0]).unwrap_or(0);
                let tick_1 = i128::try_from(obs.tickCumulatives[1]).unwrap_or(0);
                let tick_diff = (tick_1 - tick_0) / 1800;
                let price_0_to_1 = 1.0001_f64.powi(tick_diff as i32);
                
                let (token, is_token0, decimals) = pool_info[i];
                let mut price = if is_token0 { price_0_to_1 } else { 1.0 / price_0_to_1 };
                
                // Normalize for decimals: human_price = raw_price * 10^(token_decimals - usdc_decimals)
                // where usdc_decimals = 6.
                let usdc_decimals = 6i32;
                price *= 10.0f64.powi(decimals as i32 - usdc_decimals);

                if price.is_finite() && price > 0.0 {
                    prices.insert(token, price);
                }
            }
        }

        Ok(prices)
    }

    /// Fetch prices from Chainlink Feed Registry.
    ///
    /// Attempts to query `latestRoundData(base, quote)` from Feed Registry
    /// for each token's USD price.
    ///
    /// Returns a map of token addresses to prices in USD.
    /// If a feed cannot be queried, that token is skipped.
    async fn fetch_price_from_chainlink_registry<P: Provider>(
        &self,
        provider: &P,
        registry_address: Address,
        quote_address: Address,
        tokens: &[Address],
    ) -> Result<HashMap<Address, f64>, ArlandaError> {
        let mut prices: HashMap<Address, f64> = HashMap::new();
        let _registry = IChainlinkFeedRegistry::new(registry_address, provider);
        let multicall_address: Address = "0xcA11bde05977b3631167028862bE2a173976CA11".parse().unwrap();
        let multicall = IMulticall3::new(multicall_address, provider);

        for chunk in tokens.chunks(100) {
            let mut calls = Vec::with_capacity(chunk.len() * 2);
            for &token in chunk {
                use alloy::sol_types::SolCall;
                // Call 1: latestRoundData
                calls.push(IMulticall3::Call3 {
                    target: registry_address,
                    allowFailure: true,
                    callData: IChainlinkFeedRegistry::latestRoundDataCall { base: token, quote: quote_address }.abi_encode().into(),
                });
                // Call 2: decimals
                calls.push(IMulticall3::Call3 {
                    target: registry_address,
                    allowFailure: true,
                    callData: IChainlinkFeedRegistry::decimalsCall { base: token, quote: quote_address }.abi_encode().into(),
                });
            }

            match multicall.aggregate3(calls).call().await {
                Ok(results) => {
                    for (i, &token) in chunk.iter().enumerate() {
                        let res_data = &results[i * 2];
                        let res_decimals = &results[i * 2 + 1];

                        if res_data.success && res_decimals.success {
                            use alloy::sol_types::SolCall;
                            if let Ok(round_data) = IChainlinkFeedRegistry::latestRoundDataCall::abi_decode_returns(&res_data.returnData) {
                                let decimals = IChainlinkFeedRegistry::decimalsCall::abi_decode_returns(&res_decimals.returnData).unwrap_or(8);
                                
                                if round_data.answer.is_positive() {
                                    let answer_f = i128::try_from(round_data.answer).unwrap_or(0) as f64;
                                    let price = answer_f / 10_f64.powi(decimals as i32);
                                    if price.is_finite() && price > 0.0 {
                                        prices.insert(token, price);
                                    }
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("Multicall failed for chunk: {}", e);
                }
            }
        }

        Ok(prices)
    }

    /// Fetch initial log-prices with a 3-stage fallback strategy:
    /// 1. Uniswap V3 TWAP (observe for 30-min price)
    /// 2. Chainlink price feeds (latestRoundData)
    /// 3. Zero initialization (slow but safe convergence)
    ///
    /// This method is per-token resilient: if one token fails at stage N,
    /// it tries stage N+1 for that token only. Other tokens proceed independently.
    pub async fn fetch_initial_log_prices_with_fallback<P: Provider>(
        &mut self,
        provider: &P,
        chainlink_registry: Address,
        target_token: Address,
    ) -> Result<DVector<f64>, ArlandaError> {
        let mut final_prices: HashMap<Address, f64> = HashMap::new();

        // Stage 1: Try V3 TWAP
        let config = constants::get_config(self.chain);
        let usdc_token = config.usdc;
        match self.fetch_twap_from_uniswap_v3(provider, usdc_token).await {
            Ok(v3_prices) => {
                for (&token, price) in &v3_prices {
                    if price.is_finite() && *price > 0.0 {
                        final_prices.insert(token, *price);
                    }
                }
            }
            Err(e) => {
                tracing::warn!("V3 TWAP fetch failed: {:?}", e);
            }
        }
        
        tracing::info!("Target token {:?} price after V3 TWAP: {:?}", target_token, final_prices.get(&target_token));

        // Stage 2: For any token still missing, try Chainlink
        let tokens_to_fetch: Vec<Address> = self
            .tokens
            .iter()
            .filter(|&t| !final_prices.contains_key(t))
            .copied()
            .collect();

        if !tokens_to_fetch.is_empty() {
            let usd_quote = Self::get_chainlink_usd_quote_address();
            match self
                .fetch_price_from_chainlink_registry(
                    provider,
                    chainlink_registry,
                    usd_quote,
                    &tokens_to_fetch,
                )
                .await
            {
                Ok(cl_prices) => {
                    for (&token, price) in &cl_prices {
                        if price.is_finite() && *price > 0.0 {
                            final_prices.insert(token, *price);
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("Chainlink fetch failed: {:?}", e);
                }
            }
        }
        
        tracing::info!("Target token {:?} price after Chainlink: {:?}", target_token, final_prices.get(&target_token));

        // Final sanity check for target token price.
        // We avoid inserting made-up prices — if the target token has no oracle price,
        // return an error so the solver bails out instead of producing phantom arbitrage.
        if final_prices.get(&target_token).copied().unwrap_or(0.0) <= 0.0 {
            let weth = constants::get_config(self.chain).weth;
            if target_token == weth {
                tracing::warn!("WETH price not found or 0.0! Using fallback 2500.0 USD");
                final_prices.insert(weth, 2500.0);
            } else if target_token == usdc_token {
                final_prices.insert(usdc_token, 1.0);
            } else {
                tracing::error!(
                    "CRITICAL: Target token {:?} price is 0.0 after all stages — no oracle data available. \
                     Refusing to insert fallback price.",
                    target_token
                );
                return Err(ArlandaError::InvalidState(format!(
                    "target token {:?} has no oracle price after V3 TWAP, Chainlink, and BFS propagation",
                    target_token,
                )));
            }
        }

        // Stage 3: Graph-based BFS for price propagation
        // Propagate known prices (V3 TWAP, Chainlink) to all reachable tokens using pools.
        let mut queue: VecDeque<Address> = final_prices.keys().copied().collect();
        let mut visited: HashSet<Address> = final_prices.keys().copied().collect();

        while let Some(current_token) = queue.pop_front() {
            let current_price = final_prices[&current_token];

            // Find all pools connected to this token
            for pool in &self.pools {
                let meta = pool.metadata();
                if meta.tokens[0] == current_token || meta.tokens[1] == current_token {
                    let other_token = if meta.tokens[0] == current_token { meta.tokens[1] } else { meta.tokens[0] };
                    
                    if !visited.contains(&other_token) {
                        // Estimate other_token price using current_token price and pool state
                        let price_other = match pool {
                            AnyPool::UniswapV2(_) | AnyPool::Curve(_) => {
                                let (r0, r1) = pool.reserves();
                                let r0_f = crate::pool::u256_to_f64(r0) / 10.0f64.powi(meta.token0_decimals as i32);
                                let r1_f = crate::pool::u256_to_f64(r1) / 10.0f64.powi(meta.token1_decimals as i32);

                                if meta.tokens[0] == current_token {
                                    // other is token1. price1 = price0 * (r0 / r1)
                                    if r1_f > 0.0 { current_price * (r0_f / r1_f) } else { 0.0 }
                                } else {
                                    // other is token0. price0 = price1 * (r1 / r0)
                                    if r0_f > 0.0 { current_price * (r1_f / r0_f) } else { 0.0 }
                                }
                            },
                            AnyPool::UniswapV3(v3) => {
                                // sqrt_price_x96 = sqrt(token1/token0) * 2^96
                                let p = crate::pool::u256_to_f64(v3.sqrt_price_x96) / 2.0f64.powi(96);
                                // p2 is raw (token1/token0) ratio.
                                // adjusted_p2 = (token1/10^d1) / (token0/10^d0) = p2 * 10^(d0-d1)
                                let p2 = p * p;
                                let adjusted_p2 = p2 * 10.0f64.powi(meta.token0_decimals as i32 - meta.token1_decimals as i32);
                                
                                if meta.tokens[0] == current_token {
                                    // other is token1. price1 = price0 / adjusted_p2
                                    if adjusted_p2 > 0.0 { current_price / adjusted_p2 } else { 0.0 }
                                } else {
                                    // other is token0. price0 = price1 * adjusted_p2
                                    current_price * adjusted_p2
                                }
                            },
                            _ => 0.0,
                        };

                        if price_other > 0.0 && price_other.is_finite() {
                            final_prices.insert(other_token, price_other);
                            visited.insert(other_token);
                            queue.push_back(other_token);
                            tracing::info!("BFS price for {:?}: {:.4e} USD (via {:?}, pool {:?})", 
                                other_token, price_other, current_token, meta.id);
                        }
                    } else {
                        // If already visited, we could potentially update if this pool is "better" (higher liquidity),
                        // but simple BFS usually suffices for initial guess.
                    }
                }
            }
        }

        // Stage 4: Exclude tokens without prices OR with unreliable (near-zero) V2 spot prices
        let min_price_usd = 1e-9;
        let unpriced_tokens: std::collections::HashSet<Address> = self.tokens.iter()
            .filter(|&&t| {
                if !final_prices.contains_key(&t) {
                    return true;
                }
                let price = final_prices[&t];
                if price < min_price_usd {
                    tracing::info!("  Excluding token {:?}: unreliably low price {:.4e} USD", t, price);
                    return true;
                }
                false
            })
            .copied()
            .collect();
        
        if !unpriced_tokens.is_empty() {
            tracing::info!("Excluding {} tokens without reliable oracle prices", unpriced_tokens.len());
            for t in &unpriced_tokens {
                tracing::debug!("  Excluded token: {:?}", t);
            }
            
            // Filter pools: keep only pools where both tokens have prices
            let original_pool_count = self.pools.len();
            self.pools.retain(|pool| {
                let meta = pool.metadata();
                !unpriced_tokens.contains(&meta.tokens[0]) && !unpriced_tokens.contains(&meta.tokens[1])
            });
            tracing::info!("Filtered pools: {} -> {}", original_pool_count, self.pools.len());
            
            // Re-collect remaining tokens and re-calculate scales
            let mut remaining_tokens: std::collections::HashSet<Address> = std::collections::HashSet::new();
            for pool in &self.pools {
                let meta = pool.metadata();
                remaining_tokens.insert(meta.tokens[0]);
                remaining_tokens.insert(meta.tokens[1]);
            }
            
            let mut new_tokens: Vec<Address> = remaining_tokens.into_iter().collect();
            new_tokens.sort(); // Consistent ordering
            self.tokens = new_tokens;
            
            // Re-calculate token_to_idx for the new token set
            self.token_to_idx = self.tokens.iter().enumerate().map(|(i, &t)| (t, i)).collect();
            
            // Re-calculate scales for the new token set
            self.scales = vec![1e-6; self.tokens.len()];
            let token_to_idx_local = &self.token_to_idx;
            for pool in &self.pools {
                let (r0, r1) = pool.reserves();
                let meta = pool.metadata();
                if let Some(&idx0) = token_to_idx_local.get(&meta.tokens[0]) {
                    self.scales[idx0] = self.scales[idx0].max(crate::pool::u256_to_f64(r0));
                }
                if let Some(&idx1) = token_to_idx_local.get(&meta.tokens[1]) {
                    self.scales[idx1] = self.scales[idx1].max(crate::pool::u256_to_f64(r1));
                }
            }
        }

        // Convert to log-price vector (relative to target token)
        let target_price_usd = final_prices.get(&target_token).copied().unwrap_or(1.0);
        tracing::info!("Normalizing initial prices relative to target token {:?} (price: {:.4} USD)", target_token, target_price_usd);
        
        let mut log_prices_vec = Vec::with_capacity(self.tokens.len() - 1);
        if self.tokens.len() < 2 {
            return Ok(DVector::zeros(0));
        }

        for &token in &self.tokens {
            if token == target_token {
                continue;
            }

            // price_relative = price_usd / target_price_usd
            let price_usd = final_prices.get(&token).copied().unwrap_or(1e-12);
            let price_rel = (price_usd / target_price_usd).max(1e-12).min(1e12);
            let v = price_rel.ln().max(-60.0).min(60.0);
            log_prices_vec.push(v);
        }

        let initial_log_vec = DVector::from_vec(log_prices_vec);
        tracing::info!("Initial log-prices calculated. First 5: {:?}", initial_log_vec.iter().take(5).collect::<Vec<_>>());
        Ok(initial_log_vec)
    }

    /// Resolve equilibrium prices using Levenberg-Marquardt, falling back to Newton-Raphson if needed.
    /// If the `ipopt-solver` feature is enabled, it will try IPOPT first.
    pub async fn solve_marginal_prices(
        &mut self,
        target_token: Address,
        config: SolverConfig,
        initial_log_prices: Option<&DVector<f64>>,
    ) -> Result<DVector<f64>, ArlandaError> {
        let n = self.tokens.len() - 1;
        if n == 0 {
            return Ok(DVector::from_element(1, 1.0));
        }

        #[cfg(feature = "ipopt-solver")]
        {
            let target_idx = *self
                .token_to_idx
                .get(&target_token)
                .ok_or_else(|| ArlandaError::Internal("target token not found".to_string()))?;
            match self.solve_marginal_prices_ipopt(target_idx, initial_log_prices, &config) {
                Ok(v) => {
                    let xs = v.as_slice();
                    if self.marginal_ipopt_residual_ok(xs, target_idx, &config) {
                        tracing::info!("Marginal prices: Ipopt solve accepted");
                        return Ok(v);
                    }
                }
                Err(e) => {
                    tracing::warn!("Ipopt marginal solve failed ({}), falling back to LM/Newton", e);
                }
            }
        }

        // --- Solver selection ---
        // Uncomment the desired solver below and comment out the others.
        //
        // Ipopt:       interior-point, robust for constrained systems (needs `ipopt-solver` feature)
        // Levenberg-Marquardt:  default, fast convergence on well-conditioned systems
        // Adam:                gradient-descent, no matrix inversion → robust on ill-conditioned systems
        //                      (Sky fixed-rate, 1:1 wrappers, extreme price ratios)
        //
        // self.adam_solve(target_token, config, initial_log_prices).await
        self.levenberg_marquardt(target_token, config, initial_log_prices).await

    }

    #[cfg(feature = "ipopt-solver")]
    fn solve_marginal_prices_ipopt(
        &self,
        target_idx: usize,
        initial_log_prices: Option<&DVector<f64>>,
        config: &SolverConfig,
    ) -> Result<DVector<f64>, ArlandaError> {
        let n = self.tokens.len() - 1;
        debug_assert!(n > 0);
        let mut x_initial = vec![0.0f64; n];
        if let Some(init) = initial_log_prices {
            if init.len() != n {
                return Err(ArlandaError::SolverError(
                    "initial_log_prices length mismatch".to_string(),
                ));
            }
            for i in 0..n {
                x_initial[i] = init[i].clamp(-60.0, 60.0);
            }
        }

        let nlp = MarginalPriceIpoptNlp {
            solver: self,
            target_idx,
            n_vars: n,
            x_initial,
        };

        let mut ipopt =
            Ipopt::new(nlp).map_err(|e| ArlandaError::SolverError(format!("ipopt init: {:?}", e)))?;
        ipopt.set_option("hessian_approximation", "limited-memory");
        ipopt.set_option("tol", config.tolerance);
        ipopt.set_option("max_iter", config.max_iterations as i32);
        ipopt.set_option("print_level", 0i32);

        let solved = ipopt.solve();
        let status = solved.status;
        let x_sol = solved.solver_data.solution.primal_variables.to_vec();

        let status_ok = matches!(
            status,
            SolveStatus::SolveSucceeded
                | SolveStatus::SolvedToAcceptableLevel
                | SolveStatus::FeasiblePointFound
        );

        if !status_ok {
            return Err(ArlandaError::SolverError(format!("ipopt status: {:?}", status)));
        }

        Ok(DVector::from_vec(x_sol))
    }

    #[cfg(feature = "ipopt-solver")]
    fn marginal_ipopt_residual_ok(&self, log_prices: &[f64], target_idx: usize, config: &SolverConfig) -> bool {
        match self.residual_from_log_prices_sync(log_prices, target_idx) {
            Ok(res) => {
                let nm = DVector::from_vec(res).norm();
                let denom = ((self.tokens.len() - 1).max(1)) as f64;
                let rms = nm / denom.sqrt();
                let ok = rms < config.tolerance * 512.0 && nm.is_finite();
                if !ok {
                    tracing::warn!(
                        "Ipopt primal accepted but RMS residual {:.4e} exceeds relaxed check (tol {:.4e})",
                        rms,
                        config.tolerance
                    );
                }
                ok
            }
            Err(_) => false,
        }
    }

    /// Solve for arbitrage-free prices using Levenberg-Marquardt (LM) with Trust Region Subproblem (TRS) formulation.
    ///
    /// TRS formulation:
    ///   minimize  ‖J·Δp + r‖²  subject to  ‖Δp‖ ≤ Δ
    ///
    /// Solved via Steihaug-Toint Conjugate Gradient:
    /// - Iteratively solves the regularized normal equations (JᵀJ + λI)Δp = -Jᵀr
    ///   using CG without forming JᵀJ explicitly (matrix-free).
    /// - λ is adjusted as 1/Δ, growing as the trust region shrinks.
    /// - Falls back to gradient step if CG detects negative curvature.
    ///
    /// This avoids explicit LU decomposition and adapts automatically:
    ///   - Large Δ → λ small → near-Newton (fast convergence)
    ///   - Small Δ → λ large → near-gradient-descent (robustness)
    pub async fn levenberg_marquardt(
        &mut self,
        target_token: Address,
        config: SolverConfig,
        initial_log_prices: Option<&DVector<f64>>,
    ) -> Result<DVector<f64>, ArlandaError> {
        let target_idx = *self.token_to_idx.get(&target_token).ok_or_else(|| ArlandaError::Internal("target token not found".to_string()))?;
        let n = self.tokens.len() - 1;
        if n == 0 {
            return Ok(DVector::from_element(1, 1.0));
        }

        let mut log_prices = if let Some(init) = initial_log_prices {
            if init.len() != n {
                return Err(ArlandaError::SolverError("initial_log_prices length mismatch".to_string()));
            }
            init.clone()
        } else {
            DVector::zeros(n)
        };

        let mut current_full_prices = self.get_full_prices(&log_prices, target_idx);
        let mut current_residuals = self.compute_residuals(&current_full_prices, target_idx).await?;
        let mut current_norm = current_residuals.norm();
        let initial_norm = current_norm.max(1e-12);

        // Compute initial sparse Jacobian analytically (per-pool FD, O(pools) instead of O(n²))
        let (mut sparse_j, mut precond) = self.compute_jacobian_analytic(&log_prices, target_idx);
        let mut gradient = Self::sparse_jt_times_r(&sparse_j, &current_residuals);
        let mut delta = gradient.norm().max(1e-4).min(1e4);

        let mut converged = false;
        let mut iteration_diagnostics = Vec::new();

        // LM parameters
        let eta = 0.125;          // step acceptance threshold (Nocedal & Wright convention)
        let delta_max = 1e4;      // max trust region radius
        let delta_min = 1e-12;    // min trust region radius (give up)
        let reduction_factor = 0.25;
        let expansion_factor = 2.0;

        for iter in 0..config.max_iterations {
            let rms_norm = (current_norm * current_norm / n as f64).sqrt();
            let rel_norm = current_norm / initial_norm;

            if rms_norm < config.tolerance || rel_norm < config.tolerance {
                tracing::info!("LM-TRS solver converged in {} iterations (RMS norm: {:.4e})", iter, rms_norm);
                converged = true;
                break;
            }

            if delta < delta_min {
                tracing::warn!("LM-TRS trust region collapsed (delta={:.4e}) at iteration {}", delta, iter);
                break;
            }

            // ── Solve TRS subproblem via Steihaug-Toint CG (sparse Jacobian) ──
            let (step, negative_curvature, cg_iters) = {
                let lambda = (1.0 / delta).max(1e-12).min(1e12);
                self.trs_cg_solve(&sparse_j, &precond, &gradient, delta, lambda, n)
            };

            let step_norm = step.norm();

            // ── Compute trial step ──
            let trial_log_prices = (&log_prices - &step)
                .map(|v| v.max(-60.0).min(60.0));
            let trial_full_prices = self.get_full_prices(&trial_log_prices, target_idx);
            let trial_residuals = self.compute_residuals(&trial_full_prices, target_idx).await?;
            let trial_norm = trial_residuals.norm();
            let trial_norm_sq = trial_norm.powi(2);
            let current_norm_sq = current_norm.powi(2);

            // ── Fallback: if step is not descent, try steepest descent ──
            let grad_dot_step = gradient.dot(&step);
            let trial_is_descent = grad_dot_step < 0.0;

            if !trial_is_descent && step_norm > 1e-10 {
                tracing::warn!(
                    "LM-TRS iter {}: gradient·step = {:.4e} (not descent), delta={:.4e}. Trying steepest descent.",
                    iter, grad_dot_step, delta
                );
                let gd_step = gradient.map(|g| -g * 0.001);
                let fallback_log_prices = (&log_prices + &gd_step)
                    .map(|v| v.max(-60.0).min(60.0));
                let fallback_fp = self.get_full_prices(&fallback_log_prices, target_idx);
                let fallback_r = self.compute_residuals(&fallback_fp, target_idx).await?;
                let fallback_norm = fallback_r.norm();
                if fallback_norm < current_norm {
                    tracing::info!(
                        "LM-TRS iter {} steepest descent: norm {:.4e}→{:.4e}",
                        iter, current_norm, fallback_norm
                    );
                    log_prices = fallback_log_prices;
                    current_full_prices = fallback_fp;
                    current_residuals = fallback_r;
                    current_norm = fallback_norm;
                    delta = (delta * expansion_factor).min(delta_max);
                    continue;
                } else {
                    tracing::warn!(
                        "LM-TRS iter {} steepest descent also worse: {:.4e}→{:.4e}",
                        iter, current_norm, fallback_norm
                    );
                }
            }

// Actual vs predicted reduction — both in ||r||^2 scale.
            let actual_reduction_sq = current_norm_sq - trial_norm_sq;

            // Predicted reduction in ||r||^2:
            //   f(x+p) ≈ f(x) + (2*J^T*r)·p + 0.5*p^T*(2*J^T*J + 2λI)*p
            //   Δ ≈ -(2*grad_half·p) - 0.5*p^T*(J^T*J + λI)*p   [grad_half = J^T*r]
            let predicted_reduction = {
                let lambda = (1.0 / delta).max(1e-12);
                let h_step = Solver::sparse_hessian_vec(&sparse_j, &step, lambda);
                let quad_term = step.dot(&h_step);
                let lin_term = -(2.0 * gradient.dot(&step)); // factor-2 for ||r||^2 objective
                lin_term + 0.5 * quad_term
            };

            let rho = if predicted_reduction.abs() > 1e-16 {
                actual_reduction_sq / predicted_reduction
            } else {
                0.0
            };

            // Adaptive acceptance: accept if either:
            // 1. rho > eta (model is trustworthy) — standard Levenberg-Marquardt
            // 2. trial_norm < current_norm (we're actually improving) — adaptive fallback
            let accepted = rho > eta || trial_norm < current_norm;

            if accepted {
                log_prices = trial_log_prices;
                current_full_prices = trial_full_prices;
                current_residuals = trial_residuals;
                current_norm = trial_norm;

                let hit_boundary = step_norm >= 0.99 * delta;
                if !hit_boundary && !negative_curvature && cg_iters < n {
                    delta = (delta * expansion_factor).min(delta_max);
                }

                tracing::debug!(
                    "LM-TRS iter {} accepted: norm {:.4e}→{:.4e}, Δ={:.4e}, ρ={:.4}, cg_iters={}, nnz={}",
                    iter, current_norm, trial_norm, delta, rho, cg_iters, sparse_j.nnz()
                );
            } else {
                delta *= reduction_factor;
                tracing::debug!(
                    "LM-TRS iter {} rejected: trial_norm {:.4e}, Δ→{:.4e}, ρ={:.4}, cg_iters={}",
                    iter, trial_norm, delta, rho, cg_iters
                );
            }

            // Always update Jacobian to avoid stale approximation on rejection paths.
            // For ill-conditioned problems, stale J is the primary cause of divergence.
            (sparse_j, precond) = self.compute_jacobian_analytic(&log_prices, target_idx);
            gradient = Self::sparse_jt_times_r(&sparse_j, &current_residuals);

            // Trust region reset: if delta is collapsing, reset to large value and try
            // steepest descent. This breaks the "death spiral" where delta → 0 with no progress.
            if delta < 1e-8 && step_norm < 1e-6 {
                tracing::warn!(
                    "LM-TRS iter {}: delta={:.4e} near collapse. Resetting to steepest descent.",
                    iter, delta
                );
                let gd_step = gradient.map(|g| -g * 0.01);
                let sd_log_prices = (&log_prices + &gd_step)
                    .map(|v| v.max(-60.0).min(60.0));
                let sd_full_prices = self.get_full_prices(&sd_log_prices, target_idx);
                let sd_residuals = self.compute_residuals(&sd_full_prices, target_idx).await?;
                let sd_norm = sd_residuals.norm();
                if sd_norm < current_norm {
                    tracing::info!(
                        "LM-TRS SD reset: norm {:.4e}→{:.4e}",
                        current_norm, sd_norm
                    );
                    log_prices = sd_log_prices;
                    current_full_prices = sd_full_prices;
                    current_residuals = sd_residuals;
                    current_norm = sd_norm;
                    delta = 1.0;
                    (sparse_j, precond) = self.compute_jacobian_analytic(&log_prices, target_idx);
                    gradient = Self::sparse_jt_times_r(&sparse_j, &current_residuals);
                    continue;
                } else {
                    tracing::warn!(
                        "LM-TRS SD reset also failed: {:.4e}→{:.4e}",
                        current_norm, sd_norm
                    );
                    delta = 1e4; // Full reset — start fresh with large trust region
                }
            }

            iteration_diagnostics.push(IterationDiagnostics {
                iteration: iter,
                residual_norm: current_norm,
                rms_norm,
                jacobian_condition_number: 0.0,
                step_norm,
                step_max_delta: step_norm,
                step_clipped: false,
                learning_rate: 1.0 / delta.max(1e-12),
                backtrack_count: cg_iters,
                accepted,
                top_residuals: {
                    let mut res_pairs: Vec<(usize, f64)> = current_residuals
                        .iter()
                        .enumerate()
                        .map(|(i, &v)| (i, v.abs()))
                        .collect();
                    res_pairs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
                    res_pairs
                        .iter()
                        .take(5)
                        .map(|(i, val)| {
                            let actual_idx = if *i < target_idx { *i } else { *i + 1 };
                            let token = self.tokens[actual_idx];
                            (*i, *val, format!("{:?}", token))
                        })
                        .collect()
                },
            });
        }

        self.diagnostics = Some(SolverDiagnostics {
            n_tokens: self.tokens.len(),
            n_pools: self.pools.len(),
            config,
            iterations: iteration_diagnostics,
            converged,
            final_residual_norm: current_norm,
        });

        Ok(log_prices)
    }

    /// Compute sparse Jacobian analytically using per-pool finite differences.
    ///
    /// Instead of 2n full residual evaluations (dense FD over all tokens),
    /// this method:
    /// 1. Evaluates each pool's `compute_delta` locally (4 evaluations per pool)
    /// 2. Converts ∂δ/∂p → ∂δ/∂log_p = p · ∂δ/∂p
    /// 3. Applies the chain rule: ∂residual/∂log_p = asinh'(output/usd_scale) · (1/usd_scale) · ∂output/∂log_p
    ///    where usd_scale_i = scale_i · price_i (token value in target_token units)
    /// 4. Assembles into sparse CSR format
    ///
    /// The USD normalization makes Jacobian columns commensurate across tokens with
    /// vastly different total values, improving CG convergence.
    ///
    /// Returns (sparse_jacobian, preconditioner_diagonal).
    pub fn compute_jacobian_analytic(
        &self,
        log_prices: &DVector<f64>,
        target_idx: usize,
    ) -> (CsMat<f64>, DVector<f64>) {
        let n = self.tokens.len();      // full token count
        let n_reduced = n - 1;          // excluding target token
        let full_prices = self.get_full_prices(log_prices, target_idx);

        // ── Step 1: Compute full output and chain-rule factors per token ──
        let output = self.compute_output(&full_prices)
            .unwrap_or_else(|_| DVector::zeros(n));

        // Residual: R_i = asinh(output[i] * price[i] / scale[i])
        // Chain: ∂R_i/∂log_p = asinh'(scaled) * (1/scale) * (price * ∂output/∂log_p + output * price * δ_{ij})
        let mut factors = vec![0.0f64; n];
        let mut extra_terms = vec![0.0f64; n];
        for i in 0..n {
            let vp = output[i] * full_prices[i];
            let scale = self.scales[i].max(1.0);
            let scaled_vp = vp / scale;
            let asinh_deriv = 1.0 / (1.0 + scaled_vp * scaled_vp).sqrt();
            factors[i] = asinh_deriv * full_prices[i] / scale;
            extra_terms[i] = asinh_deriv * output[i] * full_prices[i] / scale;
        }

        // ── Step 2: Compute 2×2 delta Jacobian block per pool ──
        let nnz_estimate = (4 * n_reduced).min(n_reduced * n_reduced);
        let mut triplet = sprs::TriMat::with_capacity((n_reduced, n_reduced), nnz_estimate);
        let mut col_norms = vec![0.0f64; n_reduced];
        let mut diag_extra = vec![0.0f64; n_reduced]; // accumulated extra_terms per reduced index

        for pool in &self.pools {
            let meta = pool.metadata();
            let idx0 = self.token_to_idx[&meta.tokens[0]];
            let idx1 = self.token_to_idx[&meta.tokens[1]];

            let p0 = full_prices[idx0];
            let p1 = full_prices[idx1];

            if p0 <= 0.0 || p1 <= 0.0 || !p0.is_finite() || !p1.is_finite() {
                continue;
            }

            // Finite difference step sizes (in price space)
            let h0 = 1e-7 * (1.0 + p0.abs());
            let h1 = 1e-7 * (1.0 + p1.abs());

            // 4 evaluations: perturb p0 ±h0, p1 ±h1
            let (dp0_plus, dp1_plus) = pool.compute_delta(p0 + h0, p1);
            let (dm0_plus, dm1_plus) = pool.compute_delta(p0 - h0, p1);
            let (dp0_plus2, dp1_plus2) = pool.compute_delta(p0, p1 + h1);
            let (dm0_plus2, dm1_plus2) = pool.compute_delta(p0, p1 - h1);

            // ∂δ/∂p ≈ central difference
            let dd0_dp0 = (dp0_plus - dm0_plus) / (2.0 * h0);
            let dd0_dp1 = (dp0_plus2 - dm0_plus2) / (2.0 * h1);
            let dd1_dp0 = (dp1_plus - dm1_plus) / (2.0 * h0);
            let dd1_dp1 = (dp1_plus2 - dm1_plus2) / (2.0 * h1);

            // Convert to log-price derivatives: ∂δ/∂log_p = p · ∂δ/∂p
            let d0_dlogp0 = dd0_dp0 * p0;
            let d0_dlogp1 = dd0_dp1 * p1;
            let d1_dlogp0 = dd1_dp0 * p0;
            let d1_dlogp1 = dd1_dp1 * p1;

            // ── Step 3: Apply chain rule and scatter into reduced Jacobian ──
            // Only accumulate entries where the row/column token is NOT the target
            if idx0 != target_idx && idx1 != target_idx {
                let r0 = if idx0 < target_idx { idx0 } else { idx0 - 1 };
                let r1 = if idx1 < target_idx { idx1 } else { idx1 - 1 };

                let j00 = d0_dlogp0 * factors[idx0];
                let j01 = d0_dlogp1 * factors[idx0];
                let j10 = d1_dlogp0 * factors[idx1];
                let j11 = d1_dlogp1 * factors[idx1];

                triplet.add_triplet(r0, r0, j00);
                triplet.add_triplet(r0, r1, j01);
                triplet.add_triplet(r1, r0, j10);
                triplet.add_triplet(r1, r1, j11);

                col_norms[r0] += j00 * j00 + j10 * j10;
                col_norms[r1] += j01 * j01 + j11 * j11;

                diag_extra[r0] += extra_terms[idx0];
                diag_extra[r1] += extra_terms[idx1];
            } else if idx0 != target_idx && idx1 == target_idx {
                let r0 = if idx0 < target_idx { idx0 } else { idx0 - 1 };

                let j00 = d0_dlogp0 * factors[idx0];

                triplet.add_triplet(r0, r0, j00);
                col_norms[r0] += j00 * j00;
                diag_extra[r0] += extra_terms[idx0];
            } else if idx0 == target_idx && idx1 != target_idx {
                let r1 = if idx1 < target_idx { idx1 } else { idx1 - 1 };

                let j11 = d1_dlogp1 * factors[idx1];

                triplet.add_triplet(r1, r1, j11);
                col_norms[r1] += j11 * j11;
                diag_extra[r1] += extra_terms[idx1];
            }
            // Both are target: skip entirely
        }

        // ── Step 4: Regularize diagonal and build CSR ──
        // Add small regularization to each diagonal entry, plus extra_terms diagonal contribution.
        for i in 0..n_reduced {
            // Ensure diagonal has at least a small positive entry
            // (but only if the column is empty)
            if col_norms[i] < 1e-20 {
                triplet.add_triplet(i, i, 1e-6);
                col_norms[i] = 1e-12;
            }
            // Add the extra_terms contribution to diagonal
            triplet.add_triplet(i, i, diag_extra[i]);
        }

        let sparse: CsMat<f64> = triplet.to_csr();
        // Add regularization to preconditioner diagonals
        let precond_diags: Vec<f64> = col_norms.iter().map(|&c| c.max(1e-12)).collect();
        (sparse, DVector::from_vec(precond_diags))
    }

    /// Compute dense Jacobian analytically (for Newton-Raphson LU solver).
    ///
    /// Uses the same per-pool FD approach as `compute_jacobian_analytic`,
    /// but fills a dense n×n `DMatrix<f64>` with the same regularization
    /// (median-diagonal-based λ) as the original `compute_jacobian`.
    ///
    /// This avoids the 2n full-output evaluations of the old numerical FD path.
    pub fn compute_jacobian_dense(
        &self,
        log_prices: &DVector<f64>,
        target_idx: usize,
    ) -> DMatrix<f64> {
        let (sparse, _) = self.compute_jacobian_analytic(log_prices, target_idx);
        let n = log_prices.len();

        let mut jacobian = DMatrix::zeros(n, n);
        for i in 0..n {
            for (j, &val) in sparse.outer_view(i).unwrap().iter() {
                jacobian[(i, j)] = val;
            }
        }

        // Regularize diagonal (same logic as original compute_jacobian)
        let mut diags: Vec<f64> = (0..n).map(|i| jacobian[(i, i)].abs()).collect();
        diags.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let median_abs_diag = if n > 0 { diags[n / 2] } else { 1.0 };
        let lambda = (0.01 * median_abs_diag.max(1e-10)).max(1e-6);
        for i in 0..n {
            jacobian[(i, i)] += lambda;
        }

        jacobian
    }

    /// Build sparse Jacobian matrix in CSR format from the dense Jacobian.
    ///
    /// Converts the dense n×n Jacobian to CSR, dropping entries below `|J[i,j]| < epsilon`
    /// to keep the matrix sparse. Also returns the column-wise diagonal approximation vector
    /// used for the Jacobi preconditioner in CG.
    fn build_sparse_jacobian(
        dense: &DMatrix<f64>,
        n: usize,
        epsilon: f64,
    ) -> (CsMat<f64>, DVector<f64>) {
        let nnz_estimate = (4 * n).min(n * n);
        let mut triplet = sprs::TriMat::with_capacity((n, n), nnz_estimate);
        let mut precond_diags = vec![0.0f64; n];

        for j in 0..n {
            let mut col_norm_sq = 0.0;
            for i in 0..n {
                let val = dense[(i, j)];
                if val.abs() > epsilon {
                    triplet.add_triplet(i, j, val);
                    col_norm_sq += val * val;
                }
            }
            precond_diags[j] = col_norm_sq.max(1e-12);
        }

        let sparse: CsMat<f64> = triplet.to_csr();
        (sparse, DVector::from_vec(precond_diags))
    }

    /// Compute Jᵀ · r using sparse Jacobian.
    fn sparse_jt_times_r(jacobian: &CsMat<f64>, residual: &DVector<f64>) -> DVector<f64> {
        let n = residual.len();
        let r_slice = residual.as_slice();
        let mut grad = vec![0.0f64; n];
        for i in 0..n {
            let ri = r_slice[i];
            if ri.abs() > 0.0 {
                for (j, &val) in jacobian.outer_view(i).unwrap().iter() {
                    grad[j] += val * ri;
                }
            }
        }
        DVector::from_vec(grad)
    }

    /// Compute (JᵀJ + λI) · v using sparse Jacobian, returning DVector<f64>.
    fn sparse_hessian_vec(
        jacobian: &CsMat<f64>,
        v: &DVector<f64>,
        lambda: f64,
    ) -> DVector<f64> {
        let n = v.len();
        let v_slice = v.as_slice();

        // J · v  →  csr_to_vec  (sparse CSR × dense → dense)
        let mut jd = vec![0.0f64; n];
        for i in 0..n {
            for (j, &val) in jacobian.outer_view(i).unwrap().iter() {
                jd[i] += val * v_slice[j];
            }
        }

        // Jᵀ · (Jv)  →  transpose CSR (i.e., CSC) × dense → dense
        // Iterating over rows of J and scattering into columns
        let mut jjd = vec![0.0f64; n];
        for i in 0..n {
            let coeff = jd[i];
            if coeff != 0.0 {
                for (j, &val) in jacobian.outer_view(i).unwrap().iter() {
                    jjd[j] += val * coeff;
                }
            }
        }

        // (JᵀJ + λI) · v = Jᵀ(Jv) + λv
        DVector::from_iterator(n, jjd.into_iter().zip(v.iter()).map(|(h, &vi)| h + lambda * vi))
    }

    /// Steihaug-Toint Conjugate Gradient for Trust Region Subproblem (sparse Jacobian).
    ///
    /// Solves  (JᵀJ + λI) p = -g  approximately, terminating at trust region boundary.
    fn trs_cg_solve(
        &self,
        jacobian: &CsMat<f64>,
        precond_diag: &DVector<f64>,
        gradient: &DVector<f64>,  // Jᵀr (negative gradient direction)
        delta: f64,
        lambda: f64,
        n: usize,
    ) -> (DVector<f64>, bool, usize) {
        let g = gradient.clone();

        let mut residual = -&g;
        let mut step = DVector::zeros(n);

        // Jacobi preconditioner: M⁻¹ ≈ diag(JᵀJ + λI)⁻¹
        let mut z = DVector::from_iterator(
            n,
            residual.iter().zip(precond_diag.iter()).map(|(&r, &d)| r / (d + lambda).max(1e-12)),
        );
        let mut search_dir = z.clone();

        let mut rz_old = residual.dot(&z);

        let max_cg_iters = n.min(200);

        for cg_iter in 0..max_cg_iters {
            let q = Self::sparse_hessian_vec(jacobian, &search_dir, lambda);

            let curvature = search_dir.dot(&q);

            if curvature <= 0.0 {
                let step_sq = step.dot(&step);
                let dir_sq = search_dir.dot(&search_dir);
                let cross = step.dot(&search_dir);
                let disc = cross * cross - dir_sq * (step_sq - delta * delta);
                if disc < 0.0 || dir_sq < 1e-30 {
                    return (step, true, cg_iter);
                }
                let alpha = (-cross + disc.sqrt()) / dir_sq;
                return (step + &search_dir * alpha, true, cg_iter);
            }

            let alpha = rz_old / curvature;

            let new_step = &step + &search_dir * alpha;
            let new_step_norm_sq = new_step.dot(&new_step);

            if new_step_norm_sq >= delta * delta {
                let step_sq = step.dot(&step);
                let cross = step.dot(&search_dir);
                let dir_sq = search_dir.dot(&search_dir);
                let disc = cross * cross - dir_sq * (step_sq - delta * delta);
                if disc < 0.0 || dir_sq < 1e-30 {
                    return (step, false, cg_iter);
                }
                let tau = (-cross + disc.sqrt()) / dir_sq;
                return (step + &search_dir * tau, false, cg_iter);
            }

            step = new_step;

            let new_residual = &residual - &search_dir * alpha;
            let new_z = DVector::from_iterator(
                n,
                new_residual.iter().zip(precond_diag.iter()).map(|(&r, &d)| r / (d + lambda).max(1e-12)),
            );
            let rz_new = new_residual.dot(&new_z);

            if rz_new.sqrt() < 1e-6 * g.norm().max(1e-12) {
                return (step, false, cg_iter + 1);
            }

            let beta = rz_new / rz_old;
            search_dir = new_z + &search_dir * beta;

            residual = new_residual;
            rz_old = rz_new;
        }

        (step, false, max_cg_iters)
    }



    /// Solve for arbitrage-free prices using Adam optimizer.
    ///
    /// Adam uses gradient descent with adaptive per-parameter learning rates.
    /// It does NOT invert the Jacobian, making it robust to ill-conditioned problems
    /// (e.g., Sky fixed-rate pools, 1:1 wrappers) where LM/Newton diverge.
    ///
    /// Gradient: g = J^T * r  (computed via existing Jacobian)
    /// Update:   θ -= α * m̂ / (√v̂ + ε)
    pub async fn adam_solve(
        &mut self,
        target_token: Address,
        config: SolverConfig,
        initial_log_prices: Option<&DVector<f64>>,
    ) -> Result<DVector<f64>, ArlandaError> {
        let target_idx = *self
            .token_to_idx
            .get(&target_token)
            .ok_or_else(|| ArlandaError::Internal("target token not found".to_string()))?;
        let n = self.tokens.len() - 1;
        if n == 0 {
            return Ok(DVector::from_element(1, 1.0));
        }

        let mut log_prices = if let Some(init) = initial_log_prices {
            if init.len() != n {
                return Err(ArlandaError::SolverError(
                    "initial_log_prices length mismatch".to_string(),
                ));
            }
            init.clone()
        } else {
            DVector::zeros(n)
        };

        // Adam hyper-parameters (standard defaults from Kingma & Ba, 2015)
        let alpha = 0.1;     // step size
        let beta1 = 0.9;       // first moment decay
        let beta2 = 0.999;     // second moment decay
        let epsilon = 1e-8;    // numerical stability

        let mut m = DVector::zeros(n);  // first moment estimate
        let mut v = DVector::zeros(n);  // second moment estimate
        let mut converged = false;
        let mut iteration_diagnostics = Vec::new();

        let full_prices = self.get_full_prices(&log_prices, target_idx);
        let mut current_residuals = self.compute_residuals(&full_prices, target_idx).await?;
        let mut current_norm = current_residuals.norm();
        let initial_norm = current_norm.max(1e-12);

        for iter in 1..=config.max_iterations {
            let rms_norm = (current_norm * current_norm / n as f64).sqrt();
            let rel_norm = current_norm / initial_norm;

            if rms_norm < config.tolerance || rel_norm < config.tolerance {
                tracing::info!(
                    "Adam solver converged in {} iterations (RMS norm: {:.4e})",
                    iter,
                    rms_norm
                );
                converged = true;
                iteration_diagnostics.push(IterationDiagnostics {
                    iteration: iter,
                    residual_norm: current_norm,
                    rms_norm,
                    jacobian_condition_number: 0.0,
                    step_norm: 0.0,
                    step_max_delta: 0.0,
                    step_clipped: false,
                    learning_rate: alpha,
                    backtrack_count: 0,
                    accepted: true,
                    top_residuals: vec![],
                });
                break;
            }

            // Compute gradient = J^T * r  (sparse analytic Jacobian)
            let (sparse_j, _) = self.compute_jacobian_analytic(&log_prices, target_idx);
            let gradient = Self::sparse_jt_times_r(&sparse_j, &current_residuals);

            let grad_norm = gradient.norm();
            if !grad_norm.is_finite() {
                return Err(ArlandaError::SolverError(
                    "Adam gradient is NaN or infinite".to_string(),
                ));
            }

            if grad_norm < config.tolerance * (n as f64).sqrt() {
                tracing::info!(
                    "Adam converged by gradient norm at iteration {} (|g|: {:.4e})",
                    iter,
                    grad_norm
                );
                converged = true;
                break;
            }

            // Adam update
            let t = iter as f64;
            m = beta1 * &m + (1.0 - beta1) * &gradient;
            v = beta2 * &v + (1.0 - beta2) * gradient.component_mul(&gradient);
            let m_hat = &m / (1.0 - beta1.powi(iter as i32));
            let v_hat = &v / (1.0 - beta2.powi(iter as i32));
            let step = &m_hat.component_div(&v_hat.map(|x| x.sqrt() + epsilon)) * alpha;

            let step_norm = step.norm();
            let max_delta = step.iter().map(|v| v.abs()).fold(0.0, f64::max);

            log_prices = (&log_prices - &step).map(|v| v.max(-60.0).min(60.0));
            let new_full_prices = self.get_full_prices(&log_prices, target_idx);
            let new_residuals = self.compute_residuals(&new_full_prices, target_idx).await?;
            let new_norm = new_residuals.norm();

            // Top residuals for diagnostics
            let mut res_pairs: Vec<(usize, f64)> = new_residuals
                .iter()
                .enumerate()
                .map(|(i, &v)| (i, v.abs()))
                .collect();
            res_pairs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            let top5: Vec<(usize, f64, String)> = res_pairs
                .iter()
                .take(5)
                .map(|(i, val)| {
                    let actual_idx = if *i < target_idx { *i } else { *i + 1 };
                    let token = self.tokens[actual_idx];
                    (*i, *val, format!("{:?}", token))
                })
                .collect();

            tracing::info!(
                "Adam iteration {}: |r|={:.4e}, |g|={:.4e}, |step|={:.4e}, max_delta={:.4e}",
                iter,
                new_norm,
                grad_norm,
                step_norm,
                max_delta,
            );

            iteration_diagnostics.push(IterationDiagnostics {
                iteration: iter,
                residual_norm: new_norm,
                rms_norm,
                jacobian_condition_number: 0.0,
                step_norm,
                step_max_delta: max_delta,
                step_clipped: false,
                learning_rate: alpha,
                backtrack_count: 0,
                accepted: new_norm < current_norm,
                top_residuals: top5,
            });

            current_residuals = new_residuals;
            current_norm = new_norm;
        }

        self.diagnostics = Some(SolverDiagnostics {
            n_tokens: self.tokens.len(),
            n_pools: self.pools.len(),
            config,
            iterations: iteration_diagnostics,
            converged,
            final_residual_norm: current_norm,
        });

        if !converged {
            return Err(ArlandaError::SolverError(
                "Adam solver did not converge after max iterations".to_string(),
            ));
        }

        tracing::info!("Adam solver finished. converged={}, final norm={:.6e}", converged, current_norm);
        Ok(log_prices)
    }

    /// Solve for arbitrage-free prices using Newton-Raphson.
    ///
    /// The `learning_rate` (damping factor) is used to improve stability on levered curves.
    /// A value of 0.5 is a conservative default as suggested in Section 4.2.
    pub async fn newton_raphson(
        &mut self,
        target_token: Address,
        config: SolverConfig,
        initial_log_prices: Option<&DVector<f64>>,
    ) -> Result<DVector<f64>, ArlandaError> {
        let target_idx = *self.token_to_idx.get(&target_token).ok_or_else(|| ArlandaError::Internal("target token not found".to_string()))?;
        let n = self.tokens.len() - 1;
        if n == 0 {
            return Ok(DVector::from_element(1, 1.0));
        }

        let mut log_prices = if let Some(init) = initial_log_prices {
            if init.len() != n {
                return Err(ArlandaError::SolverError("initial_log_prices length mismatch".to_string()));
            }
            init.clone()
        } else {
            DVector::zeros(n)
        };
        let mut converged = false;
        let mut full_prices = self.get_full_prices(&log_prices, target_idx);

        let mut current_residuals = self.compute_residuals(&full_prices, target_idx).await?;
        let mut current_norm = current_residuals.norm();
        let initial_norm = current_norm.max(1e-12);

        let mut iteration_diagnostics: Vec<IterationDiagnostics> = Vec::new();

        for iter in 0..config.max_iterations {
            // Top residuals for diagnostics
            let mut res_pairs: Vec<(usize, f64)> = current_residuals.iter().enumerate()
                .map(|(i, &v)| (i, v.abs()))
                .collect();
            res_pairs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            
            let top5: Vec<(usize, f64, String)> = res_pairs.iter().take(5).map(|(i, val)| {
                let actual_idx = if *i < target_idx { *i } else { *i + 1 };
                let token = self.tokens[actual_idx];
                (*i, *val, format!("{:?}", token))
            }).collect();

            tracing::info!("Newton iteration {}: residual norm = {:.6e}", iter, current_norm);
            for (i, val, token_str) in &top5 {
                let actual_idx = if *i < target_idx { *i } else { *i + 1 };
                let scale = self.scales[actual_idx];
                let price = full_prices[actual_idx];
                tracing::info!("    - token: {}, rel_res: {:.4e}, scale: {:.4e}, price: {:.4e}", token_str, val, scale, price);
            }

            let rms_norm = (current_norm * current_norm / (self.tokens.len() - 1) as f64).sqrt();
            let rel_norm = current_norm / initial_norm;
            
            if rms_norm < config.tolerance || rel_norm < config.tolerance {
                tracing::info!("Solver converged in {} iterations (RMS norm: {:.4e}, Rel norm: {:.4e})", iter, rms_norm, rel_norm);
                converged = true;
                iteration_diagnostics.push(IterationDiagnostics {
                    iteration: iter, residual_norm: current_norm, rms_norm,
                    jacobian_condition_number: 0.0, step_norm: 0.0, step_max_delta: 0.0,
                    step_clipped: false, learning_rate: 0.0, backtrack_count: 0, accepted: true,
                    top_residuals: top5,
                });
                break;
            }

            let jacobian = self.compute_jacobian_dense(&log_prices, target_idx);

            // Condition number estimate via SVD
            let cond = estimate_condition_number(&jacobian);
            if cond > 1e12 {
                tracing::warn!("  Jacobian condition number: {:.2e} (ILL-CONDITIONED)", cond);
            } else if cond > 1e8 {
                tracing::info!("  Jacobian condition number: {:.2e}", cond);
            } else {
                tracing::debug!("  Jacobian condition number: {:.2e}", cond);
            }

            let mut step = jacobian.lu().solve(&current_residuals).ok_or_else(|| ArlandaError::SolverError("singular jacobian".to_string()))?;
            let step_norm = step.norm();

            const MAX_STEP_SIZE: f64 = 1.0; // More conservative step to prevent overshooting into extreme price regions
            let max_delta = step.iter().map(|v| v.abs()).fold(0.0, f64::max);
            let step_clipped = max_delta > MAX_STEP_SIZE;
            if step_clipped {
                // INDIVIDUAL CLIPPING:
                // Instead of scaling the entire step vector (which ruins convergence for well-behaved tokens 
                // if one token has a near-zero derivative and produces a massive step), we clip each coordinate individually.
                for i in 0..n {
                    if step[i] > MAX_STEP_SIZE {
                        step[i] = MAX_STEP_SIZE;
                    } else if step[i] < -MAX_STEP_SIZE {
                        step[i] = -MAX_STEP_SIZE;
                    }
                }
                tracing::info!("Step clipped individually (original_norm={:.2e}, max_delta={:.2})", step_norm, max_delta);
            } else {
                tracing::info!("Newton step norm: {:.2e}, max_delta: {:.2}", step_norm, max_delta);
            }

            let mut lr = config.learning_rate;
            let mut accepted = false;
            let mut backtrack_count = 0;
            
            for backtrack in 0..8 {
                let trial_log_prices = &log_prices - &step * lr;
                let trial_full_prices = self.get_full_prices(&trial_log_prices, target_idx);
                let trial_residuals = self.compute_residuals(&trial_full_prices, target_idx).await?;
                let trial_norm = trial_residuals.norm();

                // Relaxation: Allow the norm to stay same or even increase by a tiny epsilon
                // to overcome floating point noise and V3 tick discontinuities.
                if trial_norm <= current_norm * 1.00000001 && trial_norm.is_finite() {
                    tracing::info!("  Step accepted at backtrack {}: norm {:.4e} -> {:.4e} (lr: {:.4})", 
                        backtrack, current_norm, trial_norm, lr);
                    
                    log_prices = trial_log_prices.map(|v| v.max(-60.0).min(60.0));
                    full_prices = self.get_full_prices(&log_prices, target_idx);
                    current_residuals = trial_residuals;
                    current_norm = trial_norm;
                    accepted = true;
                    backtrack_count = backtrack;
                    break;
                }
                tracing::debug!("  Backtrack {} rejected: trial_norm {:.4e}, lr {:.4}", backtrack, trial_norm, lr);
                lr *= 0.5;
            }

            if !accepted {
                tracing::warn!("  No improving step found at iteration {}. Attempting tiny fallback step.", iter);
                log_prices -= &step * 0.01;
                full_prices = self.get_full_prices(&log_prices, target_idx);
                current_residuals = self.compute_residuals(&full_prices, target_idx).await?;
                current_norm = current_residuals.norm();
            }

            iteration_diagnostics.push(IterationDiagnostics {
                iteration: iter,
                residual_norm: current_norm,
                rms_norm,
                jacobian_condition_number: cond,
                step_norm,
                step_max_delta: max_delta,
                step_clipped,
                learning_rate: if accepted { config.learning_rate / 2.0f64.powi(backtrack_count as i32) } else { 0.0 },
                backtrack_count,
                accepted,
                top_residuals: top5,
            });
        }

        if !converged {
            return Err(ArlandaError::SolverError(
                "Levenberg-Marquardt solver did not converge after max iterations".to_string(),
            ));
        }

        self.diagnostics = Some(SolverDiagnostics {
            n_tokens: self.tokens.len(),
            n_pools: self.pools.len(),
            config,
            iterations: iteration_diagnostics,
            converged,
            final_residual_norm: current_norm,
        });

        Ok(log_prices)
    }

    /// Extract trade instructions from the optimal price vector.
    pub fn extract_arbitrage(&self, prices: &DVector<f64>, min_profit_token_value: f64) -> Vec<TradeInstruction> {
        let mut instructions = Vec::new();
        for pool in &self.pools {
            let meta = pool.metadata();
            let idx0 = match self.token_to_idx.get(&meta.tokens[0]) {
                Some(&i) => i,
                None => continue,
            };
            let idx1 = match self.token_to_idx.get(&meta.tokens[1]) {
                Some(&i) => i,
                None => continue,
            };

            if idx0 >= prices.len() || idx1 >= prices.len() {
                continue;
            }

            let p0 = prices[idx0];
            let p1 = prices[idx1];

            if !p0.is_finite() || !p1.is_finite() || p0 <= 0.0 || p1 <= 0.0 {
                continue;
            }

            let (delta0, delta1) = pool.compute_delta(p0, p1);

            if !delta0.is_finite() || !delta1.is_finite() || (delta0 <= 0.0 && delta1 <= 0.0) {
                continue;
            }

            // Sanity check: if delta is larger than 90% of reserves, it's likely a numerical artifact
            let (r0, r1) = pool.reserves();
            let r0_f = crate::pool::u256_to_f64(r0);
            let r1_f = crate::pool::u256_to_f64(r1);

            if delta0 > r0_f * 0.9 || delta1 > r1_f * 0.9 {
                continue;
            }

            // Ignore tiny deltas that are likely numerical noise or dust
            let dust_threshold = 1000.0;

            let to_u128 = |v: f64| -> u128 {
                if v <= 0.0 { 0 }
                else if v >= u128::MAX as f64 { u128::MAX }
                else { v as u128 }
            };

            if delta0 > dust_threshold && delta1 < -dust_threshold {
                // Trade: send delta0 of token0, receive -delta1 of token1
                let profit = (-delta1) * p1 - delta0 * p0;
                if profit < min_profit_token_value {
                    tracing::debug!(
                        "extract: skip {:?}→{:?} via {:?}: profit={:.4e} < min={:.4e}",
                        meta.tokens[0], meta.tokens[1], meta.id, profit, min_profit_token_value
                    );
                    continue;
                }
                let instr = TradeInstruction {
                    pool_id: meta.id, token_in: meta.tokens[0], token_out: meta.tokens[1],
                    amount_in: U256::from(to_u128(delta0)),
                    amount_out: U256::from(to_u128(-delta1)),
                };
                tracing::debug!("extract: {} -> {} via {:?} (profit={:.4e})", instr.token_in, instr.token_out, instr.pool_id, profit);
                instructions.push(instr);
            } else if delta1 > dust_threshold && delta0 < -dust_threshold {
                // Trade: send delta1 of token1, receive -delta0 of token0
                let profit = (-delta0) * p0 - delta1 * p1;
                if profit < min_profit_token_value {
                    tracing::debug!(
                        "extract: skip {:?}→{:?} via {:?}: profit={:.4e} < min={:.4e}",
                        meta.tokens[1], meta.tokens[0], meta.id, profit, min_profit_token_value
                    );
                    continue;
                }
                let instr = TradeInstruction {
                    pool_id: meta.id, token_in: meta.tokens[1], token_out: meta.tokens[0],
                    amount_in: U256::from(to_u128(delta1)),
                    amount_out: U256::from(to_u128(-delta0)),
                };
                tracing::debug!("extract: {} -> {} via {:?} (profit={:.4e})", instr.token_in, instr.token_out, instr.pool_id, profit);
                instructions.push(instr);
            }
        }
        instructions
    }

}

#[cfg(feature = "ipopt-solver")]
struct MarginalPriceIpoptNlp<'a> {
    solver: &'a Solver,
    target_idx: usize,
    n_vars: usize,
    x_initial: Vec<f64>,
}

#[cfg(feature = "ipopt-solver")]
impl<'a> BasicProblem for MarginalPriceIpoptNlp<'a> {
    fn num_variables(&self) -> usize {
        self.n_vars
    }

    fn bounds(&self, x_l: &mut [Number], x_u: &mut [Number]) -> bool {
        for (lo, hi) in x_l.iter_mut().zip(x_u.iter_mut()) {
            *lo = -60.0;
            *hi = 60.0;
        }
        true
    }

    fn initial_point(&self, x: &mut [Number]) -> bool {
        x.copy_from_slice(&self.x_initial);
        true
    }

    fn objective(&self, _x: &[Number], _new_x: bool, obj: &mut Number) -> bool {
        *obj = 0.0;
        true
    }

    fn objective_grad(&self, _x: &[Number], _new_x: bool, grad_f: &mut [Number]) -> bool {
        for g in grad_f.iter_mut() {
            *g = 0.0;
        }
        true
    }
}

#[cfg(feature = "ipopt-solver")]
impl<'a> ConstrainedProblem for MarginalPriceIpoptNlp<'a> {
    fn num_constraints(&self) -> usize {
        self.n_vars
    }

    fn num_constraint_jacobian_non_zeros(&self) -> usize {
        self.n_vars * self.n_vars
    }

    fn constraint(&self, x: &[Number], _new_x: bool, g: &mut [Number]) -> bool {
        let log: Vec<f64> = x.iter().copied().collect();
        match self.solver.residual_from_log_prices_sync(&log, self.target_idx) {
            Ok(r) => {
                g.copy_from_slice(&r);
                true
            }
            Err(_) => false,
        }
    }

    fn constraint_bounds(&self, g_l: &mut [Number], g_u: &mut [Number]) -> bool {
        for (lo, hi) in g_l.iter_mut().zip(g_u.iter_mut()) {
            *lo = 0.0;
            *hi = 0.0;
        }
        true
    }

    fn constraint_jacobian_indices(&self, rows: &mut [Index], cols: &mut [Index]) -> bool {
        let m = self.n_vars;
        let mut k = 0usize;
        for j in 0..m {
            for i in 0..m {
                rows[k] = i as Index;
                cols[k] = j as Index;
                k += 1;
            }
        }
        true
    }

    fn constraint_jacobian_values(&self, x: &[Number], _new_x: bool, vals: &mut [Number]) -> bool {
        let m = self.n_vars;
        let x0: Vec<f64> = x.iter().copied().collect();
        let mut xp = vec![0.0f64; m];
        let mut xm = vec![0.0f64; m];
        let mut idx = 0usize;
        for j in 0..m {
            let h = Solver::log_price_fd_step(x0[j]);
            xp.copy_from_slice(&x0);
            xm.copy_from_slice(&x0);
            xp[j] = (xp[j] + h).clamp(-60.0, 60.0);
            xm[j] = (xm[j] - h).clamp(-60.0, 60.0);

            let res_p = match self.solver.residual_from_log_prices_sync(&xp, self.target_idx) {
                Ok(v) => v,
                Err(_) => return false,
            };
            let res_m = match self.solver.residual_from_log_prices_sync(&xm, self.target_idx) {
                Ok(v) => v,
                Err(_) => return false,
            };

            let col: Vec<f64> = res_p
                .iter()
                .zip(res_m.iter())
                .map(|(p, q)| (p - q) / (2.0 * h.max(1e-20)))
                .collect();

            for i in 0..m {
                vals[idx] = col[i];
                idx += 1;
            }
        }
        debug_assert_eq!(idx, m * m);
        true
    }

    fn num_hessian_non_zeros(&self) -> usize {
        0
    }

    fn hessian_indices(&self, _rows: &mut [Index], _cols: &mut [Index]) -> bool {
        false
    }

    fn hessian_values(
        &self,
        _x: &[Number],
        _new_x: bool,
        _obj_factor: Number,
        _lambda: &[Number],
        _vals: &mut [Number],
    ) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::providers::ProviderBuilder;
    use crate::engine::Chain;
    use alloy::primitives::address;

    #[tokio::test]
    async fn test_oracle_prices() {
        let _ = tracing_subscriber::fmt::try_init();
        let rpc_url = crate::constants::DEFAULT_RPC_ENDPOINTS[0].to_string();
        let provider = ProviderBuilder::new().connect_http(rpc_url.parse().unwrap());
        
        let weth = crate::constants::WETH_ADDRESS;
        let usdc = crate::constants::USDC_ADDRESS;
        
        let solver = Solver {
            pools: vec![],
            tokens: vec![weth, usdc],
            token_to_idx: vec![(weth, 0), (usdc, 1)].into_iter().collect(),
            scales: vec![1.0; 2],
            accelerator: None,
            chain: Chain::Ethereum,
            diagnostics: None,
        };

        println!("Testing V3 TWAP...");
        let v3_prices = solver.fetch_twap_from_uniswap_v3(&provider, usdc).await.unwrap();
        println!("V3 Prices: {:?}", v3_prices);
        
        if let Some(&p) = v3_prices.get(&weth) {
            println!("WETH Price (V3): {:.2} USD", p);
            assert!(p > 1000.0 && p < 10000.0);
        }

        println!("Testing Fallback Registry...");
        let registry = Solver::get_default_chainlink_feed_registry();
        let usd_quote = Solver::get_chainlink_usd_quote_address();
        let cl_prices = solver.fetch_price_from_chainlink_registry(&provider, registry, usd_quote, &[weth]).await.unwrap();
        println!("Chainlink Prices: {:?}", cl_prices);
        
        if let Some(&p) = cl_prices.get(&weth) {
            println!("WETH Price (Chainlink): {:.2} USD", p);
            assert!(p > 1000.0 && p < 10000.0);
        }
    }

    #[tokio::test]
    async fn test_solver_convergence_simple() {
        use crate::pools::UniswapV2Pool;

        let token_a = address!("0000000000000000000000000000000000000001");
        let token_b = address!("0000000000000000000000000000000000000002");

        // Pool 1: A/B, 1000 A : 1000 B
        let p1 = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, address!("1001000000000000000000000000000000000001"),
            token_a, token_b, 18, 18,
            U256::from(1000) * U256::from(10u128.pow(18)),
            U256::from(1000) * U256::from(10u128.pow(18))
        ));

        // Pool 2: A/B, 1000 A : 1100 B (Arbitrage opportunity!)
        let p2 = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, address!("1001000000000000000000000000000000000002"),
            token_a, token_b, 18, 18,
            U256::from(1000) * U256::from(10u128.pow(18)),
            U256::from(1100) * U256::from(10u128.pow(18))
        ));

        let mut solver = Solver::new(vec![p1, p2], Chain::Ethereum).unwrap();
        let mut config = SolverConfig::default();
        config.tolerance = 1e-8;

        let prices = solver.newton_raphson(token_a, config, None).await.unwrap();
        assert_eq!(prices.len(), 1); // 2 tokens - 1 target = 1 log-price

        let final_full_prices = solver.get_full_prices(&prices, 0);
        let output = solver.compute_output(&final_full_prices).unwrap();

        // Residuals should be near zero relative to scales
        let rel_res = output[1].abs() / solver.scales[1];
        assert!(rel_res < 1e-7, "Relative residual too high: {}", rel_res);

        let instructions = solver.extract_arbitrage(&final_full_prices, 0.0);
        assert!(!instructions.is_empty());
    }

    #[tokio::test]
    async fn test_solver_extreme_prices() {
        use crate::pools::UniswapV2Pool;

        let token_a = address!("0000000000000000000000000000000000000001");
        let token_b = address!("0000000000000000000000000000000000000002");

        // Pool 1: A/B, 1 A : 1,000,000 B (Extreme price)
        let p1 = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, address!("1001000000000000000000000000000000000001"),
            token_a, token_b, 18, 18,
            U256::from(100) * U256::from(10u128.pow(18)),
            U256::from(100_000_000) * U256::from(10u128.pow(18))
        ));

        // Pool 2: A/B, 1 A : 1,100,000 B
        let p2 = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, address!("1001000000000000000000000000000000000002"),
            token_a, token_b, 18, 18,
            U256::from(100) * U256::from(10u128.pow(18)),
            U256::from(110_000_000) * U256::from(10u128.pow(18))
        ));

        let mut solver = Solver::new(vec![p1, p2], Chain::Ethereum).unwrap();
        let mut config = SolverConfig::default();
        config.max_iterations = 1000;
        config.tolerance = 1e-10;

        // Newton-Raphson works better when initial log-prices are closer.
        // If 1 A = 1,000,000 B, then price of B in terms of A is 1e-6.
        // ln(1e-6) is approx -13.8
        let init_log_prices = DVector::from_vec(vec![-13.8]);

        let prices = solver.newton_raphson(token_a, config, Some(&init_log_prices)).await.unwrap();
        let final_full_prices = solver.get_full_prices(&prices, 0);
        let output = solver.compute_output(&final_full_prices).unwrap();

        let rel_res = output[1].abs() / solver.scales[1];
        assert!(rel_res < 1e-7);
    }

    #[test]
    fn test_extract_arbitrage() {
        use crate::pools::UniswapV2Pool;

        let token_a = address!("0000000000000000000000000000000000000001");
        let token_b = address!("0000000000000000000000000000000000000002");

        let p1 = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum, address!("1001000000000000000000000000000000000001"),
            token_a, token_b, 18, 18,
            U256::from(1000) * U256::from(10u128.pow(18)),
            U256::from(1000) * U256::from(10u128.pow(18))
        ));

        let solver = Solver::new(vec![p1], Chain::Ethereum).unwrap();

        // If price of B is 0.9 A, then price of A is 1.0, B is 0.9.
        // Pool is 1:1, so it's more profitable to sell B to the pool for A.
        // We should send B to the pool and get A.
        let prices = DVector::from_vec(vec![0.9f64.ln()]);
        let full_prices = solver.get_full_prices(&prices, 0);

        let instructions = solver.extract_arbitrage(&full_prices, 0.0);
        assert_eq!(instructions.len(), 1);
        assert_eq!(instructions[0].token_in, token_b);
        assert_eq!(instructions[0].token_out, token_a);
        assert!(instructions[0].amount_in > U256::ZERO);
        assert!(instructions[0].amount_out > U256::ZERO);
    }

    // -----------------------------------------------------------------------
    // Real-mainnet-data solver test
    // -----------------------------------------------------------------------
    // Data captured from mainnet fork (block 25078196).
    // WETH/USDC V2 pool was artificially distorted to create arbitrage.

    #[tokio::test]
    async fn test_solver_mainnet_data_converges() {
        use crate::pools::{UniswapV2Pool, UniswapV3Pool};

        let usdc = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        let dai  = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
        let weth = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");

        // V2 WETH/USDC — token0=USDC token1=WETH
        // reserves: 34,690,338,678,299 USDC, 4,195,795,763,502,254,427,906 WETH
        // Pool price ≈ $8,271/ETH (distorted via whale USDC injection)
        let v2_usdc_weth = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum,
            address!("B4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc"),
            usdc, weth, 6, 18,
            U256::from(34_690_338_678_299u128),
            U256::from(4_195_795_763_502_254_427_906u128),
        ));

        // V2 WETH/DAI — token0=DAI token1=WETH
        // reserves: 4,455,129,033,905,425,104,874,396 DAI, 1,928,087,317,847,233,926,677 WETH
        // Pool price ≈ $2,308/ETH (close to oracle)
        let v2_dai_weth = AnyPool::UniswapV2(UniswapV2Pool::new(
            Chain::Ethereum,
            address!("A478c2975Ab1Ea89e8196811F51A7B7Ade33eB11"),
            dai, weth, 18, 18,
            U256::from(4_455_129_033_905_425_104_874_396u128),
            U256::from(1_928_087_317_847_233_926_677u128),
        ));

        // V3 WETH/USDC 0.30% — token0=USDC token1=WETH
        // sqrtPriceX96 = 1,648,277,651,012,531,821,748,571,922,382
        // liquidity = 1,934,710,118,478,572,083
        let v3_usdc_weth = AnyPool::UniswapV3(UniswapV3Pool::new(
            Chain::Ethereum,
            address!("8ad599c3A0ff1De082011EFDDc58f1908eb6e6D8"),
            usdc, weth, 6, 18,
            U256::from(1_648_277_651_012_531_821_748_571_922_382u128),
            1_934_710_118_478_572_083u128,
            198_868i32,
            3000,
        ));

        let mut solver = Solver::new(
            vec![v2_usdc_weth, v2_dai_weth, v3_usdc_weth],
            Chain::Ethereum,
        )
        .unwrap();

        let non_weth: Vec<Address> = solver.tokens.iter().copied().filter(|t| *t != weth).collect();
        let mut init = DVector::zeros(non_weth.len());
        for (i, token) in non_weth.iter().enumerate() {
            if *token == usdc || *token == dai {
                init[i] = (1.0f64 / 2322.0f64).ln();
            }
        }

        let mut config = SolverConfig::default();
        config.tolerance = 1e-8;
        config.max_iterations = 300;

        let log_prices = solver
            .solve_marginal_prices(weth, config, Some(&init))
            .await
            .expect("solver must converge on real-mainnet data");

        assert!(log_prices.iter().all(|p| p.is_finite()));

        let profit_idx = solver.token_to_idx[&weth];
        let prices = solver.get_full_prices(&log_prices, profit_idx);
        let instructions = solver.extract_arbitrage(&prices, 0.0);
        assert!(!instructions.is_empty(), "must find at least one arbitrage trade");
    }
}
