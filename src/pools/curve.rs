//! Curve-style stableswap pool.

use async_trait::async_trait;
use ethers::prelude::*;
use std::sync::Arc;

use crate::pool::{DexType, Pool, PoolMetadata, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

abigen!(
    ICurvePool,
    r#"[
        function balances(uint256 i) external view returns (uint256)
    ]"#,
);

#[derive(Debug, Clone)]
pub struct CurvePool {
    pub id: Address,
    pub token0: Address,
    pub token1: Address,
    pub reserve0: U256,
    pub reserve1: U256,
    pub amp: u64,
    pub fee_bps: u32,
    pub stale: bool,
}

impl CurvePool {
    pub fn new(
        id: Address,
        token0: Address,
        token1: Address,
        reserve0: U256,
        reserve1: U256,
        amp: u64,
        fee_bps: u32,
    ) -> Self {
        Self {
            id,
            token0,
            token1,
            reserve0,
            reserve1,
            amp,
            fee_bps,
            stale: false,
        }
    }
}

#[async_trait]
impl Pool for CurvePool {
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
            return Err(ArlandaError::InvalidState("pool state is stale".to_string()));
        }

        let (reserve_in, reserve_out) = if token_in == self.token0 {
            (self.reserve0, self.reserve1)
        } else {
            (self.reserve1, self.reserve0)
        };

        if reserve_in.is_zero() || reserve_out.is_zero() {
            return Err(ArlandaError::InsufficientLiquidity);
        }

        let fee_denom = U256::from(10_000u32);
        let fee_num = U256::from(10_000u32 - self.fee_bps);

        let amount_in_with_fee = amount_in
            .checked_mul(fee_num)
            .ok_or_else(|| ArlandaError::Internal("overflow in fee calculation".to_string()))?
            / fee_denom;

        let numerator = amount_in_with_fee
            .checked_mul(reserve_out)
            .ok_or_else(|| ArlandaError::Internal("overflow in numerator".to_string()))?;

        let denominator = reserve_in
            .checked_add(amount_in_with_fee)
            .ok_or_else(|| ArlandaError::Internal("overflow in denominator".to_string()))?;

        let amount_out = numerator / denominator;

        if amount_out.is_zero() || amount_out > reserve_out {
            return Err(ArlandaError::InsufficientLiquidity);
        }

        let fee = amount_in
            .checked_mul(U256::from(self.fee_bps))
            .map(|v| v / fee_denom)
            .unwrap_or(U256::zero());

        let price_impact_bps = if !reserve_in.is_zero() {
            let impact = amount_in.saturating_mul(U256::from(10_000u32)) / reserve_in;
            impact.min(U256::from(u32::MAX)).as_u32()
        } else {
            0
        };

        Ok(QuoteResponse {
            amount_out,
            fee,
            price_impact_bps,
        })
    }

    async fn balance_of(&self, _provider: Arc<Provider<Http>>, token: Address) -> Result<U256, ArlandaError> {
        if token == self.token0 {
            Ok(self.reserve0)
        } else if token == self.token1 {
            Ok(self.reserve1)
        } else {
            Err(ArlandaError::UnsupportedPair(token, Address::zero()))
        }
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.token0 && token_out == self.token1)
            || (token_in == self.token1 && token_out == self.token0)
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata {
            id: self.id,
            dex_type: DexType::Curve,
            token0: self.token0,
            token1: self.token1,
            fee_bps: self.fee_bps,
        }
    }

    fn pool_type(&self) -> PoolType {
        PoolType::StableSwap
    }

    fn is_stale(&self) -> bool {
        self.stale
    }

    async fn refresh(&mut self, provider: Arc<Provider<Http>>) -> Result<(), ArlandaError> {
        let pool = ICurvePool::new(self.id, provider);
        self.reserve0 = pool.balances(0.into()).call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.reserve1 = pool.balances(1.into()).call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.stale = false;
        Ok(())
    }

    fn reserves(&self) -> (U256, U256) {
        (self.reserve0, self.reserve1)
    }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        if !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 || p0 <= 0.0 {
            return (0.0, 0.0);
        }

        let r0_f = self.reserve0.as_u128() as f64;
        let r1_f = self.reserve1.as_u128() as f64;
        if r0_f == 0.0 || r1_f == 0.0 { return (0.0, 0.0); }

        let gamma = 1.0 - (self.fee_bps as f64 / 10000.0);
        let k = r0_f * r1_f;
        let target_p = p0 / p1;
        if !target_p.is_finite() || target_p <= 0.0 { return (0.0, 0.0); }
        let current_p = r1_f / r0_f;

        if target_p < gamma * current_p {
            let next_r0_virtual = (gamma * k / target_p).sqrt();
            let delta0 = (next_r0_virtual - r0_f) / gamma;
            let denom = r0_f + gamma * delta0;
            if denom <= 0.0 { return (0.0, 0.0); }
            let delta1 = (k / denom) - r1_f;
            (delta0, delta1)
        } else if target_p > current_p / gamma {
            let next_r1_virtual = (target_p * gamma * k).sqrt();
            let delta1 = (next_r1_virtual - r1_f) / gamma;
            let denom = r1_f + gamma * delta1;
            if denom <= 0.0 { return (0.0, 0.0); }
            let delta0 = (k / denom) - r0_f;
            (delta0, delta1)
        } else {
            (0.0, 0.0)
        }
    }
}
