use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface ISky {
        function convertToAssets(uint256 shares) external view returns (uint256);
    }
}

#[derive(Debug, Clone)]
pub struct SkyPool {
    pub chain: Chain,
    pub id: Address,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub reserve0: U256,
    pub reserve1: U256,
    pub fee_bps: u32,
    pub stale: bool,
    /// Rate for variable-rate pairs (e.g., sUSDS/USDS)
    /// Represented as RAY (1 RAY = 1e27)
    pub rate: Option<U256>,
}

const RAY: u128 = 1_000_000_000_000_000_000_000_000_000u128;

impl SkyPool {
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256, fee_bps: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, fee_bps, stale: false, rate: None }
    }

    /// Create a 1:1 USDS/USDC pair
    pub fn usds_usdc_pair(chain: Chain, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8) -> Self {
        Self { chain, id: Address::ZERO, tokens: [token0, token1],
            token0_decimals,
            token1_decimals,
            reserve0: U256::MAX,
            reserve1: U256::MAX,
            fee_bps: 0,
            stale: false,
            rate: None,
        }
    }

    /// Create a sUSDS/USDS pair with variable rate
    pub fn susds_usds_pair(chain: Chain, susds: Address, usds: Address, susds_decimals: u8, usds_decimals: u8, rate: U256) -> Self {
        Self {
            chain,
            id: Address::ZERO,
            tokens: [susds, usds],
            token0_decimals: susds_decimals,
            token1_decimals: usds_decimals,
            reserve0: U256::MAX,
            reserve1: U256::MAX,
            fee_bps: 0,
            stale: false,
            rate: Some(rate),
        }
    }

    pub async fn refresh_many<P: Provider>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }

        let mut variable_rate_pools: Vec<&mut SkyPool> = pools.iter_mut()
            .map(|p| &mut **p)
            .filter(|p| p.rate.is_some())
            .collect();

        if variable_rate_pools.is_empty() {
            for pool in pools.iter_mut() {
                pool.stale = false;
            }
            return Ok(());
        }

        const BATCH_SIZE: usize = 100;
        for chunk in variable_rate_pools.chunks_mut(BATCH_SIZE) {
            let mut multicall = provider.multicall().dynamic();
            for pool in chunk.iter() {
                // Use token0 (sUSDS) as the vault address
                multicall = multicall.add_dynamic(ISky::new(pool.tokens[0], provider).convertToAssets(U256::from(1_000_000_000_000_000_000u128)));
            }

            let results = multicall.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;

            for (pool, res) in chunk.iter_mut().zip(results) {
                pool.rate = Some(res * U256::from(1_000_000_000u128));
                pool.stale = false;
            }
        }

        // Ensure fixed-rate pools are also marked as not stale
        for pool in pools.iter_mut() {
            if pool.rate.is_none() {
                pool.stale = false;
            }
        }

        Ok(())
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        if self.rate.is_some() {
            // sUSDS/USDS variable rate swap
            // Use token0 (sUSDS) as the vault address
            let sky = ISky::new(self.tokens[0], provider);
            
            // Query 1.0 sUSDS (1e18) to get its value in USDS
            match sky.convertToAssets(U256::from(1_000_000_000_000_000_000u128)).call().await {
                Ok(resp) => {
                    // convertToAssets returns uint256 directly
                    self.rate = Some(resp * U256::from(1_000_000_000u128));
                    self.stale = false;
                }
                Err(e) => {
                    tracing::warn!("Failed to refresh Sky rate for {:?}: {:?}", self.tokens[0], e);
                    self.stale = true;
                }
            }
        } else {
            self.stale = false;
        }
        Ok(())
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] { Ok(self.reserve0) }
        else if token == self.tokens[1] { Ok(self.reserve1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }
}

impl SkyPool {
    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let fee = U256::ZERO;
        if let Some(_) = self.rate {
            let sky = ISky::new(self.tokens[0], provider);
            let resp = sky.convertToAssets(amount_in).call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
            let amount_out = if token_in == self.tokens[0] {
                resp
            } else {
                (amount_in * U256::from(1_000_000_000_000_000_000_000_000_000u128)) / self.rate.unwrap_or(U256::from(1_000_000_000_000_000_000_000_000_000u128))
            };
            return Ok(QuoteResponse { amount_out, fee, price_impact_bps: 0 });
        }
        let amount_out = if token_in == self.tokens[0] {
            if self.token0_decimals >= self.token1_decimals {
                amount_in / U256::from(10u128.pow((self.token0_decimals - self.token1_decimals) as u32))
            } else {
                amount_in * U256::from(10u128.pow((self.token1_decimals - self.token0_decimals) as u32))
            }
        } else {
            if self.token1_decimals >= self.token0_decimals {
                amount_in / U256::from(10u128.pow((self.token1_decimals - self.token0_decimals) as u32))
            } else {
                amount_in * U256::from(10u128.pow((self.token0_decimals - self.token1_decimals) as u32))
            }
        };
        Ok(QuoteResponse { amount_out, fee, price_impact_bps: 0 })
    }
}

