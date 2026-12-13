//! Balancer V2 weighted pool.
//!
//! Balancer pools live behind a single `Vault` singleton: tokens/balances come
//! from `Vault.getPoolTokens(poolId)` and swaps go through the Vault, not the
//! pool contract. We model each tradeable *pair* inside a weighted pool as one
//! `BalancerPool` (a 3+-token pool yields one per pair), matching the engine's
//! 2-token edge model.
//!
//! In-memory quotes use the closed-form weighted out-given-in; the precise
//! profit gate uses `Vault.queryBatchSwap` via eth_call (the same "approximate
//! in the hot loop, exact on-chain before sending" split as Uniswap V3).

use alloy::primitives::{Address, B256, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse, u256_to_f64};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface IBalancerVault {
        enum SwapKind { GIVEN_IN, GIVEN_OUT }
        struct BatchSwapStep {
            bytes32 poolId;
            uint256 assetInIndex;
            uint256 assetOutIndex;
            uint256 amount;
            bytes userData;
        }
        struct FundManagement {
            address sender;
            bool fromInternalBalance;
            address recipient;
            bool toInternalBalance;
        }
        function getPoolTokens(bytes32 poolId) external view returns (address[] tokens, uint256[] balances, uint256 lastChangeBlock);
        function queryBatchSwap(SwapKind kind, BatchSwapStep[] swaps, address[] assets, FundManagement funds) external returns (int256[] assetDeltas);
    }
    /// Balancer V3 Router — single-pool exact-in quote (the pool address is the id;
    /// there is no bytes32 poolId in V3).
    #[sol(rpc)]
    interface IBalancerV3Router {
        function querySwapSingleTokenExactIn(address pool, address tokenIn, address tokenOut, uint256 exactAmountIn, address sender, bytes userData) external returns (uint256 amountOut);
    }
}

/// One tradeable pair of a Balancer V2 weighted pool.
#[derive(Debug, Clone)]
pub struct BalancerPool {
    pub chain: Chain,
    /// Vault singleton — the swap/quote target for every Balancer pool.
    pub vault: Address,
    /// 32-byte pool id (the Vault key; the pool address is its top 20 bytes).
    pub pool_id: B256,
    /// Pool contract address — used as the engine-facing pool id.
    pub id: Address,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    /// Raw on-chain balances of `tokens[0]`/`tokens[1]` held by the Vault.
    pub balance0: U256,
    pub balance1: U256,
    /// Normalized weights (1e18 scale, sum across the whole pool == 1e18).
    pub weight0: U256,
    pub weight1: U256,
    /// Swap fee (1e18 scale, e.g. 0.003e18 = 0.3%).
    pub swap_fee: U256,
    pub stale: bool,
    /// Balancer V3 Router. `Some` → this is a V3 pool: quote via the Router's
    /// `querySwapSingleTokenExactIn` (the pool address is `id`), not the V2 Vault.
    pub v3_router: Option<Address>,
}

const WAD: u128 = 1_000_000_000_000_000_000;

fn f64_to_u256(x: f64) -> U256 {
    if !x.is_finite() || x <= 0.0 { return U256::ZERO; }
    if x >= u128::MAX as f64 { return U256::from(u128::MAX); }
    U256::from(x as u128)
}

impl BalancerPool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain: Chain, vault: Address, pool_id: B256, id: Address,
        token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8,
        balance0: U256, balance1: U256, weight0: U256, weight1: U256, swap_fee: U256,
    ) -> Self {
        Self {
            chain, vault, pool_id, id, tokens: [token0, token1],
            token0_decimals, token1_decimals, balance0, balance1,
            weight0, weight1, swap_fee, stale: false, v3_router: None,
        }
    }

    /// Mark this as a Balancer V3 pool (stable, etc.): quotes route through the
    /// V3 Router and balances refresh from the V3 Vault's live balances.
    pub fn with_v3_router(mut self, router: Address) -> Self {
        self.v3_router = Some(router);
        self
    }

    fn fee_ppm(&self) -> u32 {
        // swap_fee is 1e18-scaled; ppm = swap_fee * 1e6 / 1e18.
        (u256_to_f64(self.swap_fee) / 1e12).round() as u32
    }

    /// Closed-form Balancer weighted out-given-in (raw units):
    ///   aOut = Bout * (1 - (Bin / (Bin + aIn*(1-fee)))^(Win/Wout))
    fn weighted_out(&self, token_in: Address, amount_in: U256) -> Option<U256> {
        let (b_in, b_out, w_in, w_out, decimals_in, decimals_out) = if token_in == self.tokens[0] {
            (self.balance0, self.balance1, self.weight0, self.weight1, self.token0_decimals, self.token1_decimals)
        } else {
            (self.balance1, self.balance0, self.weight1, self.weight0, self.token1_decimals, self.token0_decimals)
        };
        let scale_in = Self::scaling_factor(decimals_in)?;
        let scale_out = Self::scaling_factor(decimals_out)?;
        let (bin, bout) = (u256_to_f64(b_in) * scale_in, u256_to_f64(b_out) * scale_out);
        let (win, wout) = (u256_to_f64(w_in), u256_to_f64(w_out));
        if bin <= 0.0 || bout <= 0.0 || win <= 0.0 || wout <= 0.0 { return None; }
        let fee = u256_to_f64(self.swap_fee) / WAD as f64;
        let gamma = 1.0 - fee;
        let ain = u256_to_f64(amount_in) * scale_in * gamma;
        if ain <= 0.0 { return None; }
        let base = bin / (bin + ain);
        let exponent = win / wout;
        let aout = bout * (1.0 - base.powf(exponent)) / scale_out;
        Some(f64_to_u256(aout))
    }

    fn scaling_factor(decimals: u8) -> Option<f64> {
        (decimals <= 18).then(|| 10f64.powi(18 - decimals as i32))
    }
}

