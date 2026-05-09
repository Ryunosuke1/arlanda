use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::sol_types::SolCall;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface IUniswapV3Pool {
        function slot0() external view returns (uint160 sqrtPriceX96, int24 tick, uint16 observationIndex, uint16 observationCardinality, uint16 observationCardinalityNext, uint8 feeProtocol, bool unlocked);
        function liquidity() external view returns (uint128);
        function token0() external view returns (address);
        function token1() external view returns (address);
    }
}

#[derive(Debug, Clone)]
pub struct UniswapV3Pool {
    pub chain: Chain,
    pub id: Address,
    pub token0: Address,
    pub token1: Address,
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    pub fee_bps: u32,
    pub stale: bool,
}

impl UniswapV3Pool {
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, sqrt_price_x96: U256, liquidity: u128, tick: i32, fee_bps: u32) -> Self {
        Self { chain, id, token0, token1, token0_decimals, token1_decimals, sqrt_price_x96, liquidity, tick, fee_bps, stale: false }
    }

    pub async fn refresh_many<P: Provider + Clone + 'static>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }

        use futures::stream::{StreamExt, FuturesUnordered};

        let mut futures = FuturesUnordered::new();
        for pool in pools.iter_mut() {
            let provider = provider.clone();
            let pool_id = pool.id;
            futures.push(async move {
                let p = IUniswapV3Pool::new(pool_id, provider);
                let slot0_res = p.slot0().call().await;
                let liq_res = p.liquidity().call().await;
                (slot0_res, liq_res)
            });
        }

        let mut idx = 0;
        while let Some((slot0_res, liq_res)) = futures.next().await {
            let slot0 = slot0_res.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
            let liq = liq_res.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
            
            let pool = &mut *pools[idx];
            pool.sqrt_price_x96 = U256::from(slot0.sqrtPriceX96);
            pool.tick = slot0.tick.as_i32();
            pool.liquidity = liq;
            pool.stale = false;
            idx += 1;
        }

        Ok(())
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let pool = IUniswapV3Pool::new(self.id, provider);
        let slot0 = pool.slot0().call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let liq = pool.liquidity().call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        
        self.sqrt_price_x96 = U256::from(slot0.sqrtPriceX96);
        self.tick = slot0.tick.as_i32();
        self.liquidity = liq;
        self.stale = false;
        Ok(())
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        // V3 doesn't have reserves in the same way, but we return virtual balances for the solver
        let (r0, r1) = self.reserves();
        if token == self.token0 { Ok(r0) }
        else if token == self.token1 { Ok(r1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }
}

