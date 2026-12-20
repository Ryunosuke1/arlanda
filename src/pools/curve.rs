use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface ICurvePool {
        function balances(uint256 i) external view returns (uint256);
        function get_dy(int128 i, int128 j, uint256 dx) external view returns (uint256);
    }
    /// Curve CryptoSwap / Tricrypto-NG use uint256 coin indices for `get_dy`.
    #[sol(rpc)]
    interface ICurveCryptoPool {
        function get_dy(uint256 i, uint256 j, uint256 dx) external view returns (uint256);
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CurvePool {
    pub chain: Chain,
    pub id: Address,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub reserve0: U256,
    pub reserve1: U256,
    pub amp: u64,
    pub fee_ppm: u32,
    pub stale: bool,
    /// This pair's coin indices in the (possibly 3+-coin) pool. `[0,1]` for the
    /// common 2-coin StableSwap; Tricrypto pairs use the real indices (e.g. [2,0]).
    pub coin_index: [u8; 2],
    /// CryptoSwap pool (volatile assets): `get_dy` takes uint256 indices and the
    /// in-memory quote uses constant-product (reserves are value-balanced) rather
    /// than the StableSwap invariant.
    pub is_crypto: bool,
}

impl CurvePool {
    #[allow(clippy::too_many_arguments)] // pool constructor needs all fields; a builder would add indirection without clarity gain
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256, amp: u64, fee_ppm: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, amp, fee_ppm, stale: false, coin_index: [0, 1], is_crypto: false }
    }

    /// Mark this as a CryptoSwap pair with explicit coin indices.
    pub fn with_crypto(mut self, coin_index: [u8; 2]) -> Self {
        self.coin_index = coin_index;
        self.is_crypto = true;
        self
    }

    pub async fn refresh_many<P: Provider + Clone>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }

        const BATCH_SIZE: usize = 100;
        let n = pools.len();
        let mut start = 0;
        while start < n {
            let end = (start + BATCH_SIZE).min(n);
            // (id, coin index for reserve0, coin index for reserve1) — Tricrypto
            // pairs read non-[0,1] indices.
            let infos: Vec<(Address, u8, u8)> = pools[start..end].iter()
                .map(|p| (p.id, p.coin_index[0], p.coin_index[1]))
                .collect();

            let mut multicall = provider.multicall().dynamic();
            for &(id, i0, i1) in &infos {
                multicall = multicall
                    .add_dynamic(ICurvePool::new(id, provider).balances(U256::from(i0)))
                    .add_dynamic(ICurvePool::new(id, provider).balances(U256::from(i1)));
            }

            match multicall.aggregate().await {
                Ok(results) => {
                    for (k, pool) in pools[start..end].iter_mut().enumerate() {
                        pool.reserve0 = results[k * 2];
                        pool.reserve1 = results[k * 2 + 1];
                        pool.stale = false;
                    }
                }
                Err(_) => {
                    // One bad pool (reverting `balances`) fails the whole
                    // aggregate; fall back to per-pool reads so only the bad pool
                    // goes stale instead of aborting the entire refresh.
                    use futures::stream::{self, StreamExt};
                    let reads = stream::iter(infos.iter().cloned().enumerate())
                        .map(|(k, (id, i0, i1))| {
                            let provider = provider.clone();
                            async move {
                                let r = provider.multicall()
                                    .add(ICurvePool::new(id, &provider).balances(U256::from(i0)))
                                    .add(ICurvePool::new(id, &provider).balances(U256::from(i1)))
                                    .aggregate().await;
                                (k, r)
                            }
                        })
                        .buffer_unordered(8)
                        .collect::<Vec<_>>()
                        .await;
                    for (k, r) in reads {
                        let pool = &mut *pools[start + k];
                        match r {
                            Ok((b0, b1)) => { pool.reserve0 = b0; pool.reserve1 = b1; pool.stale = false; }
                            Err(_) => { pool.stale = true; }
                        }
                    }
                }
            }
            start = end;
        }

        Ok(())
    }
    
    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let (r0, r1) = provider
            .multicall()
            .add(ICurvePool::new(self.id, provider).balances(U256::from(self.coin_index[0])))
            .add(ICurvePool::new(self.id, provider).balances(U256::from(self.coin_index[1])))
            .aggregate()
            .await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.reserve0 = r0;
        self.reserve1 = r1;
        self.stale = false;
        Ok(())
    }
    
    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] { Ok(self.reserve0) }
        else if token == self.tokens[1] { Ok(self.reserve1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }

    /// Compute the stableswap invariant for a 2-token pool.
    /// Formula: D = A * 2 * (x + y) + 4*A*x*y / (x+y)
    ///
    /// # Arguments
    /// * `x` - Reserve of token 0 (in basis units, i.e., U256 as f64)
    /// * `y` - Reserve of token 1 (in basis units)
    /// * `amp` - Amplification coefficient (typically 1-1000)
    ///
    /// # Returns
    /// The invariant D as f64
    fn stableswap_invariant(x: f64, y: f64, amp: f64) -> f64 {
        let sum_xy = x + y;
        if sum_xy == 0.0 {
            return 0.0;
        }
        let prod_xy = x * y;
        amp * 2.0 * sum_xy + 4.0 * amp * prod_xy / sum_xy
    }

    /// Compute the output amount when swapping `amount_in` of token_in for token_out.
    /// Uses Newton-Raphson to find the new y value that preserves the invariant.
    ///
    /// # Arguments
    /// * `x_in` - Current reserve of input token
    /// * `y_in` - Current reserve of output token
    /// * `amount_in` - Amount being swapped in (after fee)
    /// * `amp` - Amplification coefficient
    ///
    /// # Returns
    /// The amount out
    fn compute_output_amount(x_in: f64, y_in: f64, amount_in: f64, amp: f64) -> f64 {
        if x_in <= 0.0 || y_in <= 0.0 || amount_in <= 0.0 {
            return 0.0;
        }

        // Compute D before swap
        let d = Self::stableswap_invariant(x_in, y_in, amp);

        // New x after swap
        let x_after = x_in + amount_in;

        // Newton-Raphson to find y such that invariant(x_after, y) = D
        let mut y = y_in;
        for _ in 0..20 {
            let f = Self::stableswap_invariant(x_after, y, amp) - d;
            let sum_xy = x_after + y;

            // Derivative dD/dy = A * 2 + 4*A*(x_after - y) / (x_after + y)
            let df_dy = if sum_xy != 0.0 {
                amp * 2.0 + 4.0 * amp * (x_after - y) / sum_xy
            } else {
                1.0
            };

            if df_dy == 0.0 {
                break;
            }

            let y_next = y - f / df_dy;

            // Check convergence
            if (y_next - y).abs() < 1e-8 {
                y = y_next;
                break;
            }

            y = y_next;
        }

        // Output is reduction in y
        (y_in - y).max(0.0)
    }
}