impl BalancerPool {
    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        if self.v3_router.is_some() {
            // V3: keep the discovery-time (API) balances for in-memory ranking;
            // the exact value is gated on-chain via the Router quote. (The V3
            // Vault's getCurrentLiveBalances is 18-dec/rate-scaled, awkward to
            // reconcile with raw decimals — skip rather than mis-scale.)
            self.stale = false;
            return Ok(());
        }
        let vault = IBalancerVault::new(self.vault, provider);
        let res = vault.getPoolTokens(self.pool_id).call().await
            .map_err(|e| ArlandaError::RpcError(format!("getPoolTokens {:?}: {}", self.pool_id, e)))?;
        let mut b0 = None;
        let mut b1 = None;
        for (t, b) in res.tokens.iter().zip(res.balances.iter()) {
            if *t == self.tokens[0] { b0 = Some(*b); }
            if *t == self.tokens[1] { b1 = Some(*b); }
        }
        match (b0, b1) {
            (Some(b0), Some(b1)) => { self.balance0 = b0; self.balance1 = b1; self.stale = false; Ok(()) }
            _ => { self.stale = true; Err(ArlandaError::InvalidState("Balancer pool tokens not found in Vault".into())) }
        }
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] { Ok(self.balance0) }
        else if token == self.tokens[1] { Ok(self.balance1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }

    /// Exact quote via `Vault.queryBatchSwap` (eth_call). Returns the realized
    /// out-amount including tick/curvature effects the in-memory formula skips.
    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        // Balancer V3: quote via the Router's single-token exact-in (pool == id).
        if let Some(router) = self.v3_router {
            let amount_out = IBalancerV3Router::new(router, provider)
                .querySwapSingleTokenExactIn(self.id, token_in, token_out, amount_in, Address::ZERO, Default::default())
                .call().await
                .map_err(|e| ArlandaError::RpcError(format!("V3 querySwap {:?}: {}", self.id, e)))?;
            let fee = amount_in.checked_mul(self.swap_fee).map(|v| v / U256::from(WAD)).unwrap_or(U256::ZERO);
            return Ok(QuoteResponse { amount_out, fee, price_impact_bps: 0 });
        }
        let vault = IBalancerVault::new(self.vault, provider);
        let step = IBalancerVault::BatchSwapStep {
            poolId: self.pool_id,
            assetInIndex: U256::ZERO,
            assetOutIndex: U256::from(1u8),
            amount: amount_in,
            userData: Default::default(),
        };
        let funds = IBalancerVault::FundManagement {
            sender: Address::ZERO,
            fromInternalBalance: false,
            recipient: Address::ZERO,
            toInternalBalance: false,
        };
        let deltas = vault
            .queryBatchSwap(IBalancerVault::SwapKind::GIVEN_IN, vec![step], vec![token_in, token_out], funds)
            .call().await
            .map_err(|e| ArlandaError::RpcError(format!("queryBatchSwap {:?}: {}", self.pool_id, e)))?;
        // deltas[0] = +amount_in (pool receives), deltas[1] = -amount_out (user receives).
        let out_delta = deltas.get(1).copied().ok_or(ArlandaError::InsufficientLiquidity)?;
        let amount_out = if out_delta.is_negative() {
            (-out_delta).into_raw()
        } else {
            return Err(ArlandaError::InsufficientLiquidity);
        };
        let fee = amount_in.checked_mul(self.swap_fee).map(|v| v / U256::from(WAD)).unwrap_or(U256::ZERO);
        Ok(QuoteResponse { amount_out, fee, price_impact_bps: 0 })
    }
}