impl Pool for UniswapV3Pool {
    fn tokens(&self) -> Vec<Address> { vec![self.token0, self.token1] }
    fn quote_swap(&self, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let sqrt_p = crate::pool::u256_to_f64(self.sqrt_price_x96) / (2.0f64.powi(96));
        let liq = self.liquidity as f64;
        let amount_in_f = crate::pool::u256_to_f64(amount_in);
        let fee_factor = 1.0 - (self.fee_bps as f64 / 1000000.0);
        let amount_in_after_fee = amount_in_f * fee_factor;

        let amount_out_f = if token_in == self.token0 {
            let next_inv_sqrt_p = (1.0 / sqrt_p) + (amount_in_after_fee / liq);
            let next_sqrt_p = 1.0 / next_inv_sqrt_p;
            liq * (sqrt_p - next_sqrt_p)
        } else {
            let next_sqrt_p = sqrt_p + (amount_in_after_fee / liq);
            liq * (1.0 / sqrt_p - 1.0 / next_sqrt_p)
        };

        let amount_out = if amount_out_f.is_finite() && amount_out_f > 0.0 {
            U256::from(amount_out_f as u128)
        } else {
            U256::ZERO
        };

        Ok(QuoteResponse { amount_out, fee: U256::ZERO, price_impact_bps: 0 })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.token0 && token_out == self.token1) || (token_in == self.token1 && token_out == self.token0)
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata { id: self.id, dex_type: DexType::UniswapV3, token0: self.token0, token1: self.token1, token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_bps: self.fee_bps }
    }

    fn pool_type(&self) -> PoolType { PoolType::AMM }
    fn is_stale(&self) -> bool { self.stale }
    fn reserves(&self) -> (U256, U256) {
        let sqrt_p = crate::pool::u256_to_f64(self.sqrt_price_x96) / (2.0f64.powi(96));
        if sqrt_p == 0.0 || self.liquidity == 0 { return (U256::ZERO, U256::ZERO); }
        
        // Uniswap V3 concentrated liquidity:
        // Instead of using the full virtual reserves (which assume liquidity exists from 0 to infinity),
        // we use "effective reserves" that represent the liquidity available within a reasonable price range
        // around the current price (e.g., +/- 10%). This better models the concentration.
        // x_eff = L * (1/sqrt(P_current) - 1/sqrt(P_upper))
        // y_eff = L * (sqrt(P_current) - sqrt(P_lower))
        // For a +/- 10% range:
        let range_factor: f64 = 1.1; 
        let sqrt_p_upper = sqrt_p * range_factor.sqrt();
        let sqrt_p_lower = sqrt_p / range_factor.sqrt();
        
        let x_eff = (self.liquidity as f64 * (1.0 / sqrt_p - 1.0 / sqrt_p_upper)).max(0.0);
        let y_eff = (self.liquidity as f64 * (sqrt_p - sqrt_p_lower)).max(0.0);
        
        (U256::from(x_eff as u128), U256::from(y_eff as u128))
    }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        if !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
        let target_price = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target_price.is_finite() || target_price <= 0.0 { return (0.0, 0.0); }
        let current_sqrt_p = crate::pool::u256_to_f64(self.sqrt_price_x96) / (2.0f64.powi(96));
        let liq = self.liquidity as f64;

        if liq == 0.0 || current_sqrt_p == 0.0 { return (0.0, 0.0); }

        let target_sqrt_p = target_price.sqrt();

        // In V3, liquidity is only valid within a certain price range (Tick).
        // Without full tick data, we model this by damping the delta as the price moves
        // away from the current price, simulating the effect of "running out of liquidity".
        let price_ratio = target_price / current_sqrt_p.powi(2);
        let damping = if price_ratio > 1.0 {
            (1.0 / price_ratio).powf(0.5) // Damp as price increases (selling token1)
        } else {
            price_ratio.powf(0.5) // Damp as price decreases (selling token0)
        };

        let delta_x = liq * (1.0 / target_sqrt_p - 1.0 / current_sqrt_p) * damping;
        let delta_y = liq * (target_sqrt_p - current_sqrt_p) * damping;

        (delta_x, delta_y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Chain;
    use alloy::primitives::address;

    #[test]
    fn test_uniswap_v3_quote_swap() {
        let t0 = crate::constants::WETH_ADDRESS;
        let t1 = crate::constants::USDC_ADDRESS;

        // sqrtPriceX96 for 1:1 price is 2^96
        let sqrt_p_96 = U256::from(1) << 96;

        let pool = UniswapV3Pool::new(
            Chain::Ethereum, Address::ZERO, t0, t1, 18, 18,
            sqrt_p_96,
            1000 * 10u128.pow(18), // 1000 units of liquidity
            0,
            3000
        );

        let amount_in = U256::from(10u128.pow(18));
        let res = pool.quote_swap(t0, t1, amount_in).unwrap();
        assert!(res.amount_out > U256::ZERO);
        assert!(res.amount_out < amount_in);
    }

    #[test]
    fn test_uniswap_v3_compute_delta() {
        let t0 = crate::constants::WETH_ADDRESS;
        let t1 = crate::constants::USDC_ADDRESS;
        let sqrt_p_96 = U256::from(1) << 96;
        let pool = UniswapV3Pool::new(
            Chain::Ethereum, Address::ZERO, t0, t1, 18, 18,
            sqrt_p_96,
            1000 * 10u128.pow(18),
            0,
            3000
        );

        // Price ratio 1.1 (token0 more valuable)
        let (d0, d1) = pool.compute_delta(1.1, 1.0);
        assert!(d0 < 0.0);
        assert!(d1 > 0.0);
    }
}
