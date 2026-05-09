//! Marginal Price Optimization Solver.
//!
//! Based on: "Marginal Price Optimization: A new framework for arbitrage and routing in AMM driven markets"
//! https://arxiv.org/html/2502.08258v1

use alloy::primitives::{Address, U256};
use std::collections::{HashMap, HashSet};
use nalgebra::{DMatrix, DVector};
use alloy::providers::Provider;
use alloy::sol;
use crate::pool::AnyPool;
use crate::errors::ArlandaError;
use crate::accelerator::wgpu_backend::WgpuAccelerator;
use crate::accelerator::GpuPool;
use crate::constants;
use crate::topology::CandidateCycle;
use crate::tx_decomposer;
use rayon::prelude::*;
use alloy::sol_types::SolCall;

const MAX_TRADE_FRACTION: u64 = 20;
const PROBE_FRACTIONS: &[u64] = &[512, 256, 128, 64, 32, 16, 8, 4, 2, 1];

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

#[derive(Debug, Clone)]
pub struct LocalOptimizationResult {
    pub instructions: Vec<TradeInstruction>,
    pub converged: bool,
    pub residual_norm: f64,
    pub iterations: usize,
    pub estimated_profit: U256,
}
pub struct Solver {
    pub pools: Vec<AnyPool>,
    pub tokens: Vec<Address>,
    pub token_to_idx: HashMap<Address, usize>,
    pub scales: Vec<f64>,
    pub accelerator: Option<WgpuAccelerator>,
    pub chain: crate::engine::Chain,
}

#[derive(Debug, Clone)]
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
}

impl Default for SolverConfig {
    fn default() -> Self {
        Self {
            max_iterations: 100,
            tolerance: 1e-6,
            learning_rate: 0.2, // Very conservative
        }
    }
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

            // Cap delta to reserves to prevent numerical explosion during Newton iterations
            let (r0, r1) = pool.reserves();
            let r0_f = crate::pool::u256_to_f64(r0);
            let r1_f = crate::pool::u256_to_f64(r1);
            
            let d0_capped = delta0.max(-r0_f * 0.9).min(r0_f * 2.0);
            let d1_capped = delta1.max(-r1_f * 0.9).min(r1_f * 2.0);

            if delta0.abs() > r0_f * 2.0 || delta1.abs() > r1_f * 2.0 {
                tracing::debug!("Pool produced extreme delta (capped): id={:?}, d0={:.4e}, d1={:.4e}, p0={:.4e}, p1={:.4e}", 
                    meta.id, d0_capped, d1_capped, p0, p1);
            }