impl Pool for SkyPool {
    fn tokens(&self) -> &[Address] { &self.tokens }
    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) {
            return Err(ArlandaError::Internal("Token pair not supported in this pool".to_string()));
        }

        let fee = U256::ZERO;

        if let Some(rate) = self.rate {
            // sUSDS/USDS variable rate swap
            // rate is in RAY (1 RAY = 1e27)
            let amount_out = if token_in == self.tokens[0] {
                // sUSDS -> USDS: (sUSDS amount * rate) / 1e27 = USDS amount
                // Actually Sky rate is usually Assets per Share.
                // convertToAssets(shares) = shares * rate / 1e18 (if decimals are 18)
                // In my refresh(): self.rate = resp * 1e9, where resp is convertToAssets(1e18).
                // So self.rate is assets per 1e18 shares, scaled by 1e9 to be RAY.
                // amount_out = amount_in * rate / RAY
                (amount_in * rate) / U256::from(RAY)
            } else {
                // USDS -> sUSDS: (USDS amount * 1e27) / rate = sUSDS amount
                (amount_in * U256::from(RAY)) / rate
            };

            return Ok(QuoteResponse {
                amount_out,
                fee,
                price_impact_bps: 0,
            });
        }

        // 1:1 pair (USDS/USDC)
        let amount_out = if token_in == self.tokens[0] {
            // token0 -> token1 (e.g. USDS 18 dec -> USDC 6 dec)
            if self.token0_decimals >= self.token1_decimals {
                amount_in / U256::from(10u128.pow((self.token0_decimals - self.token1_decimals) as u32))
            } else {
                amount_in * U256::from(10u128.pow((self.token1_decimals - self.token0_decimals) as u32))
            }
        } else {
            // token1 -> token0 (e.g. USDC 6 dec -> USDS 18 dec)
            if self.token1_decimals >= self.token0_decimals {
                amount_in / U256::from(10u128.pow((self.token1_decimals - self.token0_decimals) as u32))
            } else {
                amount_in * U256::from(10u128.pow((self.token0_decimals - self.token1_decimals) as u32))
            }
        };

        Ok(QuoteResponse {
            amount_out: amount_out,
            fee,
            price_impact_bps: 0,
        })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.tokens[0] && token_out == self.tokens[1]) ||
        (token_in == self.tokens[1] && token_out == self.tokens[0])
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata {
            id: self.id,
            dex_type: DexType::Sky,
            tokens: [self.tokens[0], self.tokens[1]],
            token0_decimals: self.token0_decimals,
            token1_decimals: self.token1_decimals,
            fee_ppm: self.fee_bps * 100,
        }
    }

    fn pool_type(&self) -> PoolType {
        PoolType::AMM
    }

    fn is_stale(&self) -> bool {
        self.stale
    }

    fn reserves(&self) -> (U256, U256) {
        (self.reserve0, self.reserve1)
    }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        let target_rate = if let Some(rate) = self.rate {
            // sUSDS/USDS. rate is assets per share in RAY.
            crate::pool::u256_to_f64(rate) / (RAY as f64)
        } else {
            // USDS/USDC. 1:1 in terms of "human" units.
            10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32)
        };

        if !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
        let current_rate = p0 / p1;
        
        // SkyPool is a fixed-rate bridge. Modeling it as an AMM with finite liquidity
        // helps the solver converge, but it must be small enough to avoid unrealistic trades.
        // We use a small virtual liquidity (e.g., 10 tokens) to ensure it stays near the target rate.
        let virtual_liquidity = 10.0 * 10.0f64.powi(self.token0_decimals as i32); 
        
        let ratio = target_rate / current_rate;
        // Use a linear approximation for small deviations to improve stability
        let delta_x = virtual_liquidity * (ratio - 1.0);
        let delta_y = -delta_x * target_rate;

        if delta_x.abs() > 1e25 {
            tracing::warn!("SkyPool extreme delta: id={:?}, p0={:.4e}, p1={:.4e}, target={:.4e}, dx={:.4e}, dy={:.4e}", 
                self.id, p0, p1, target_rate, delta_x, delta_y);
        }

        (delta_x, delta_y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Chain;

    #[test]
    fn test_sky_usds_usdc_quote() {
        let usds = crate::constants::USDS_ADDRESS;
        let usdc = crate::constants::USDC_ADDRESS;
        let pool = SkyPool::usds_usdc_pair(Chain::Ethereum, usds, usdc, 18, 6);

        // 1 USDS (18 dec) -> USDC (6 dec)
        let amount_in = U256::from(10u128.pow(18));
        let res = pool.quote_swap(usds, usdc, amount_in).unwrap();
        assert_eq!(res.amount_out, U256::from(10u128.pow(6)));

        // 1 USDC (6 dec) -> USDS (18 dec)
        let amount_in_2 = U256::from(10u128.pow(6));
        let res_2 = pool.quote_swap(usdc, usds, amount_in_2).unwrap();
        assert_eq!(res_2.amount_out, U256::from(10u128.pow(18)));
    }

    #[test]
    fn test_sky_susds_usds_quote() {
        let susds = crate::constants::SUSDS_ADDRESS;
        let usds = crate::constants::USDS_ADDRESS;

        // Rate: 1.1 USDS per sUSDS
        let rate = U256::from(11) * U256::from(RAY) / U256::from(10);
        let pool = SkyPool::susds_usds_pair(Chain::Ethereum, susds, usds, 18, 18, rate);

        // 1 sUSDS -> 1.1 USDS
        let amount_in = U256::from(10u128.pow(18));
        let res = pool.quote_swap(susds, usds, amount_in).unwrap();
        assert_eq!(res.amount_out, U256::from(11) * U256::from(10u128.pow(17)));
    }
}
