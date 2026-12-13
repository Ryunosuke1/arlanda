use alloy::primitives::{Address, B256, U256};
use alloy::providers::Provider;
use alloy::sol;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::{DexType, Pool, PoolMetadata, PoolType, QuoteResponse};

sol! {
    #[sol(rpc)]
    interface IBalancerVault {
        function getPoolTokens(bytes32 poolId) external view returns (
            address[] tokens,
            uint256[] balances,
            uint256 lastChangeBlock
        );
    }
}

#[derive(Debug, Clone)]
pub struct BalancerPool {
    pub chain: Chain,
    pub id: Address,
    pub pool_address: Address,
    pub pool_id: B256,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub reserve0: U256,
    pub reserve1: U256,
    pub weight0: U256,
    pub weight1: U256,
    pub fee_ppm: u32,
    pub stale: bool,
}

impl BalancerPool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain: Chain,
        id: Address,
        pool_address: Address,
        pool_id: B256,
        token0: Address,
        token1: Address,
        token0_decimals: u8,
        token1_decimals: u8,
        reserve0: U256,
        reserve1: U256,
        weight0: U256,
        weight1: U256,
        fee_ppm: u32,
    ) -> Self {
        Self {
            chain,
            id,
            pool_address,
            pool_id,
            tokens: [token0, token1],
            token0_decimals,
            token1_decimals,
            reserve0,
            reserve1,
            weight0,
            weight1,
            fee_ppm,
            stale: false,
        }
    }

    pub async fn refresh_many<P: Provider>(
        provider: &P,
        pools: &mut [&mut Self],
    ) -> Result<(), ArlandaError> {
        for batch in pools.chunks_mut(100) {
            let mut multicall = provider.multicall().dynamic();
            for pool in batch.iter() {
                multicall = multicall.add_dynamic(
                    IBalancerVault::new(crate::constants::BALANCER_VAULT_ADDRESS, provider)
                        .getPoolTokens(pool.pool_id),
                );
            }
            let results = multicall
                .aggregate()
                .await
                .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
            for (pool, result) in batch.iter_mut().zip(results) {
                let pool = &mut **pool;
                let i0 = result.tokens.iter().position(|t| *t == pool.tokens[0]);
                let i1 = result.tokens.iter().position(|t| *t == pool.tokens[1]);
                let (Some(i0), Some(i1)) = (i0, i1) else {
                    pool.stale = true;
                    continue;
                };
                pool.reserve0 = result.balances[i0];
                pool.reserve1 = result.balances[i1];
                pool.stale = false;
            }
        }
        Ok(())
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let result = IBalancerVault::new(crate::constants::BALANCER_VAULT_ADDRESS, provider)
            .getPoolTokens(self.pool_id)
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let i0 = result
            .tokens
            .iter()
            .position(|t| *t == self.tokens[0])
            .ok_or(ArlandaError::InsufficientLiquidity)?;
        let i1 = result
            .tokens
            .iter()
            .position(|t| *t == self.tokens[1])
            .ok_or(ArlandaError::InsufficientLiquidity)?;
        self.reserve0 = result.balances[i0];
        self.reserve1 = result.balances[i1];
        self.stale = false;
        Ok(())
    }

    pub async fn balance_of<P: Provider>(
        &self,
        _provider: &P,
        token: Address,
    ) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] {
            Ok(self.reserve0)
        } else if token == self.tokens[1] {
            Ok(self.reserve1)
        } else {
            Err(ArlandaError::UnsupportedPair(token, Address::ZERO))
        }
    }

    pub async fn eth_call_quote<P: Provider>(
        &self,
        _provider: &P,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<QuoteResponse, ArlandaError> {
        self.quote_swap(token_in, token_out, amount_in)
    }

    fn weighted_output(
        balance_in: f64,
        balance_out: f64,
        amount_in: f64,
        weight_in: f64,
        weight_out: f64,
    ) -> f64 {
        if balance_in <= 0.0
            || balance_out <= 0.0
            || amount_in <= 0.0
            || weight_in <= 0.0
            || weight_out <= 0.0
        {
            return 0.0;
        }
        balance_out * (1.0 - (balance_in / (balance_in + amount_in)).powf(weight_in / weight_out))
    }

    fn scaling_factor(decimals: u8) -> Option<f64> {
        (decimals <= 18).then(|| 10.0f64.powi(18 - decimals as i32))
    }
}

impl Pool for BalancerPool {
    fn tokens(&self) -> &[Address] {
        &self.tokens
    }

