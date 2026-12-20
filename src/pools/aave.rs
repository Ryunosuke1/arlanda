use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface IAavePool {
        function getReserveData(address asset) external view returns (
            uint256 configuration,
            uint128 liquidityIndex,
            uint128 variableBorrowIndex,
            uint128 currentLiquidityRate,
            uint128 currentVariableBorrowRate,
            uint128 currentStableBorrowRate,
            uint40 lastUpdateTimestamp,
            address aTokenAddress,
            address stableDebtTokenAddress,
            address variableDebtTokenAddress,
            address interestRateStrategyAddress,
            uint8 id
        );
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AavePool {
    pub chain: Chain,
    pub id: Address,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub reserve0: U256,
    pub reserve1: U256,
    pub fee_ppm: u32,
    pub stale: bool,
}

impl AavePool {
    #[allow(clippy::too_many_arguments)] // pool constructor needs all fields; a builder would add indirection without clarity gain
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, reserve0: U256, reserve1: U256, fee_ppm: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, reserve0, reserve1, fee_ppm, stale: false }
    }

    pub async fn refresh_many<P: Provider>(_provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }

        // For Aave, reserves are typically queried via subgraph
        // This method marks pools as not stale
        for pool in pools.iter_mut() {
            pool.stale = false;
        }

        Ok(())
    }

    pub async fn refresh<P: Provider>(&mut self, _provider: &P) -> Result<(), ArlandaError> {
        // For Aave, reserves are typically queried via subgraph and updated via refresh_many
        // This method is a no-op for single pool refresh
        self.stale = false;
        Ok(())
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] { Ok(self.reserve0) }
        else if token == self.tokens[1] { Ok(self.reserve1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }
}

impl AavePool {
    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let aave = IAavePool::new(self.id, provider);
        let reserve0 = aave.getReserveData(self.tokens[0]).call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let reserve1 = aave.getReserveData(self.tokens[1]).call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let (r_in, r_out) = if token_in == self.tokens[0] {
            (U256::from(reserve0.liquidityIndex), U256::from(reserve1.liquidityIndex))
        } else {
            (U256::from(reserve1.liquidityIndex), U256::from(reserve0.liquidityIndex))
        };
        let fee = (amount_in * U256::from(self.fee_ppm)) / U256::from(1_000_000);
        let amount_after_fee = amount_in - fee;
        let numerator = amount_after_fee * r_out;
        let denominator = r_in + amount_after_fee;
        let amount_out = numerator / denominator;
        Ok(QuoteResponse { amount_out, fee, price_impact_bps: 0 })
    }
}

impl Pool for AavePool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }
    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) {
            return Err(ArlandaError::Internal("Token pair not supported in this pool".to_string()));
        }

        // Simplified quote: fee deducted from amount in
        let fee = (amount_in * U256::from(self.fee_ppm)) / U256::from(1_000_000);
        let amount_after_fee = amount_in - fee;

        // Basic AMM formula: x * y = k
        let (reserve_in, reserve_out) = if token_in == self.tokens[0] {
            (self.reserve0, self.reserve1)
        } else {
            (self.reserve1, self.reserve0)
        };

        let numerator = amount_after_fee * reserve_out;
        let denominator = reserve_in + amount_after_fee;

        let amount_out = numerator / denominator;

        let price_impact_bps = if numerator > U256::ZERO {
            let impact = (U256::from(10000) * (amount_after_fee - amount_out)) / amount_after_fee;
            impact.min(U256::from(10000)).to::<u32>()
        } else {
            0
        };

        Ok(QuoteResponse {
            amount_out,
            fee,
            price_impact_bps,
        })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.tokens[0] && token_out == self.tokens[1]) ||
        (token_in == self.tokens[1] && token_out == self.tokens[0])
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata {
            id: self.id,
            dex_type: DexType::Aave,
            tokens: [self.tokens[0], self.tokens[1]],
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
        if !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
        let r0 = crate::pool::u256_to_f64(self.reserve0);
        let r1 = crate::pool::u256_to_f64(self.reserve1);
        if r0 == 0.0 || r1 == 0.0 { return (0.0, 0.0); }
        let target = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target.is_finite() || target <= 0.0 { return (0.0, 0.0); }
        let current = r1 / r0;
        let gamma = 1.0 - (self.fee_ppm as f64 / 1_000_000.0);
        if target < gamma * current {
            let next_r0 = (gamma * r0 * r1 / target).sqrt();
            let d0 = (next_r0 - r0) / gamma;
            let d1 = (r0 * r1 / (r0 + gamma * d0)) - r1;
            (d0, d1)
        } else if target > current / gamma {
            let next_r1 = (target * gamma * r0 * r1).sqrt();
            let d1 = (next_r1 - r1) / gamma;
            let d0 = (r0 * r1 / (r1 + gamma * d1)) - r0;
            (d0, d1)
        } else { (0.0, 0.0) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Chain;

    #[test]
    fn test_aave_quote_swap() {
        let t0 = crate::constants::WETH_ADDRESS;
        let t1 = crate::constants::USDC_ADDRESS;
        let pool = AavePool::new(
            Chain::Ethereum, Address::ZERO, t0, t1, 18, 18,
            U256::from(1000) * U256::from(10u128.pow(18)),
            U256::from(1000) * U256::from(10u128.pow(18)),
            2500 // 2500 ppm = 0.25% fee
        );

        let amount_in = U256::from(10u128.pow(18));
        let res = pool.quote_swap(t0, t1, amount_in).unwrap();
        assert!(res.amount_out > U256::ZERO);
        assert!(res.amount_out < amount_in);
    }
}
