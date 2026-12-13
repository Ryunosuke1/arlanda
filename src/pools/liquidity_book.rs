use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::{DexType, Pool, PoolMetadata, PoolType, QuoteResponse};
use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;

sol! {
    #[sol(rpc)]
    interface ILiquidityBookPair {
        function getTokenX() external view returns (address);
        function getTokenY() external view returns (address);
        function getActiveId() external view returns (uint24);
        function getBinStep() external view returns (uint16);
        function getBin(uint24 id) external view returns (uint128 binReserveX, uint128 binReserveY);
        function getSwapOut(uint128 amountIn, bool swapForY)
            external view returns (uint128 amountInLeft, uint128 amountOut, uint128 fee);
    }
}

/// Offline solver quotes approximate only the active bin at a fixed 30 bps.
/// Use `eth_call_quote` for the pair's exact multi-bin, dynamic-fee quote.
#[derive(Debug, Clone)]
pub struct LiquidityBookPool {
    pub chain: Chain,
    pub id: Address,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub active_id: u32,
    pub bin_step: u16,
    pub reserve_x: U256,
    pub reserve_y: U256,
    pub fee_ppm: u32,
    pub stale: bool,
}

impl LiquidityBookPool {
    pub fn new(
        chain: Chain,
        id: Address,
        token_x: Address,
        token_y: Address,
        token_x_decimals: u8,
        token_y_decimals: u8,
        bin_step: u16,
    ) -> Self {
        Self {
            chain,
            id,
            tokens: [token_x, token_y],
            token0_decimals: token_x_decimals,
            token1_decimals: token_y_decimals,
            active_id: 1 << 23,
            bin_step,
            reserve_x: U256::ZERO,
            reserve_y: U256::ZERO,
            fee_ppm: 3000,
            stale: true,
        }
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let pair = ILiquidityBookPair::new(self.id, provider);
        self.tokens = [
            pair.getTokenX()
                .call()
                .await
                .map_err(|e| ArlandaError::RpcError(e.to_string()))?,
            pair.getTokenY()
                .call()
                .await
                .map_err(|e| ArlandaError::RpcError(e.to_string()))?,
        ];
        let active_id = pair
            .getActiveId()
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let bin_step = pair
            .getBinStep()
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let reserves = pair
            .getBin(active_id)
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.active_id = active_id.as_limbs()[0] as u32;
        self.bin_step = bin_step;
        self.reserve_x = U256::from(reserves.binReserveX);
        self.reserve_y = U256::from(reserves.binReserveY);
        self.stale = false;
        Ok(())
    }

    pub async fn eth_call_quote<P: Provider>(
        &self,
        provider: &P,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) {
            return Err(ArlandaError::UnsupportedPair(token_in, token_out));
        }

        let amount_in_u128 = if amount_in > U256::from(u128::MAX) {
            return Err(ArlandaError::InsufficientLiquidity);
        } else {
            amount_in.as_limbs()[0] as u128
        };
        let quote = ILiquidityBookPair::new(self.id, provider)
            .getSwapOut(amount_in_u128, token_in == self.tokens[0])
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        if quote.amountInLeft != 0 {
            return Err(ArlandaError::InsufficientLiquidity);
        }
        Ok(QuoteResponse {
            amount_out: U256::from(quote.amountOut),
            fee: U256::from(quote.fee),
            price_impact_bps: 0,
        })
    }

    pub async fn balance_of<P: Provider>(
        &self,
        _provider: &P,
        token: Address,
    ) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] {
            Ok(self.reserve_x)
        } else if token == self.tokens[1] {
            Ok(self.reserve_y)
        } else {
            Err(ArlandaError::UnsupportedPair(token, Address::ZERO))
        }
    }

    fn active_bin_price(&self) -> f64 {
        let exponent = self.active_id as i64 - (1 << 23);
        (1.0 + self.bin_step as f64 / 10_000.0).powf(exponent as f64)
    }
}

impl Pool for LiquidityBookPool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> {
        self.tokens
            .iter()
            .map(|token| crate::token_id::TokenId::evm(*token))
            .collect()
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
        if amount_in > U256::from(u128::MAX) {
            return Err(ArlandaError::InsufficientLiquidity);
        }
        if amount_in.is_zero() || self.reserve_x.is_zero() || self.reserve_y.is_zero() {
            return Err(ArlandaError::InsufficientLiquidity);
        }

