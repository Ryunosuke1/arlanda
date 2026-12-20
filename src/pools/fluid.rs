//! Fluid DEX (Instadapp) T1 pools — smart-collateral / smart-debt AMM.
//!
//! Each Fluid pool is its own contract drawing on the shared Liquidity layer;
//! a swap is priced off *imaginary* (concentrated) reserves on both the
//! collateral (supply) and debt (borrow) sides, subject to withdraw/borrow
//! limits. Reimplementing that math (range shifting, limit expansion) is not
//! attempted here, mirroring the Maverick/iZiSwap approach:
//!
//! - **Cycle-finding (linearized edge weight):** constant product over the
//!   combined imaginary reserves (`collateralImaginary + debtImaginary` per
//!   token, from `DexReservesResolver.getAllPoolsReserves`) with the pool fee.
//!   Verified against the live resolver on Ethereum (2026-12-15): the
//!   USDC/USDT pool's imaginary-reserve ratio reproduces the
//!   `estimateSwapIn` spot (1 USDC → 1.000614 USDT) to ~1e-5.
//! - **Trusted profit gate (exact amount-out):** `DexReservesResolver.
//!   estimateSwapIn(pool, swap0to1, amountIn, 0)` via `eth_call` (declared
//!   non-`view`/payable, read without state mutation). It includes the
//!   limit/utilization checks, so a revert / zero drops the cycle.
//!
//! Orientation: `tokens[0]` = pool token0, `tokens[1]` = pool token1. The
//! native-token sentinel (`0xEeee…EEeE`) is mapped to the chain's wrapped
//! native at discovery so native pools join the WETH graph component; the
//! quote path only needs the pool address + direction, so the mapping does
//! not affect quote correctness. `raw_tokens` keeps the unmapped pair so
//! execution can tell a native leg (sentinel `0xEeee…EEeE`, paid as
//! `msg.value` / received as native and wrapped) from a genuine
//! wrapped-native leg. Execution is wired: ArbitrageRouter sentinel 20
//! approves the pool (its `liquidityCallback` pulls token-in from the
//! router straight to the Liquidity layer) and calls
//! `swapIn(swap0to1, amountIn, 0, router)` payable
//! (selector `0x2668dfaa`, official `IFluidDexT1`).
//!
//! Addresses (official `Instadapp/fluid-contracts-public` deployments.md,
//! verified on-chain 2026-12-15): DexReservesResolver
//! `0x05Bd8269…BF16Ff` on Ethereum/Arbitrum/Base/Polygon/BNB; DexFactory
//! `0x91716C4E…c19085`. Pool counts at verification: ETH 51, ARB 23,
//! Base 18, Polygon 8, BSC 5. Fee is already in ppm (USDC/USDT pool fee=10).