impl Pool for BalancerPool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }

    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) { return Err(ArlandaError::UnsupportedPair(token_in, token_out)); }
        if self.stale { return Err(ArlandaError::InvalidState("stale".into())); }
        let amount_out = self.weighted_out(token_in, amount_in).ok_or(ArlandaError::InsufficientLiquidity)?;
        if amount_out.is_zero() { return Err(ArlandaError::InsufficientLiquidity); }
        let fee = amount_in.checked_mul(self.swap_fee).map(|v| v / U256::from(WAD)).unwrap_or(U256::ZERO);
        Ok(QuoteResponse { amount_out, fee, price_impact_bps: 0 })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.tokens[0] && token_out == self.tokens[1]) ||
        (token_in == self.tokens[1] && token_out == self.tokens[0])
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata {
            id: self.id,
            dex_type: DexType::Balancer,
            tokens: [self.tokens[0], self.tokens[1]],
            token0_decimals: self.token0_decimals,
            token1_decimals: self.token1_decimals,
            fee_ppm: self.fee_ppm(),
        }
    }

    fn pool_type(&self) -> PoolType { PoolType::AMM }
    fn is_stale(&self) -> bool { self.stale }
    fn reserves(&self) -> (U256, U256) { (self.balance0, self.balance1) }

    /// Move the pool's marginal price to `target` (token1-per-token0, raw-scaled
    /// like UniswapV2's). For a 2-token weighted pool with w0+w1=1 the new
    /// balances are closed-form from the invariant B0^w0 · B1^w1 and the target
    /// ratio; fee is attributed to the in-token (the same gamma approximation
    /// UniswapV2 uses for sizing — the on-chain quoter gates the final profit).
    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        let b0 = u256_to_f64(self.balance0);
        let b1 = u256_to_f64(self.balance1);
        let w0 = u256_to_f64(self.weight0) / WAD as f64;
        let w1 = u256_to_f64(self.weight1) / WAD as f64;
        if b0 <= 0.0 || b1 <= 0.0 || w0 <= 0.0 || w1 <= 0.0 { return (0.0, 0.0); }
        if !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
        let target = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target.is_finite() || target <= 0.0 { return (0.0, 0.0); }

        let fee = u256_to_f64(self.swap_fee) / WAD as f64;
        let gamma = 1.0 - fee;
        // current marginal price (token1 per token0) = (B1/W1)/(B0/W0).
        let current = (b1 * w0) / (b0 * w1);
        // New balances: B1'/B0' = k = target·W1/W0, invariant V = B0^w0·B1^w1 held.
        let k = target * w1 / w0;
        if !k.is_finite() || k <= 0.0 { return (0.0, 0.0); }
        let v = b0.powf(w0) * b1.powf(w1);
        let b0p = v * k.powf(-w1);
        let b1p = k * b0p;
        if !b0p.is_finite() || !b1p.is_finite() { return (0.0, 0.0); }

        if target < gamma * current {
            // push price down: add token0 (in), remove token1 (out)
            let d0 = (b0p - b0) / gamma;
            let d1 = b1p - b1;
            (d0, d1)
        } else if target > current / gamma {
            // push price up: add token1 (in), remove token0 (out)
            let d1 = (b1p - b1) / gamma;
            let d0 = b0p - b0;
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

    fn pool_5050() -> BalancerPool {
        // 50/50 WETH/USDC-like weighted pool, equal raw balances, 0.3% fee.
        BalancerPool::new(
            Chain::Ethereum, address!("BA12222222228d8Ba445958a75a0704d566BF2C8"),
            B256::ZERO, Address::ZERO,
            crate::constants::WETH_ADDRESS, crate::constants::USDC_ADDRESS, 18, 18,
            U256::from(1000u64) * U256::from(WAD),
            U256::from(1000u64) * U256::from(WAD),
            U256::from(WAD / 2), U256::from(WAD / 2),
            U256::from(3_000_000_000_000_000u128), // 0.003e18
        )
    }

    #[test]
    fn weighted_5050_matches_constant_product_ish() {
        let p = pool_5050();
        let amount_in = U256::from(WAD); // 1.0
        let res = p.quote_swap(crate::constants::WETH_ADDRESS, crate::constants::USDC_ADDRESS, amount_in).unwrap();
        // 50/50 weighted == constant product: ~0.997/(1000+0.997)*1000 ≈ 0.996.
        assert!(res.amount_out > U256::from(990u64) * U256::from(WAD / 1000));
        assert!(res.amount_out < amount_in);
    }

    #[test]
    fn fee_ppm_is_3000() {
        assert_eq!(pool_5050().metadata().fee_ppm, 3000);
    }

    #[test]
    fn compute_delta_buys_underpriced_token0() {
        let p = pool_5050();
        // target price of token0 higher than current (1.0) → acquire token0.
        let (d0, d1) = p.compute_delta(1.1, 1.0);
        assert!(d0 < 0.0); // token0 flows out (to us)
        assert!(d1 > 0.0); // token1 flows in
    }

    #[test]
    fn weighted_quote_normalizes_token_decimals() {
        let mut p = pool_5050();
        p.token1_decimals = 6;
        p.balance0 = U256::from(10_000u64) * U256::from(WAD);
        p.balance1 = U256::from(10_000_000_000u64);
        p.swap_fee = U256::ZERO;
        assert_eq!(
            p.quote_swap(
                crate::constants::WETH_ADDRESS,
                crate::constants::USDC_ADDRESS,
                U256::from(1_000u64) * U256::from(WAD),
            ).unwrap().amount_out,
            U256::from(909_090_909u64)
        );
    }
}