    fn quote_swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) {
            return Err(ArlandaError::UnsupportedPair(token_in, token_out));
        }
        if self.stale {
            return Err(ArlandaError::InvalidState("stale".into()));
        }
        let (balance_in, balance_out, weight_in, weight_out, decimals_in, decimals_out) =
            if token_in == self.tokens[0] {
                (
                    self.reserve0,
                    self.reserve1,
                    self.weight0,
                    self.weight1,
                    self.token0_decimals,
                    self.token1_decimals,
                )
            } else {
                (
                    self.reserve1,
                    self.reserve0,
                    self.weight1,
                    self.weight0,
                    self.token1_decimals,
                    self.token0_decimals,
                )
            };
        let (Some(scaling_in), Some(scaling_out)) = (
            Self::scaling_factor(decimals_in),
            Self::scaling_factor(decimals_out),
        ) else {
            return Err(ArlandaError::InvalidState(
                "Balancer token decimals exceed 18".into(),
            ));
        };
        if balance_in.is_zero() || balance_out.is_zero() {
            return Err(ArlandaError::InsufficientLiquidity);
        }
        let amount = crate::pool::u256_to_f64(amount_in) * scaling_in;
        let fee_factor = 1.0 - self.fee_ppm as f64 / 1_000_000.0;
        let amount_after_fee = amount * fee_factor;
        let output = Self::weighted_output(
            crate::pool::u256_to_f64(balance_in) * scaling_in,
            crate::pool::u256_to_f64(balance_out) * scaling_out,
            amount_after_fee,
            crate::pool::u256_to_f64(weight_in),
            crate::pool::u256_to_f64(weight_out),
        ) / scaling_out;
        if !output.is_finite() || output <= 0.0 || output > u128::MAX as f64 {
            return Err(ArlandaError::InsufficientLiquidity);
        }
        Ok(QuoteResponse {
            amount_out: U256::from(output as u128),
            fee: amount_in.saturating_mul(U256::from(self.fee_ppm)) / U256::from(1_000_000u32),
            price_impact_bps: 0,
        })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.tokens[0] && token_out == self.tokens[1])
            || (token_in == self.tokens[1] && token_out == self.tokens[0])
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata {
            id: self.id,
            dex_type: DexType::Balancer,
            tokens: self.tokens,
            token0_decimals: self.token0_decimals,
            token1_decimals: self.token1_decimals,
            fee_ppm: self.fee_ppm,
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
        if !p0.is_finite() || !p1.is_finite() || p0 <= 0.0 || p1 <= 0.0 {
            return (0.0, 0.0);
        }
        let x = crate::pool::u256_to_f64(self.reserve0);
        let y = crate::pool::u256_to_f64(self.reserve1);
        let w0 = crate::pool::u256_to_f64(self.weight0);
        let w1 = crate::pool::u256_to_f64(self.weight1);
        if x <= 0.0 || y <= 0.0 || w0 <= 0.0 || w1 <= 0.0 {
            return (0.0, 0.0);
        }
        let target =
            (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        let fee_factor = 1.0 - self.fee_ppm as f64 / 1_000_000.0;
        let current = y * w0 / (x * w1);
        if target.is_finite() && target > 0.0 && (target / current - 1.0).abs() <= 1.0 - fee_factor
        {
            return (0.0, 0.0);
        }
        let ratio = target * w1 / w0;
        let exponent = w1 / (w0 + w1);
        let x_eq = x * ((y / x) / ratio).powf(exponent);
        let y_eq = ratio * x_eq;
        let d0 = x_eq - x;
        let d1 = y_eq - y;
        if d0.is_finite() && d1.is_finite() {
            (d0, d1)
        } else {
            (0.0, 0.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn equal_weight_quote_matches_constant_product_exactly() {
        let token0 = address!("0000000000000000000000000000000000000001");
        let token1 = address!("0000000000000000000000000000000000000002");
        let pool = BalancerPool::new(
            Chain::Ethereum,
            address!("0000000000000000000000000000000000000003"),
            address!("0000000000000000000000000000000000000003"),
            B256::ZERO,
            token0,
            token1,
            18,
            18,
            U256::from(10_000u64),
            U256::from(10_000u64),
            U256::from(50),
            U256::from(50),
            0,
        );

        assert_eq!(
            pool.quote_swap(token0, token1, U256::from(1_000u64))
                .unwrap()
                .amount_out,
            U256::from(909u64)
        );
    }

    #[test]
    fn fee_is_applied_before_weighted_swap_math() {
        let token0 = address!("0000000000000000000000000000000000000001");
        let token1 = address!("0000000000000000000000000000000000000002");
        let pool = BalancerPool::new(
            Chain::Ethereum,
            address!("0000000000000000000000000000000000000003"),
            address!("0000000000000000000000000000000000000003"),
            B256::ZERO,
            token0,
            token1,
            18,
            18,
            U256::from(10_000u64),
            U256::from(10_000u64),
            U256::from(50),
            U256::from(50),
            10_000,
        );

        let quote = pool
            .quote_swap(token0, token1, U256::from(1_000u64))
            .unwrap();
        assert_eq!(quote.amount_out, U256::from(900u64));
        assert_eq!(quote.fee, U256::from(10u64));
    }

    #[test]
    fn quote_normalizes_tokens_with_different_decimals() {
        let token0 = address!("0000000000000000000000000000000000000001");
        let token1 = address!("0000000000000000000000000000000000000002");
        let pool = BalancerPool::new(
            Chain::Ethereum,
            address!("0000000000000000000000000000000000000003"),
            address!("0000000000000000000000000000000000000003"),
            B256::ZERO,
            token0,
            token1,
            18,
            6,
            U256::from(10_000u64) * U256::from(10u64.pow(18)),
            U256::from(10_000u64) * U256::from(10u64.pow(6)),
            U256::from(50),
            U256::from(50),
            0,
        );

        assert_eq!(
            pool.quote_swap(
                token0,
                token1,
                U256::from(1_000u64) * U256::from(10u64.pow(18))
            )
            .unwrap()
            .amount_out,
            U256::from(909_090_909u64)
        );
    }
}