use alloy::primitives::{address, Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

/// Fluid's native-token sentinel in pool token slots.
pub const FLUID_NATIVE_TOKEN: Address = address!("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");

sol! {
    /// Fluid DexReservesResolver — pool enumeration + reserves + swap
    /// estimation. `estimateSwapIn` is non-view (it simulates the swap);
    /// read it via `eth_call` only.
    #[sol(rpc)]
    interface IFluidDexReservesResolver {
        struct CollateralReserves {
            uint256 token0RealReserves;
            uint256 token1RealReserves;
            uint256 token0ImaginaryReserves;
            uint256 token1ImaginaryReserves;
        }
        struct DebtReserves {
            uint256 token0Debt;
            uint256 token1Debt;
            uint256 token0RealReserves;
            uint256 token1RealReserves;
            uint256 token0ImaginaryReserves;
            uint256 token1ImaginaryReserves;
        }
        struct TokenLimit {
            uint256 available;
            uint256 expandsTo;
            uint256 expandDuration;
        }
        struct DexLimits {
            TokenLimit withdrawableToken0;
            TokenLimit withdrawableToken1;
            TokenLimit borrowableToken0;
            TokenLimit borrowableToken1;
        }
        struct PoolWithReserves {
            address pool;
            address token0;
            address token1;
            uint256 fee;
            uint256 centerPrice;
            CollateralReserves collateralReserves;
            DebtReserves debtReserves;
            DexLimits limits;
        }
        function getAllPoolsReserves() external view returns (PoolWithReserves[] memory);
        function estimateSwapIn(address dex_, bool swap0to1_, uint256 amountIn_, uint256 amountOutMin_)
            external payable returns (uint256 amountOut_);
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FluidPool {
    pub chain: Chain,
    pub id: Address,
    /// `tokens[0]` = pool token0, `tokens[1]` = pool token1 (native sentinel
    /// already mapped to the wrapped native by discovery).
    pub tokens: [Address; 2],
    /// Unmapped pool pair: a native side stays `FLUID_NATIVE_TOKEN` here.
    /// Defaults to `tokens` in `new`; discovery overwrites with the raw
    /// resolver pair. Execution keys native handling off this, never off
    /// `tokens` (a wrapped-native graph token may be a real ERC20 leg).
    pub raw_tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    /// Combined imaginary reserves (collateral + debt) — the CP heuristic's
    /// reserve pair. Refreshed from `getAllPoolsReserves`.
    pub reserve0: U256,
    pub reserve1: U256,
    /// Pool fee in ppm (the resolver's `fee` field is already ppm).
    pub fee_ppm: u32,
    pub stale: bool,
    /// DexReservesResolver address for exact `estimateSwapIn` quotes.
    pub resolver: Address,
}

impl FluidPool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain: Chain,
        id: Address,
        token0: Address,
        token1: Address,
        token0_decimals: u8,
        token1_decimals: u8,
        reserve0: U256,
        reserve1: U256,
        fee_ppm: u32,
        resolver: Address,
    ) -> Self {
        Self {
            chain, id,
            tokens: [token0, token1],
            raw_tokens: [token0, token1],
            token0_decimals, token1_decimals,
            reserve0, reserve1, fee_ppm,
            stale: false, resolver,
        }
    }

    /// Combined imaginary reserves from one resolver row.
    pub fn imaginary_reserves(
        row: &IFluidDexReservesResolver::PoolWithReserves,
    ) -> (U256, U256) {
        (
            row.collateralReserves.token0ImaginaryReserves
                + row.debtReserves.token0ImaginaryReserves,
            row.collateralReserves.token1ImaginaryReserves
                + row.debtReserves.token1ImaginaryReserves,
        )
    }

    /// Batch refresh: ONE `getAllPoolsReserves()` call covers every Fluid
    /// pool on the chain (≤ ~51 pools), matched back by pool address. Pools
    /// missing from the response (delisted) are flagged stale.
    pub async fn refresh_many<P: Provider>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() { return Ok(()); }
        let resolver = pools[0].resolver;
        let rows = IFluidDexReservesResolver::new(resolver, provider)
            .getAllPoolsReserves().call().await
            .map_err(|e| ArlandaError::RpcError(format!("Fluid getAllPoolsReserves: {e}")))?;
        let by_id: std::collections::HashMap<Address, (U256, U256, u32)> = rows.iter()
            .map(|r| {
                let (r0, r1) = Self::imaginary_reserves(r);
                (r.pool, (r0, r1, r.fee.try_into().unwrap_or(0)))
            })
            .collect();
        for pool in pools.iter_mut() {
            match by_id.get(&pool.id) {
                Some(&(r0, r1, fee_ppm)) => {
                    pool.reserve0 = r0;
                    pool.reserve1 = r1;
                    pool.fee_ppm = fee_ppm;
                    pool.stale = false;
                }
                None => pool.stale = true,
            }
        }
        Ok(())
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let mut one: [&mut Self; 1] = [self];
        Self::refresh_many(provider, &mut one).await
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] { Ok(self.reserve0) }
        else if token == self.tokens[1] { Ok(self.reserve1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }

    /// Exact amount-out via DexReservesResolver.estimateSwapIn (`eth_call`,
    /// includes limit checks). A revert propagates — no CP fallback, so the
    /// trusted gate never sees the heuristic number.
    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let swap0to1 = token_in == self.tokens[0];
        let resolver = IFluidDexReservesResolver::new(self.resolver, provider);
        match resolver.estimateSwapIn(self.id, swap0to1, amount_in, U256::ZERO).call().await {
            Ok(amount_out) => Ok(QuoteResponse { amount_out, fee: U256::ZERO, price_impact_bps: 0 }),
            Err(e) => Err(ArlandaError::RpcError(format!(
                "Fluid estimateSwapIn reverted for pool {:?} ({:?} in, amount_in={}): {}",
                self.id, token_in, amount_in, e
            ))),
        }
    }

    /// (Resolver target, calldata) for Multicall3-batched simulation.
    pub fn quote_call(&self, token_in: Address, _token_out: Address, amount_in: U256) -> (Address, Vec<u8>) {
        use alloy::sol_types::SolCall;
        (self.resolver, IFluidDexReservesResolver::estimateSwapInCall {
            dex_: self.id,
            swap0to1_: token_in == self.tokens[0],
            amountIn_: amount_in,
            amountOutMin_: U256::ZERO,
        }.abi_encode())
    }

    /// `estimateSwapIn` returns a single uint256 word.
    pub fn decode_quote_output(bytes: &[u8]) -> Option<U256> {
        if bytes.len() >= 32 {
            Some(U256::from_be_slice(&bytes[..32]))
        } else {
            None
        }
    }

    fn cp_quote(&self, token_in: Address, amount_in: U256) -> U256 {
        let (r_in, r_out) = if token_in == self.tokens[0] { (self.reserve0, self.reserve1) } else { (self.reserve1, self.reserve0) };
        if r_in.is_zero() || r_out.is_zero() { return U256::ZERO; }
        let fee_num = U256::from(1_000_000u32.saturating_sub(self.fee_ppm));
        let amount_in_with_fee = match amount_in.checked_mul(fee_num) { Some(v) => v, None => return U256::ZERO };
        let numerator = match amount_in_with_fee.checked_mul(r_out) { Some(v) => v, None => return U256::ZERO };
        let denominator = match r_in.checked_mul(U256::from(1_000_000u32)).and_then(|v| v.checked_add(amount_in_with_fee)) { Some(v) => v, None => return U256::ZERO };
        if denominator.is_zero() { return U256::ZERO; }
        numerator / denominator
    }
}