impl CurvePool {
    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        // Map the swap direction to the pool's real coin indices.
        let (i, j) = if token_in == self.tokens[0] {
            (self.coin_index[0], self.coin_index[1])
        } else {
            (self.coin_index[1], self.coin_index[0])
        };
        let amount_out = if self.is_crypto {
            ICurveCryptoPool::new(self.id, provider)
                .get_dy(U256::from(i), U256::from(j), amount_in)
                .call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?
        } else {
            ICurvePool::new(self.id, provider)
                .get_dy(i as i128, j as i128, amount_in)
                .call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?
        };
        Ok(QuoteResponse { amount_out, fee: U256::ZERO, price_impact_bps: 0 })
    }
}

impl Pool for CurvePool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }
    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) { 
            return Err(ArlandaError::UnsupportedPair(token_in, token_out)); 
        }

        let (r_in, r_out, decimals_in, decimals_out) = if token_in == self.tokens[0] {
            (self.reserve0, self.reserve1, self.token0_decimals, self.token1_decimals)
        } else {
            (self.reserve1, self.reserve0, self.token1_decimals, self.token0_decimals)
        };

        // CryptoSwap pools keep reserves value-balanced, so a constant-product
        // approximation on the raw reserves gives a reasonable in-memory quote
        // (the StableSwap invariant would be wrong for volatile assets). The exact
        // value is gated on-chain via get_dy.
        if self.is_crypto {
            let ri = crate::pool::u256_to_f64(r_in);
            let ro = crate::pool::u256_to_f64(r_out);
            if ri <= 0.0 || ro <= 0.0 { return Err(ArlandaError::InsufficientLiquidity); }
            let ain = crate::pool::u256_to_f64(amount_in) * (1.0 - self.fee_ppm as f64 / 1_000_000.0);
            let out = (ro * ain) / (ri + ain);
            if !out.is_finite() || out <= 0.0 { return Err(ArlandaError::InsufficientLiquidity); }
            return Ok(QuoteResponse { amount_out: U256::from(out as u128), fee: U256::ZERO, price_impact_bps: 0 });
        }

        // Normalize to 18 decimals for invariant calculation
        let r_in_f = crate::pool::u256_to_f64(r_in) * 10.0f64.powi(18 - decimals_in as i32);
        let r_out_f = crate::pool::u256_to_f64(r_out) * 10.0f64.powi(18 - decimals_out as i32);
        let amount_in_f = crate::pool::u256_to_f64(amount_in) * 10.0f64.powi(18 - decimals_in as i32);

        // Apply fee
        let fee_factor = 1.0 - (self.fee_ppm as f64 / 1_000_000.0);
        let amount_in_after_fee = amount_in_f * fee_factor;

        // Compute output using stableswap invariant
        let amp_f = self.amp as f64;
        let amount_out_f = Self::compute_output_amount(r_in_f, r_out_f, amount_in_after_fee, amp_f);

        // Denormalize from 18 decimals
        let amount_out_f_denorm = amount_out_f / 10.0f64.powi(18 - decimals_out as i32);

        // Safety clamping
        let amount_out = if amount_out_f_denorm.is_finite() && amount_out_f_denorm > 0.0 {
            U256::from(amount_out_f_denorm as u128)
        } else {
            return Err(ArlandaError::InsufficientLiquidity);
        };

        Ok(QuoteResponse { 
            amount_out, 
            fee: U256::ZERO, 
            price_impact_bps: 0 
        })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool { 
        (token_in == self.tokens[0] && token_out == self.tokens[1]) || (token_in == self.tokens[1] && token_out == self.tokens[0])
    }

    fn metadata(&self) -> PoolMetadata { 
        PoolMetadata { 
            id: self.id, 
            dex_type: DexType::Curve, 
            tokens: [self.tokens[0], self.tokens[1]],
            token0_decimals: self.token0_decimals,
            token1_decimals: self.token1_decimals,
            fee_ppm: self.fee_ppm
        }
    }

    fn pool_type(&self) -> PoolType { 
        PoolType::StableSwap 
    }

    fn is_stale(&self) -> bool { 
        self.stale 
    }

    fn reserves(&self) -> (U256, U256) { 
        (self.reserve0, self.reserve1) 
    }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        if !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }

        // CryptoSwap: size the move with the constant-product delta on raw
        // reserves (same as UniswapV2), consistent with the in-memory quote.
        if self.is_crypto {
            let r0 = crate::pool::u256_to_f64(self.reserve0);
            let r1 = crate::pool::u256_to_f64(self.reserve1);
            if r0 == 0.0 || r1 == 0.0 { return (0.0, 0.0); }
            let target = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
            if !target.is_finite() || target <= 0.0 { return (0.0, 0.0); }
            let current = r1 / r0;
            let gamma = 1.0 - self.fee_ppm as f64 / 1_000_000.0;
            if target < gamma * current {
                let next_r0 = (gamma * r0 * r1 / target).sqrt();
                let d0 = (next_r0 - r0) / gamma;
                let d1 = (r0 * r1 / (r0 + gamma * d0)) - r1;
                return (d0, d1);
            } else if target > current / gamma {
                let next_r1 = (target * gamma * r0 * r1).sqrt();
                let d1 = (next_r1 - r1) / gamma;
                let d0 = (r0 * r1 / (r1 + gamma * d1)) - r0;
                return (d0, d1);
            }
            return (0.0, 0.0);
        }

        // Normalize reserves to 18 decimals
        let r0 = crate::pool::u256_to_f64(self.reserve0) * 10.0f64.powi(18 - self.token0_decimals as i32);
        let r1 = crate::pool::u256_to_f64(self.reserve1) * 10.0f64.powi(18 - self.token1_decimals as i32);
        
        if r0 == 0.0 || r1 == 0.0 { 
            return (0.0, 0.0); 
        }

        // Target price ratio (adjusted for decimals)
        let target_ratio = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target_ratio.is_finite() || target_ratio <= 0.0 { return (0.0, 0.0); }

        // For stableswap, we seek a reserve configuration that minimizes slippage
        // while moving toward the target price ratio.
        // A simple heuristic: compute equilibrium reserves given the invariant and price ratio.

        let amp_f = self.amp as f64;
        let d = Self::stableswap_invariant(r0, r1, amp_f);

        // Desired r0' and r1' such that r1'/r0' = target_ratio and invariant is preserved
        // Solve: r1' = target_ratio * r0'
        //        invariant(r0', target_ratio * r0') = D

        let mut r0_eq = r0;
        for _ in 0..10 {
            let r1_eq = target_ratio * r0_eq;
            let inv = Self::stableswap_invariant(r0_eq, r1_eq, amp_f);

            if (inv - d).abs() < 1e-6 {
                break;
            }

            // Approximate Newton step
            let f = inv - d;
            let sum_xy = r0_eq + r1_eq;
            let df_dr0 = if sum_xy != 0.0 {
                amp_f * 2.0 * (1.0 + target_ratio) + 4.0 * amp_f * (target_ratio * r0_eq - r0_eq) / sum_xy
            } else {
                1.0
            };

            if df_dr0 != 0.0 {
                r0_eq -= f / df_dr0 * 0.5; // Damping for stability
            }
        }

        let r1_eq = target_ratio * r0_eq;

        // Denormalize deltas back to native token decimals
        let delta0 = (r0_eq - r0) / 10.0f64.powi(18 - self.token0_decimals as i32);
        let delta1 = (r1_eq - r1) / 10.0f64.powi(18 - self.token1_decimals as i32);

        // Bounds check
        if !delta0.is_finite() || !delta1.is_finite() {
            return (0.0, 0.0);
        }

        (delta0, delta1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Chain;
    use alloy::primitives::address;

    #[test]
    fn test_curve_quote_swap() {
        let t0 = crate::constants::USDC_ADDRESS;
        let t1 = address!("dAC17F958D2ee523a2206206994597C13D831ec7"); // USDT
        let pool = CurvePool::new(
            Chain::Ethereum, Address::ZERO, t0, t1, 18, 18,
            U256::from(1000) * U256::from(10u128.pow(18)),
            U256::from(1000) * U256::from(10u128.pow(18)),
            100, // amp
            400 // 400 ppm = 0.04% fee
        );

        let amount_in = U256::from(10u128.pow(18));
        let res = pool.quote_swap(t0, t1, amount_in).unwrap();
        println!("Curve amount_out: {}", res.amount_out);

        // Stableswap should have very low slippage near 1:1
        assert!(res.amount_out > U256::from(990) * U256::from(10u128.pow(15)));
    }

    #[test]
    fn test_curve_crypto_constant_product() {
        let t0 = crate::constants::WETH_ADDRESS;
        let t1 = address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599"); // WBTC
        // Crypto pair with explicit pool coin indices [2,1] (WETH=2, WBTC=1).
        let pool = CurvePool::new(
            Chain::Ethereum, Address::ZERO, t0, t1, 18, 8,
            U256::from(1000u64) * U256::from(10u128.pow(18)),
            U256::from(1000u64) * U256::from(10u128.pow(8)),
            0, 300,
        ).with_crypto([2, 1]);
        assert!(pool.is_crypto);
        assert_eq!(pool.coin_index, [2, 1]);
        // Constant-product on equal raw reserves: ~0.997 out for 1 in (0.3% fee).
        let amount_in = U256::from(10u128.pow(18));
        let res = pool.quote_swap(t0, t1, amount_in).unwrap();
        assert!(res.amount_out > U256::from(99u64) * U256::from(10u128.pow(6)));
        assert!(res.amount_out < U256::from(10u128.pow(8)));
    }

    #[test]
    fn test_curve_compute_delta() {
        let t0 = crate::constants::USDC_ADDRESS;
        let t1 = address!("dAC17F958D2ee523a2206206994597C13D831ec7"); // USDT
        let pool = CurvePool::new(
            Chain::Ethereum, Address::ZERO, t0, t1, 18, 18,
            U256::from(1000) * U256::from(10u128.pow(18)),
            U256::from(1000) * U256::from(10u128.pow(18)),
            100,
            400
        );

        let (d0, d1) = pool.compute_delta(1.001, 1.0);
        assert!(d0 < 0.0);
        assert!(d1 > 0.0);
    }
}