            total_output[idx0] += d0_capped;
            total_output[idx1] += d1_capped;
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
            for res_f32 in res_f32_batches {
                let mut residuals = Vec::with_capacity(self.tokens.len() - 1);
                for i in 0..self.tokens.len() {
                    if i == target_token_idx { continue; }
                    residuals.push(res_f32[i] as f64 / self.scales[i]);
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
                    residuals.push(output[i] / self.scales[i]);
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
            let h = 1e-4 * (1.0 + log_prices[j].abs()); // Increased h for better sensitivity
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

        for i in 0..n {
            jacobian[(i, i)] += 1e-3; // Increased regularization for large networks
        }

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

        let pool_results = multicall.aggregate3(get_pool_calls).call().await
            .map_err(|e| ArlandaError::RpcError(format!("V3 Factory Multicall failed: {}", e)))?;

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

        let twap_results = multicall.aggregate3(observe_calls).call().await
            .map_err(|e| ArlandaError::RpcError(format!("V3 Observe Multicall failed: {}", e)))?;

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

        // Final sanity check for target token price
        if final_prices.get(&target_token).copied().unwrap_or(0.0) <= 0.0 {
            let weth = constants::get_config(self.chain).weth;
            if target_token == weth {
                tracing::warn!("WETH price not found or 0.0! Using fallback 2500.0 USD");
                final_prices.insert(weth, 2500.0);
            } else if target_token == usdc_token {
                final_prices.insert(usdc_token, 1.0);
            } else {
                tracing::error!("CRITICAL: Target token {:?} price still 0.0 after all stages!", target_token);
                final_prices.insert(target_token, 1.0); // Extreme fallback
            }
        }

        // Stage 3: Uniswap V2 Spot Price Fallback
        // If a token still lacks a price, look for the largest V2 pool in our discovery set
        let usdc_token = constants::get_config(self.chain).usdc;
        for &token in &self.tokens {
            if final_prices.contains_key(&token) || token == usdc_token {
                continue;
            }

            let mut best_v2_pool = None;
            let mut max_reserve = alloy::primitives::U256::ZERO;

            for pool in &self.pools {
                let meta = pool.metadata();
                if meta.dex_type == crate::pool::DexType::UniswapV2 && (meta.tokens[0] == token || meta.tokens[1] == token) {
                    let other = if meta.tokens[0] == token { meta.tokens[1] } else { meta.tokens[0] };
                    if let Some(&other_price) = final_prices.get(&other) {
                        let (r0, r1) = pool.reserves();
                        let reserve = if meta.tokens[0] == token { r0 } else { r1 };
                        if reserve > max_reserve {
                            max_reserve = reserve;
                            best_v2_pool = Some((pool, other_price));
                        }
                    }
                }
            }

            if let Some((pool, other_price)) = best_v2_pool {
                let (r0, r1) = pool.reserves();
                let meta = pool.metadata();
                let r_token = if meta.tokens[0] == token { crate::pool::u256_to_f64(r0) } else { crate::pool::u256_to_f64(r1) };
                let r_other = if meta.tokens[0] == token { crate::pool::u256_to_f64(r1) } else { crate::pool::u256_to_f64(r0) };
                
                if r_token > 0.0 {
                    let spot_price_relative = r_other / r_token;
                    let price_usd = spot_price_relative * other_price;
                    tracing::info!("V2 Spot fallback for {:?}: {:.4e} USD (via {:?})", token, price_usd, meta.id);
                    final_prices.insert(token, price_usd);
                }
            }
        }

        // Stage 4: Exclude tokens that don't have a price and remove their associated pools
        let unpriced_tokens: std::collections::HashSet<Address> = self.tokens.iter()
            .filter(|&&t| !final_prices.contains_key(&t))
            .copied()
            .collect();
        
        if !unpriced_tokens.is_empty() {
            tracing::info!("Excluding {} tokens without oracle prices", unpriced_tokens.len());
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
            let v = price_rel.ln().max(-30.0).min(30.0);
            log_prices_vec.push(v);
        }

        let initial_log_vec = DVector::from_vec(log_prices_vec);
        tracing::info!("Initial log-prices calculated. First 5: {:?}", initial_log_vec.iter().take(5).collect::<Vec<_>>());
        Ok(initial_log_vec)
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

        for iter in 0..config.max_iterations {
            tracing::info!("Newton iteration {}: residual norm = {:.6e}", iter, current_norm);

            // Diagnostic: Log top 5 residuals to identify problematic tokens
            let mut res_pairs: Vec<(usize, f64)> = current_residuals.iter().enumerate()
                .map(|(i, &v)| (i, v.abs()))
                .collect();
            res_pairs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            
            for (i, val) in res_pairs.iter().take(5) {
                let actual_idx = if *i < target_idx { *i } else { *i + 1 };
                let token = self.tokens[actual_idx];
                let scale = self.scales[actual_idx];
                let price = full_prices[actual_idx];
                // Output raw residual as well for debugging
                let raw_res = val * scale;
                tracing::info!("    - token: {:?}, rel_res: {:.4e}, raw_res: {:.4e}, scale: {:.4e}, price: {:.4e}", token, val, raw_res, scale, price);
            }

            // Convergence check using RMS of weighted residuals
            let rms_norm = (current_norm * current_norm / (self.tokens.len() - 1) as f64).sqrt();
            if rms_norm < config.tolerance {
                tracing::info!("Solver converged in {} iterations (RMS norm: {:.4e})", iter, rms_norm);
                converged = true;
                break;
            }

            let jacobian = self.compute_jacobian(&log_prices, target_idx).await?;
            let mut step = jacobian.lu().solve(&current_residuals).ok_or_else(|| ArlandaError::SolverError("singular jacobian".to_string()))?;
            let step_norm = step.norm();

            // Step Clipping: Limit the maximum change in log-price to prevent exponential explosion
            const MAX_STEP_SIZE: f64 = 2.0; // ~7.4x max price change per step
            let max_delta = step.iter().map(|v| v.abs()).fold(0.0, f64::max);
            if max_delta > MAX_STEP_SIZE {
                let scale = MAX_STEP_SIZE / max_delta;
                step *= scale;
                tracing::info!("Step clipped (original_norm={:.2e}, max_delta={:.2}, scale={:.4})", step_norm, max_delta, scale);
            } else {
                tracing::info!("Newton step norm: {:.2e}", step_norm);
            }

            // Backtracking Line Search (Adaptive Learning Rate)
            let mut lr = config.learning_rate;
            let mut accepted = false;
            
            for backtrack in 0..8 {
                let trial_log_prices = &log_prices - &step * lr;
                let trial_full_prices = self.get_full_prices(&trial_log_prices, target_idx);
                let trial_residuals = self.compute_residuals(&trial_full_prices, target_idx).await?;
                let trial_norm = trial_residuals.norm();

                if trial_norm < current_norm && trial_norm.is_finite() {
                    tracing::info!("  Step accepted at backtrack {}: norm {:.4e} -> {:.4e} (lr: {:.4})", 
                        backtrack, current_norm, trial_norm, lr);
                    
                    // Clamp log_prices to prevent explosion
                    log_prices = trial_log_prices.map(|v| v.max(-20.0).min(20.0));
                    full_prices = self.get_full_prices(&log_prices, target_idx);
                    current_residuals = trial_residuals;
                    current_norm = trial_norm;
                    accepted = true;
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
        }

        if !converged {
            tracing::warn!("Solver did not converge after max iterations, using best log-prices found.");
        }
        Ok(log_prices)
    }

    /// Extract trade instructions from the optimal price vector.
    pub fn extract_arbitrage(&self, prices: &DVector<f64>) -> Vec<TradeInstruction> {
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

            // Sanity check: if delta is larger than 90% of reserves, it's likely a numerical artifact from a non-converged solver
            let (r0, r1) = pool.reserves();
            let r0_f = crate::pool::u256_to_f64(r0);
            let r1_f = crate::pool::u256_to_f64(r1);
            
            if delta0 > r0_f * 0.9 || delta1 > r1_f * 0.9 {
                continue;
            }

            // Ignore tiny deltas that are likely numerical noise or dust
            let dust_threshold = 1000.0; // 1000 wei or similar small unit

            let to_u128 = |v: f64| -> u128 {
                if v <= 0.0 { 0 }
                else if v >= u128::MAX as f64 { u128::MAX }
                else { v as u128 }
            };

            if delta0 > dust_threshold && delta1 < -dust_threshold {
                instructions.push(TradeInstruction {
                    pool_id: meta.id, token_in: meta.tokens[0], token_out: meta.tokens[1],
                    amount_in: U256::from(to_u128(delta0)),
                    amount_out: U256::from(to_u128(-delta1)),
                });
            } else if delta1 > dust_threshold && delta0 < -dust_threshold {
                instructions.push(TradeInstruction {
                    pool_id: meta.id, token_in: meta.tokens[1], token_out: meta.tokens[0],
                    amount_in: U256::from(to_u128(delta1)),
                    amount_out: U256::from(to_u128(-delta0)),
                });
            }
        }
        instructions
    }

    pub fn optimize_candidate_cycle(
        &self,
        candidate: &CandidateCycle,
    ) -> Result<LocalOptimizationResult, ArlandaError> {
        if candidate.pool_path.is_empty() || candidate.token_path.len() < 2 {
            return Err(ArlandaError::InvalidState("candidate cycle is empty".to_string()));
        }
        if candidate.token_path.first() != candidate.token_path.last() {
            return Err(ArlandaError::InvalidState("candidate cycle must be closed".to_string()));
        }

        let mut template: Vec<TradeInstruction> = Vec::with_capacity(candidate.pool_path.len());
        for i in 0..candidate.pool_path.len() {
            template.push(TradeInstruction {
                pool_id: candidate.pool_path[i],
                token_in: candidate.token_path[i],
                token_out: candidate.token_path[i + 1],
                amount_in: U256::ZERO,
                amount_out: U256::ZERO,
            });
        }

        let mut max_input = U256::MAX;
        for leg in &template {
            let pool = self.pools.iter().find(|p| p.metadata().id == leg.pool_id)
                .ok_or_else(|| ArlandaError::Internal("pool missing for local optimization".to_string()))?;
            let (r0, r1) = pool.reserves();
            let meta = pool.metadata();
            let reserve_in = if leg.token_in == meta.tokens[0] { r0 } else { r1 };
            // Cap candidate-cycle trade size to 1/20 (5%) of each leg reserve.
            let cap = reserve_in / U256::from(MAX_TRADE_FRACTION);
            if cap < max_input {
                max_input = cap;
            }
        }
        if max_input.is_zero() {
            return Ok(LocalOptimizationResult {
                instructions: vec![],
                converged: false,
                residual_norm: 0.0,
                iterations: 0,
                estimated_profit: U256::ZERO,
            });
        }

        let mut best_profit = U256::ZERO;
        let mut best_legs = Vec::new();
        // Binary-like probe schedule from very small to full capped input.
        let mut probes: Vec<U256> = PROBE_FRACTIONS
            .iter()
            .map(|d| max_input / U256::from(*d))
            .collect();
        probes.retain(|p| *p > U256::ZERO);
        probes.sort();
        probes.dedup();

        let mut iterations = 0usize;
        for probe in probes {
            iterations += 1;
            match tx_decomposer::simulate_cycle_amount(probe, &template, &self.pools) {
                Ok((final_out, simulated_legs)) if final_out > probe => {
                    let profit = final_out - probe;
                    if profit > best_profit {
                        best_profit = profit;
                        best_legs = simulated_legs;
                    }
                }
                _ => {}
            }
        }

        Ok(LocalOptimizationResult {
            instructions: best_legs,
            converged: best_profit > U256::ZERO,
            residual_norm: if candidate.total_weight < 0.0 { 0.0 } else { candidate.total_weight.abs() },
            iterations,
            estimated_profit: best_profit,
        })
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

        let instructions = solver.extract_arbitrage(&final_full_prices);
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

        let instructions = solver.extract_arbitrage(&full_prices);
        assert_eq!(instructions.len(), 1);
        assert_eq!(instructions[0].token_in, token_b);
        assert_eq!(instructions[0].token_out, token_a);
        assert!(instructions[0].amount_in > U256::ZERO);
        assert!(instructions[0].amount_out > U256::ZERO);
    }
}
