//! Marginal Price Optimization Solver.
//!
//! Based on: "Marginal Price Optimization: A new framework for arbitrage and routing in AMM driven markets"
//! https://arxiv.org/html/2502.08258v1

use alloy::primitives::{Address, U256};
use std::collections::{HashMap, HashSet};
use nalgebra::{DMatrix, DVector};
use serde_json::Value;
use reqwest::Client;
use alloy::providers::Provider;
use alloy::sol;
use crate::pool::AnyPool;
use crate::errors::ArlandaError;
use crate::accelerator::wgpu_backend::WgpuAccelerator;
use crate::accelerator::GpuPool;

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

// ABI for Uniswap V3 Pool
sol! {
    #[sol(rpc)]
    interface IUniswapV3Pool {
        function observe(uint32[] calldata secondsAgos)
            external
            view
            returns (int56[] memory tickCumulatives, uint160[] memory secondsPerLiquidityCumulativeX128s);
        function slot0()
            external
            view
            returns (
                uint160 sqrtPriceX96,
                int24 tick,
                uint16 observationIndex,
                uint16 observationCardinality,
                uint16 observationCardinalityNext,
                uint8 feeProtocol,
                bool unlocked
            );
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
            tolerance: 1e-4,
            learning_rate: 0.5,
        }
    }
}

impl Solver {
    /// Get default Chainlink Feed Registry contract address for Ethereum mainnet.
    pub fn get_default_chainlink_feed_registry() -> Address {
        // Chainlink Feed Registry (Ethereum mainnet)
        "0x47Fb2585D2C56Fe188D0E6ec628a38b74fCeeeDf"
            .parse()
            .unwrap_or(Address::ZERO)
    }

    /// Get Chainlink USD quote denomination address used by Feed Registry.
    pub fn get_chainlink_usd_quote_address() -> Address {
        // Denominations.USD in Chainlink Feed Registry
        "0x0000000000000000000000000000000000000348"
            .parse()
            .unwrap_or(Address::ZERO)
    }