impl Pool for FluidPool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }

    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) { return Err(ArlandaError::UnsupportedPair(token_in, token_out)); }
        if self.stale { return Err(ArlandaError::InvalidState("stale".into())); }
        Ok(QuoteResponse { amount_out: self.cp_quote(token_in, amount_in), fee: U256::ZERO, price_impact_bps: 0 })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.tokens[0] && token_out == self.tokens[1]) || (token_in == self.tokens[1] && token_out == self.tokens[0])
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata { id: self.id, dex_type: DexType::Fluid, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_ppm }
    }

    fn pool_type(&self) -> PoolType { PoolType::AMM }
    fn is_stale(&self) -> bool { self.stale }
    fn reserves(&self) -> (U256, U256) { (self.reserve0, self.reserve1) }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        let r0 = crate::pool::u256_to_f64(self.reserve0);
        let r1 = crate::pool::u256_to_f64(self.reserve1);
        if r0 == 0.0 || r1 == 0.0 || !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
        let target = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target.is_finite() || target <= 0.0 { return (0.0, 0.0); }
        let current = r1 / r0;
        let gamma = 1.0 - (self.fee_ppm as f64 / 1_000_000.0);
        if gamma <= 0.0 { return (0.0, 0.0); }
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

    fn sample_pool(fee_ppm: u32) -> FluidPool {
        // Live Ethereum USDC/USDT pool shape (2026-12-15): fee 10 ppm,
        // debt imaginary reserves ~2.8447e16 / 2.8465e16 (6-dec tokens).
        FluidPool::new(
            Chain::Ethereum,
            address!("667701e51b4d1ca244f17c78f7ab8744b4c99f9b"),
            address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"),
            address!("dac17f958d2ee523a2206206994597c13d831ec7"),
            6, 6,
            U256::from(28_447_071_392_581_260u128),
            U256::from(28_464_838_767_317_364u128),
            fee_ppm,
            address!("05Bd8269A20C472b148246De20E6852091BF16Ff"),
        )
    }

    #[test]
    fn cp_quote_matches_live_spot() {
        // Live estimateSwapIn: 1 USDC -> 1.000614 USDT (2026-12-15).
        let p = sample_pool(10);
        let out = p.quote_swap(p.tokens[0], p.tokens[1], U256::from(1_000_000u64)).unwrap().amount_out;
        assert!(out > U256::from(1_000_500u64) && out < U256::from(1_000_700u64), "out={out}");
    }

    #[test]
    fn compute_delta_signs() {
        let p = sample_pool(10);
        let (d0, d1) = p.compute_delta(1.01, 1.0);
        assert!(d0 < 0.0);
        assert!(d1 > 0.0);
    }

    #[test]
    fn decode_quote_reads_first_word() {
        let mut bytes = vec![0u8; 32];
        bytes[31] = 0x2a;
        assert_eq!(FluidPool::decode_quote_output(&bytes), Some(U256::from(42)));
        assert_eq!(FluidPool::decode_quote_output(&[0u8; 16]), None);
    }
}