        let fee = amount_in
            .checked_mul(U256::from(self.fee_ppm))
            .ok_or(ArlandaError::InsufficientLiquidity)?
            / U256::from(1_000_000u32);
        let amount_after_fee = amount_in.saturating_sub(fee);
        let price = self.active_bin_price();
        if !price.is_finite() || price <= 0.0 {
            return Err(ArlandaError::InvalidState("invalid bin price".into()));
        }

        let (amount_available, reserve_out, rate) = if token_in == self.tokens[0] {
            (amount_after_fee, self.reserve_y, price)
        } else {
            (amount_after_fee, self.reserve_x, 1.0 / price)
        };
        let amount_out = (crate::pool::u256_to_f64(amount_available) * rate)
            .min(crate::pool::u256_to_f64(reserve_out));
        let amount_out = if amount_out.is_finite() && amount_out > 0.0 {
            U256::from(amount_out as u128)
        } else {
            U256::ZERO
        };

        Ok(QuoteResponse {
            amount_out,
            fee,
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
            dex_type: DexType::LiquidityBook,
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
        (self.reserve_x, self.reserve_y)
    }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        let reserve_x = crate::pool::u256_to_f64(self.reserve_x);
        let reserve_y = crate::pool::u256_to_f64(self.reserve_y);
        if reserve_x <= 0.0 || reserve_y <= 0.0 || !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 {
            return (0.0, 0.0);
        }
        let target =
            (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target.is_finite() || target <= 0.0 {
            return (0.0, 0.0);
        }

        let current = reserve_y / reserve_x;
        let gamma = 1.0 - self.fee_ppm as f64 / 1_000_000.0;
        if target < gamma * current {
            let next_x = (gamma * reserve_x * reserve_y / target).sqrt();
            let dx = (next_x - reserve_x) / gamma;
            let dy = reserve_x * reserve_y / (reserve_x + gamma * dx) - reserve_y;
            (dx, dy)
        } else if target > current / gamma {
            let next_y = (target * gamma * reserve_x * reserve_y).sqrt();
            let dy = (next_y - reserve_y) / gamma;
            let dx = reserve_x * reserve_y / (reserve_y + gamma * dy) - reserve_x;
            (dx, dy)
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
    fn active_bin_quote_uses_constant_sum_price_and_pinned_fee() {
        let token_x = address!("0000000000000000000000000000000000000001");
        let token_y = address!("0000000000000000000000000000000000000002");
        let mut pool = LiquidityBookPool::new(
            Chain::Avalanche,
            Address::ZERO,
            token_x,
            token_y,
            18,
            18,
            100,
        );
        pool.reserve_x = U256::from(1_000_000u64);
        pool.reserve_y = U256::from(1_000_000u64);
        pool.stale = false;

        let quote = pool
            .quote_swap(token_x, token_y, U256::from(1_000u64))
            .unwrap();
        assert_eq!(quote.amount_out, U256::from(997u64));
        assert_eq!(quote.fee, U256::from(3u64));
    }

    #[test]
    fn adjacent_bin_quote_uses_bin_step_price() {
        let token_x = address!("0000000000000000000000000000000000000001");
        let token_y = address!("0000000000000000000000000000000000000002");
        let mut pool = LiquidityBookPool::new(
            Chain::Avalanche,
            Address::ZERO,
            token_x,
            token_y,
            18,
            18,
            100,
        );
        pool.active_id += 1;
        pool.reserve_x = U256::from(1_000_000u64);
        pool.reserve_y = U256::from(1_000_000u64);
        pool.stale = false;

        let quote = pool
            .quote_swap(token_x, token_y, U256::from(1_000u64))
            .unwrap();
        assert_eq!(quote.amount_out, U256::from(1_006u64));
    }

    #[test]
    fn quote_rejects_tokens_outside_the_pair() {
        let pool = LiquidityBookPool::new(
            Chain::Mantle,
            Address::ZERO,
            address!("0000000000000000000000000000000000000001"),
            address!("0000000000000000000000000000000000000002"),
            18,
            6,
            25,
        );
        assert!(
            pool.quote_swap(
                address!("0000000000000000000000000000000000000003"),
                pool.tokens[1],
                U256::from(1u8),
            )
            .is_err()
        );
    }
}