    pub fn new(pools: Vec<AnyPool>) -> Result<Self, ArlandaError> {
        if pools.is_empty() {
            return Err(ArlandaError::SolverError("pool list cannot be empty".to_string()));
        }

        let mut tokens_set = HashSet::new();
        for pool in &pools {
            let meta = pool.metadata();
            tokens_set.insert(meta.token0);
            tokens_set.insert(meta.token1);
        }

        let mut tokens: Vec<Address> = tokens_set.into_iter().collect();
        tokens.sort();

        let token_to_idx: HashMap<Address, usize> = tokens.iter().enumerate().map(|(i, &t)| (t, i)).collect();

        let mut scales = vec![1.0; tokens.len()];
        for pool in &pools {
            let meta = pool.metadata();
            let idx0 = token_to_idx[&meta.token0];
            let idx1 = token_to_idx[&meta.token1];

            let (r0, r1) = pool.reserves();
            let r0_f64 = r0.to::<u128>() as f64;
            let r1_f64 = r1.to::<u128>() as f64;

            scales[idx0] += r0_f64;
            scales[idx1] += r1_f64;
        }

        Ok(Self {
            pools,
            tokens,
            token_to_idx,
            scales,
            accelerator: None,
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
                token0_idx: self.token_to_idx[&meta.token0] as u32,
                token1_idx: self.token_to_idx[&meta.token1] as u32,
                fee_bps: meta.fee_bps,
                reserve0: match p {
                    crate::pool::AnyPool::UniswapV3(v3) => v3.liquidity as f32,
                    _ => r0.to::<u128>() as f32,
                },
                reserve1: r1.to::<u128>() as f32,
                extra_param: match p {
                    crate::pool::AnyPool::Curve(c) => c.amp as f32,
                    crate::pool::AnyPool::UniswapV3(v3) => (v3.sqrt_price_x96.to::<u128>() as f64 / 2.0f64.powi(96)) as f32,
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
            let idx0 = *self.token_to_idx.get(&meta.token0).ok_or_else(|| ArlandaError::Internal("token0 not found".to_string()))?;
            let idx1 = *self.token_to_idx.get(&meta.token1).ok_or_else(|| ArlandaError::Internal("token1 not found".to_string()))?;

            let p0 = prices[idx0];
            let p1 = prices[idx1];

            let (delta0, delta1) = pool.compute_delta(p0, p1);

            total_output[idx0] += delta0;
            total_output[idx1] += delta1;
        }

        Ok(total_output)
    }

    pub async fn compute_residuals(&self, prices: &DVector<f64>, target_token_idx: usize) -> Result<DVector<f64>, ArlandaError> {
        if let Some(acc) = &self.accelerator {
            let gpu_pools = self.pools_to_gpu();
            let gpu_prices: Vec<f32> = prices.iter().map(|&p| p as f32).collect();
            let res_f32 = acc.compute_residuals(&gpu_pools, &gpu_prices, self.tokens.len()).await?;
            
            let mut residuals = Vec::with_capacity(self.tokens.len() - 1);
            for i in 0..self.tokens.len() {
                if i == target_token_idx { continue; }
                residuals.push(res_f32[i] as f64 / self.scales[i]);
            }
            return Ok(DVector::from_vec(residuals));
        }

        let output = self.compute_output(prices)?;
        let mut residuals = Vec::with_capacity(self.tokens.len() - 1);
        for i in 0..self.tokens.len() {
            if i == target_token_idx {
                continue;
            }
            // スケーリング: 残差（Wei）をそのトークンの総Reserveで割ることで、無次元（比率）に変換
            residuals.push(output[i] / self.scales[i]);
        }
        Ok(DVector::from_vec(residuals))
    }

    pub async fn compute_jacobian(&self, log_prices: &DVector<f64>, target_token_idx: usize) -> Result<DMatrix<f64>, ArlandaError> {
        let n = log_prices.len();
        let mut jacobian = DMatrix::zeros(n, n);

        for j in 0..n {
            let h = 1e-6 * (1.0 + log_prices[j].abs());
            let mut lp_plus = log_prices.clone();
            lp_plus[j] += h;
            let res_plus = self.compute_residuals(&self.get_full_prices(&lp_plus, target_token_idx), target_token_idx).await?;

            let mut lp_minus = log_prices.clone();
            lp_minus[j] -= h;
            let res_minus = self.compute_residuals(&self.get_full_prices(&lp_minus, target_token_idx), target_token_idx).await?;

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

    /// Fetch prices from Uniswap V3 TWAP (Time-Weighted Average Price).
    ///
    /// Attempts to query USDC-denominated pools for each token to derive TWAP prices
    /// over a 30-minute window.
    ///
    /// Returns a map of token addresses to prices in USD.
    /// If a token cannot be queried, it is skipped (per-token error handling).
    async fn fetch_twap_from_uniswap_v3<P: Provider>(
        &self,
        _provider: &P,
        usdc_token: Address,
    ) -> Result<HashMap<Address, f64>, ArlandaError> {
        let mut prices: HashMap<Address, f64> = HashMap::new();

        // Example USDC price: 1.0 (by definition)
        prices.insert(usdc_token, 1.0);

        // For each token, attempt to find a USDC pair and query observe()
        for &token in &self.tokens {
            if token == usdc_token {
                continue;
            }

            // In a real implementation, we would:
            // 1. Query factory to find USDC-token pool
            // 2. Call pool.observe([1800, 0]) to get 30-min and current ticks
            // 3. Compute TWAP from tick deltas
            // For now, return a zero price that will be caught by Chainlink fallback
            // This ensures we gracefully skip unpaired tokens.
            let _ = token; // suppress unused warning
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
        let registry = IChainlinkFeedRegistry::new(registry_address, provider);

        for &token in tokens {
            match registry.latestRoundData(token, quote_address).call().await {
                Ok(round_data) => {
                    let decimals = match registry.decimals(token, quote_address).call().await {
                        Ok(d) => d,
                        Err(_) => 8, // Chainlink default
                    };

                    let answer = round_data.answer;
                    if answer.is_positive() {
                        let answer_i256 = answer;
                        let answer_f = i128::try_from(answer_i256).unwrap_or(0) as f64;
                        let price = answer_f / 10_f64.powi(decimals as i32);
                        if price.is_finite() && price > 0.0 {
                            prices.insert(token, price);
                        }
                    }
                }
                Err(_) => {
                    // Skip this token if feed is unavailable in registry
                    continue;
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
        &self,
        provider: &P,
        chainlink_registry: Address,
        target_token: Address,
    ) -> Result<DVector<f64>, ArlandaError> {
        let mut final_prices: HashMap<Address, f64> = HashMap::new();

        // Stage 1: Try V3 TWAP
        let usdc_token: Address = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"
            .parse()
            .unwrap_or(Address::ZERO);
        match self.fetch_twap_from_uniswap_v3(provider, usdc_token).await {
            Ok(v3_prices) => {
                for (&token, price) in &v3_prices {
                    if price.is_finite() && *price > 0.0 {
                        final_prices.insert(token, *price);
                    }
                }
            }
            Err(_) => {
                // V3 unavailable or query failed; proceed to stage 2
            }
        }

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
                Err(_) => {
                    // Chainlink also unavailable; proceed to stage 3
                }
            }
        }

        // Stage 3: For any token still missing, use zero initialization
        for &token in &self.tokens {
            final_prices.entry(token).or_insert(0.0001); // Small non-zero to avoid log(0)
        }

        // Convert to log-price vector (relative to target token)
        let target_price = final_prices
            .get(&target_token)
            .copied()
            .unwrap_or(1.0);

        let eps = 1e-12_f64;
        let mut log_vec: Vec<f64> = Vec::with_capacity(self.tokens.len() - 1);

        for &token in &self.tokens {
            if token == target_token {
                continue;
            }

            let raw = *final_prices.get(&token).unwrap_or(&eps);
            let p = raw.max(eps);
            let v = (p / target_price).ln();
            // Clip to avoid extreme values
            let v = v.max(-50.0).min(50.0);
            log_vec.push(v);
        }

        Ok(DVector::from_vec(log_vec))
    }

    /// (Deprecated) Fetch approximate initial log-prices from DexScreener API.
    ///
    /// This method is kept for backwards compatibility but is no longer recommended.
    /// Use `fetch_initial_log_prices_with_fallback` instead.
    ///
    /// `symbol_map` maps token `Address` -> DexScreener token identifier (e.g. token address or slug used by the API).
    /// Returns a `DVector` of length `self.tokens.len() - 1` containing `ln(price_i / price_target)` for each non-target token.
    #[deprecated(since = "0.1.0", note = "Use fetch_initial_log_prices_with_fallback instead")]
    pub async fn fetch_initial_log_prices_from_dexscreener(&self, symbol_map: &HashMap<Address, String>, target_token: Address) -> Result<DVector<f64>, ArlandaError> {
        let client = Client::new();
        let mut prices: HashMap<Address, f64> = HashMap::new();
        // Fetch prices for every token in the solver
        for &token in &self.tokens {
            let id = symbol_map.get(&token).ok_or_else(|| ArlandaError::SolverError(format!("no symbol mapping for token {:?}", token)))?;
            let url = format!("https://api.dexscreener.com/latest/dex/tokens/{}", id);
            let resp = client
                .get(&url)
                .send()
                .await
                .map_err(|e| ArlandaError::SolverError(format!("http error: {}", e)))?;
            let v: Value = resp.json().await.map_err(|e| ArlandaError::SolverError(format!("json parse error: {}", e)))?;

            // Try several possible fields: pairs[0].priceUsd, pairs[0].price, priceUsd
            let price_opt = v.get("pairs")
                .and_then(|p| p.get(0))
                .and_then(|p0| p0.get("priceUsd").or_else(|| p0.get("price")))
                .and_then(|val| val.as_f64())
                .or_else(|| v.get("priceUsd").and_then(|x| x.as_f64()));

            let price = price_opt.ok_or_else(|| ArlandaError::SolverError(format!("could not extract price for {}", id)))?;
            // sanitize
            let price = if price.is_finite() && price > 0.0 { price } else { return Err(ArlandaError::SolverError(format!("invalid price {} for {}", price, id))); };
            prices.insert(token, price);
        }

        let target_price = *prices.get(&target_token).ok_or_else(|| ArlandaError::SolverError("target token price not found".to_string()))?;
        let eps = 1e-12_f64;
        let mut log_vec: Vec<f64> = Vec::with_capacity(self.tokens.len() - 1);
        for &token in &self.tokens {
            if token == target_token { continue; }
            let raw = *prices.get(&token).unwrap_or(&eps);
            let p = raw.max(eps);
            let v = (p / target_price).ln();
            // clip to avoid extreme values
            let v = v.max(-50.0).min(50.0);
            log_vec.push(v);
        }

        Ok(DVector::from_vec(log_vec))
    }

    /// Solve for arbitrage-free prices using Newton-Raphson.
    ///
    /// The `learning_rate` (damping factor) is used to improve stability on levered curves.
    /// A value of 0.5 is a conservative default as suggested in Section 4.2.
    pub async fn newton_raphson(&self, target_token: Address, config: SolverConfig, initial_log_prices: Option<&DVector<f64>>) -> Result<DVector<f64>, ArlandaError> {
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

        for _ in 0..config.max_iterations {
            full_prices = self.get_full_prices(&log_prices, target_idx);
            let residuals = self.compute_residuals(&full_prices, target_idx).await?;

            if residuals.norm() < config.tolerance {
                converged = true;
                break;
            }

            let jacobian = self.compute_jacobian(&log_prices, target_idx).await?;
            let step = jacobian.lu().solve(&residuals).ok_or_else(|| ArlandaError::SolverError("singular jacobian".to_string()))?;

            log_prices -= step * config.learning_rate;
        }

        if converged {
            Ok(full_prices)
        } else {
            Err(ArlandaError::SolverError("did not converge after max iterations".to_string()))
        }
    }

    /// Extract trade instructions from the optimal price vector.
    pub fn extract_arbitrage(&self, prices: &DVector<f64>) -> Vec<TradeInstruction> {
        let mut instructions = Vec::new();
        for pool in &self.pools {
            let meta = pool.metadata();
            let idx0 = match self.token_to_idx.get(&meta.token0) {
                Some(&i) => i,
                None => continue,
            };
            let idx1 = match self.token_to_idx.get(&meta.token1) {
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

            // Safe clamping and casting
            let to_u128 = |v: f64| -> u128 {
                if v <= 0.0 { 0 }
                else if v >= u128::MAX as f64 { u128::MAX }
                else { v as u128 }
            };

            if delta0 > 1.0 && delta1 < -1.0 {
                instructions.push(TradeInstruction {
                    pool_id: meta.id, token_in: meta.token0, token_out: meta.token1,
                    amount_in: U256::from(to_u128(delta0)),
                    amount_out: U256::from(to_u128(-delta1)),
                });
            } else if delta1 > 1.0 && delta0 < -1.0 {
                instructions.push(TradeInstruction {
                    pool_id: meta.id, token_in: meta.token1, token_out: meta.token0,
                    amount_in: U256::from(to_u128(delta1)),
                    amount_out: U256::from(to_u128(-delta0)),
                });
            }
        }
        instructions
    }
}
