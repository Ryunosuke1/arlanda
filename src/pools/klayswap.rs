//! KLAYswap (Ozys) pool — a constant-product (x*y=k) AMM on Kaia that is NOT a
//! Uniswap V2 fork: it has its own factory + exchange interface.
//!
//! - Tokens: `tokenA()`/`tokenB()`. Native KAIA/KLAY is the **zero address**
//!   sentinel; we map it to WKAIA for graph unification (so KLAYswap KAIA pools
//!   connect to DragonSwap WKAIA pools) and translate back to `0x0` when quoting.
//! - Reserves: `getCurrentPool() -> (reserveA, reserveB)`.
//! - Fee: per-pool `fee()` in 0.01% units (30 = 0.3%).
//! - On-chain quote: `estimatePos(inputToken, amount) -> outputAmount` (net of
//!   fee), verified against spot on-chain. This is the authoritative quote.

use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface IKLAYswapExchange {
        function tokenA() external view returns (address);
        function tokenB() external view returns (address);
        function getCurrentPool() external view returns (uint256, uint256);
        function fee() external view returns (uint256);
        function estimatePos(address token, uint256 amount) external view returns (uint256);
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct KlaySwapPool {
    pub chain: Chain,
    pub id: Address,
    /// On-chain token addresses (`0x0` for native KAIA), used for `estimatePos`.
    pub token_a_onchain: Address,
    pub token_b_onchain: Address,
    /// Graph-facing tokens: native KAIA (`0x0`) mapped to WKAIA so this pool
    /// shares nodes with WKAIA pools on other DEXes. Index-aligned with on-chain.
    pub tokens: [Address; 2],
    pub token_a_decimals: u8,
    pub token_b_decimals: u8,
    pub reserve_a: U256,
    pub reserve_b: U256,
    pub fee_ppm: u32,
    pub stale: bool,
}

impl KlaySwapPool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain: Chain,
        id: Address,
        token_a: Address,
        token_b: Address,
        token_a_decimals: u8,
        token_b_decimals: u8,
        reserve_a: U256,
        reserve_b: U256,
        fee_ppm: u32,
    ) -> Self {
        let wnative = crate::constants::get_config(chain).weth;
        let graph_a = if token_a == Address::ZERO { wnative } else { token_a };
        let graph_b = if token_b == Address::ZERO { wnative } else { token_b };
        Self {
            chain, id,
            token_a_onchain: token_a,
            token_b_onchain: token_b,
            tokens: [graph_a, graph_b],
            token_a_decimals, token_b_decimals,
            reserve_a, reserve_b, fee_ppm,
            stale: false,
        }
    }

    /// Map a graph-facing token (WKAIA) back to the on-chain token (`0x0` for
    /// native KAIA) that `estimatePos` / `exchangePos` expect. Returns `None` if
    /// the token isn't in this pool. Used both for quoting and for building the
    /// executor's KLAYswap leg (which needs the real on-chain token addresses).
    pub fn onchain_token(&self, graph_token: Address) -> Option<Address> {
        if graph_token == self.tokens[0] {
            Some(self.token_a_onchain)
        } else if graph_token == self.tokens[1] {
            Some(self.token_b_onchain)
        } else {
            None
        }
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let ex = IKLAYswapExchange::new(self.id, provider);
        let pool = ex.getCurrentPool().call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.reserve_a = pool._0;
        self.reserve_b = pool._1;
        self.stale = false;
        Ok(())
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] { Ok(self.reserve_a) }
        else if token == self.tokens[1] { Ok(self.reserve_b) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }

    /// Authoritative on-chain quote via `estimatePos` (output net of fee).
    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let onchain_in = self.onchain_token(token_in).ok_or(ArlandaError::UnsupportedPair(token_in, Address::ZERO))?;
        let ex = IKLAYswapExchange::new(self.id, provider);
        let out = ex.estimatePos(onchain_in, amount_in).call().await
            .map_err(|e| ArlandaError::RpcError(format!("KLAYswap estimatePos {:?}: {}", self.id, e)))?;
        Ok(QuoteResponse { amount_out: out, fee: U256::ZERO, price_impact_bps: 0 })
    }
}

impl Pool for KlaySwapPool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }

    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) { return Err(ArlandaError::UnsupportedPair(token_in, token_out)); }
        if self.stale { return Err(ArlandaError::InvalidState("stale".into())); }
        let (r_in, r_out) = if token_in == self.tokens[0] { (self.reserve_a, self.reserve_b) } else { (self.reserve_b, self.reserve_a) };
        if r_in.is_zero() || r_out.is_zero() { return Err(ArlandaError::InsufficientLiquidity); }
        // Constant product net of the pool's fee (fee_ppm in 1e6 scale).
        let keep = U256::from(1_000_000u32 - self.fee_ppm.min(1_000_000));
        let amount_in_with_fee = amount_in.checked_mul(keep).ok_or(ArlandaError::InsufficientLiquidity)?;
        let numerator = amount_in_with_fee.checked_mul(r_out).ok_or(ArlandaError::InsufficientLiquidity)?;
        let denominator = r_in.checked_mul(U256::from(1_000_000u32)).and_then(|v| v.checked_add(amount_in_with_fee)).ok_or(ArlandaError::InsufficientLiquidity)?;
        let amount_out = numerator / denominator;
        Ok(QuoteResponse { amount_out, fee: U256::ZERO, price_impact_bps: 0 })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.tokens[0] && token_out == self.tokens[1]) || (token_in == self.tokens[1] && token_out == self.tokens[0])
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata { id: self.id, dex_type: DexType::KlaySwap, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token_a_decimals, token1_decimals: self.token_b_decimals, fee_ppm: self.fee_ppm }
    }

    fn pool_type(&self) -> PoolType { PoolType::AMM }
    fn is_stale(&self) -> bool { self.stale }
    fn reserves(&self) -> (U256, U256) { (self.reserve_a, self.reserve_b) }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        let r0 = crate::pool::u256_to_f64(self.reserve_a);
        let r1 = crate::pool::u256_to_f64(self.reserve_b);
        if r0 == 0.0 || r1 == 0.0 || !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
        let target = (p0 / p1) * 10.0f64.powi(self.token_b_decimals as i32 - self.token_a_decimals as i32);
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
    use alloy::primitives::address;

    #[test]
    fn native_kaia_maps_to_wkaia_in_graph() {
        // tokenA = 0x0 (native KAIA) -> graph token should be WKAIA.
        let pool = KlaySwapPool::new(
            Chain::Kaia, Address::repeat_byte(9),
            Address::ZERO, address!("5c74070FDeA071359b86082bd9f9b3dEaafbe32b"),
            18, 18,
            U256::from(1000u64), U256::from(2000u64), 3000,
        );
        let wkaia = crate::constants::get_config(Chain::Kaia).weth;
        assert_eq!(pool.tokens[0], wkaia);
        // estimatePos must receive the on-chain 0x0 for the KAIA side.
        assert_eq!(pool.onchain_token(wkaia), Some(Address::ZERO));
    }

    #[test]
    fn quote_applies_fee() {
        let a = address!("1111111111111111111111111111111111111111");
        let b = address!("2222222222222222222222222222222222222222");
        let pool = KlaySwapPool::new(
            Chain::Kaia, Address::repeat_byte(1), a, b, 18, 18,
            U256::from(1_000_000u64), U256::from(1_000_000u64), 3000,
        );
        let out = pool.quote_swap(a, b, U256::from(1000u64)).unwrap().amount_out;
        // ~997 * 1e6 / (1e6 + 997) ≈ 996 with 0.3% fee.
        assert!(out > U256::from(990u64) && out < U256::from(1000u64));
    }
}
