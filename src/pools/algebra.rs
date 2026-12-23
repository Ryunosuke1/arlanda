//! Algebra concentrated-liquidity pools (QuickSwap V3, Camelot V3,
//! THENA Fusion, KittenSwap / nest on HyperEVM).
//!
//! Algebra is NOT a Uniswap V3 fork at the ABI level, in three ways that
//! each break a naive V3 leg (all verified on-chain 2026-12-23):
//!
//! 1. **Pool key**: one pool per token pair — no fee tier. The quoter /
//!    router params carry no `fee` / `tickSpacing` key at all.
//! 2. **Pool state**: `slot0()` does not exist; state is `globalState()`
//!    and its shape differs per Algebra generation (see
//!    [`AlgebraVariant`]). The fee is dynamic (volatility/plugin-driven),
//!    and on the Camelot generation it is direction-dependent
//!    (`feeZto` != `feeOtz` in general).
//! 3. **Periphery structs**: the SwapRouter `exactInputSingle` params are
//!    `(tokenIn, tokenOut, recipient, deadline, amountIn,
//!    amountOutMinimum, limitSqrtPrice)` (selector `0xbc651188`), and the
//!    newest Integral generation inserts a `deployer` address after
//!    `tokenOut` (selector `0x1679c792`, KittenSwap; the deployer value
//!    is `address(0)` there). Quoter shapes split the same way: classic
//!    flat `quoteExactInputSingle(address,address,uint256,uint160) ->
//!    (amountOut, fee)`, Integral struct form returning
//!    `(amountOut, amountIn, sqrtPriceX96After, ticksCrossed,
//!    gasEstimate, fee)`.
//!
//! The CL math itself is Uniswap-V3-identical (sqrtPriceX96 + active
//! liquidity), so the analytic model delegates to an inner
//! [`UniswapV3Pool`] with the directional fee substituted. The analytic
//! fee is approximate by construction (the live fee moves with the
//! plugin); exact amounts always come from the venue quoter
//! (`eth_call_quote` / `quote_call`), which is what validation uses.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::{DexType, Pool, PoolMetadata, PoolType, QuoteResponse};
use crate::pools::UniswapV3Pool;

sol! {
    /// Algebra classic (v1 / THENA Fusion, QuickSwap V3): 7-word
    /// globalState, single dynamic fee.
    #[sol(rpc)]
    interface IAlgebraPoolClassic {
        function globalState() external view returns (
            uint160 price, int24 tick, uint16 fee, uint16 timepointIndex,
            uint8 communityFeeToken0, uint8 communityFeeToken1, bool unlocked);
        function liquidity() external view returns (uint128);
        function token0() external view returns (address);
        function token1() external view returns (address);
        function factory() external view returns (address);
        function tickSpacing() external view returns (int24);
    }
    /// Camelot V3 generation: 8-word globalState with direction-dependent
    /// fees (`feeZto` for token0->token1, `feeOtz` for token1->token0).
    #[sol(rpc)]
    interface IAlgebraPoolDirectional {
        function globalState() external view returns (
            uint160 price, int24 tick, uint16 feeZto, uint16 feeOtz,
            uint16 timepointIndex, uint8 communityFeeToken0,
            uint8 communityFeeToken1, bool unlocked);
    }
    /// Algebra Integral (KittenSwap, nest): 6-word globalState; the fee
    /// is plugin-computed per swap, `fee` here is the current base fee.
    #[sol(rpc)]
    interface IAlgebraPoolIntegral {
        function globalState() external view returns (
            uint160 price, int24 tick, uint16 fee, uint16 pluginConfig,
            uint16 communityFee, bool unlocked);
    }
    /// Classic quoter (QuickSwap / Camelot): flat params, no pool key.
    #[sol(rpc)]
    interface IAlgebraQuoterClassic {
        function quoteExactInputSingle(address tokenIn, address tokenOut, uint256 amountIn, uint160 limitSqrtPrice)
            external returns (uint256 amountOut, uint16 fee);
    }
    /// Integral QuoterV2 without deployer in params (nest).
    #[sol(rpc)]
    interface IAlgebraQuoterV2 {
        struct QuoteExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            uint256 amountIn;
            uint160 limitSqrtPrice;
        }
        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external returns (uint256 amountOut, uint256 amountIn, uint160 sqrtPriceX96After,
                uint32 initializedTicksCrossed, uint256 gasEstimate, uint16 fee);
    }
    /// Integral QuoterV2 with deployer in params (KittenSwap).
    #[sol(rpc)]
    interface IAlgebraQuoterV2Deployer {
        struct QuoteExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            address deployer;
            uint256 amountIn;
            uint160 limitSqrtPrice;
        }
        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external returns (uint256 amountOut, uint256 amountIn, uint160 sqrtPriceX96After,
                uint32 initializedTicksCrossed, uint256 gasEstimate, uint16 fee);
    }
}

/// Which `globalState()` shape a venue's pools expose. The quoter/router
/// shape is derived from this plus `deployer` (see module docs):
/// Classic/DirectionalFee quote flat and route without deployer;
/// Integral quotes struct-form, with deployer iff `deployer.is_some()`,
/// and routes with deployer under the same condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AlgebraVariant {
    /// 7-word globalState, single fee (QuickSwap V3, THENA Fusion).
    Classic,
    /// 8-word globalState, feeZto/feeOtz (Camelot V3).
    DirectionalFee,
    /// 6-word globalState, plugin fee (KittenSwap, nest).
    Integral,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AlgebraPool {
    /// CL state + analytic math (sqrtPriceX96, liquidity, tokens,
    /// quoter, router). `inner.fee_ppm` holds max(fee_zto, fee_otz) —
    /// the conservative single-fee summary; directional quotes use the
    /// per-direction fields below.
    pub inner: UniswapV3Pool,
    pub variant: AlgebraVariant,
    /// `Some(deployer)` iff the venue's quoter/router params carry a
    /// deployer field (KittenSwap: `Some(Address::ZERO)`). `None` =
    /// classic params without deployer.
    pub deployer: Option<Address>,
    /// Dynamic fee token0->token1, ppm (1e6 = 100%).
    pub fee_zto_ppm: u32,
    /// Dynamic fee token1->token0, ppm.
    pub fee_otz_ppm: u32,
    pub tick_spacing: i32,
}

impl AlgebraPool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain: Chain,
        id: Address,
        token0: Address,
        token1: Address,
        token0_decimals: u8,
        token1_decimals: u8,
        variant: AlgebraVariant,
        deployer: Option<Address>,
        quoter: Address,
        router: Address,
    ) -> Self {
        let inner = UniswapV3Pool::new(
            chain, id, token0, token1, token0_decimals, token1_decimals,
            U256::ZERO, 0, 0, 0,
        )
        .with_quoter(quoter)
        .with_router(router);
        Self { inner, variant, deployer, fee_zto_ppm: 0, fee_otz_ppm: 0, tick_spacing: 0 }
    }

    pub fn id(&self) -> Address { self.inner.id }
    pub fn router(&self) -> Option<Address> { self.inner.router }

    fn sync_fee_summary(&mut self) {
        self.inner.fee_ppm = self.fee_zto_ppm.max(self.fee_otz_ppm);
    }

    /// Read (sqrtPriceX96, tick, fee_zto, fee_otz) for one pool.
    async fn fetch_state<P: Provider>(&self, provider: &P) -> Result<(U256, i32, u32, u32), ArlandaError> {
        let id = self.inner.id;
        let err = |e: alloy::contract::Error| ArlandaError::RpcError(e.to_string());
        match self.variant {
            AlgebraVariant::Classic => {
                let s = IAlgebraPoolClassic::new(id, provider).globalState().call().await.map_err(err)?;
                Ok((U256::from(s.price), s.tick.as_i32(), s.fee as u32, s.fee as u32))
            }
            AlgebraVariant::DirectionalFee => {
                let s = IAlgebraPoolDirectional::new(id, provider).globalState().call().await.map_err(err)?;
                Ok((U256::from(s.price), s.tick.as_i32(), s.feeZto as u32, s.feeOtz as u32))
            }
            AlgebraVariant::Integral => {
                let s = IAlgebraPoolIntegral::new(id, provider).globalState().call().await.map_err(err)?;
                Ok((U256::from(s.price), s.tick.as_i32(), s.fee as u32, s.fee as u32))
            }
        }
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let (sqrt_price, tick, fee_zto, fee_otz) = self.fetch_state(provider).await?;
        let liq = IAlgebraPoolClassic::new(self.inner.id, provider)
            .liquidity().call().await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.inner.sqrt_price_x96 = sqrt_price;
        self.inner.tick = tick;
        self.inner.liquidity = liq;
        self.fee_zto_ppm = fee_zto;
        self.fee_otz_ppm = fee_otz;
        self.sync_fee_summary();
        self.inner.stale = false;
        Ok(())
    }

    /// Batched refresh: one multicall for globalState (homogeneous per
    /// variant — a venue's pools all share it, but a mixed slice is
    /// grouped defensively) + one for liquidity.
    pub async fn refresh_many<P: Provider + Clone + 'static>(
        provider: &P,
        pools: &mut [&mut Self],
    ) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }
        const BATCH_SIZE: usize = 100;
        for chunk in pools.chunks_mut(BATCH_SIZE) {
            // Liquidity is variant-independent.
            let mut mc_liq = provider.multicall().dynamic();
            for pool in chunk.iter() {
                mc_liq = mc_liq.add_dynamic(
                    IAlgebraPoolClassic::new(pool.inner.id, provider).liquidity());
            }
            let liqs = mc_liq.aggregate().await
                .map_err(|e| ArlandaError::RpcError(e.to_string()))?;

            for variant in [AlgebraVariant::Classic, AlgebraVariant::DirectionalFee, AlgebraVariant::Integral] {
                let idx: Vec<usize> = chunk.iter().enumerate()
                    .filter(|(_, p)| p.variant == variant).map(|(i, _)| i).collect();
                if idx.is_empty() {
                    continue;
                }
                // (sqrtPrice, tick, fee_zto, fee_otz) per pool in idx order.
                let states: Vec<(U256, i32, u32, u32)> = match variant {
                    AlgebraVariant::Classic => {
                        let mut mc = provider.multicall().dynamic();
                        for &i in &idx {
                            mc = mc.add_dynamic(IAlgebraPoolClassic::new(chunk[i].inner.id, provider).globalState());
                        }
                        mc.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?
                            .into_iter()
                            .map(|s| (U256::from(s.price), s.tick.as_i32(), s.fee as u32, s.fee as u32))
                            .collect()
                    }
                    AlgebraVariant::DirectionalFee => {
                        let mut mc = provider.multicall().dynamic();
                        for &i in &idx {
                            mc = mc.add_dynamic(IAlgebraPoolDirectional::new(chunk[i].inner.id, provider).globalState());
                        }
                        mc.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?
                            .into_iter()
                            .map(|s| (U256::from(s.price), s.tick.as_i32(), s.feeZto as u32, s.feeOtz as u32))
                            .collect()
                    }
                    AlgebraVariant::Integral => {
                        let mut mc = provider.multicall().dynamic();
                        for &i in &idx {
                            mc = mc.add_dynamic(IAlgebraPoolIntegral::new(chunk[i].inner.id, provider).globalState());
                        }
                        mc.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?
                            .into_iter()
                            .map(|s| (U256::from(s.price), s.tick.as_i32(), s.fee as u32, s.fee as u32))
                            .collect()
                    }
                };
                for (j, &i) in idx.iter().enumerate() {
                    let (sqrt_price, tick, fee_zto, fee_otz) = states[j];
                    chunk[i].inner.sqrt_price_x96 = sqrt_price;
                    chunk[i].inner.tick = tick;
                    chunk[i].fee_zto_ppm = fee_zto;
                    chunk[i].fee_otz_ppm = fee_otz;
                    chunk[i].sync_fee_summary();
                }
            }
            for (i, pool) in chunk.iter_mut().enumerate() {
                pool.inner.liquidity = liqs[i];
                pool.inner.stale = false;
            }
        }
        Ok(())
    }

    /// Exact quote via the venue quoter (eth_call; the quoter simulates
    /// the swap and reverts internally — a revert here is on-chain truth
    /// the swap is non-viable, propagated like the V3 quoter path).
    pub async fn eth_call_quote<P: Provider>(
        &self,
        provider: &P,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<QuoteResponse, ArlandaError> {
        let quoter = self.inner.quoter;
        let amount_out = match (self.variant, self.deployer) {
            (AlgebraVariant::Integral, Some(deployer)) => {
                let params = IAlgebraQuoterV2Deployer::QuoteExactInputSingleParams {
                    tokenIn: token_in,
                    tokenOut: token_out,
                    deployer,
                    amountIn: amount_in,
                    limitSqrtPrice: alloy::primitives::Uint::ZERO,
                };
                IAlgebraQuoterV2Deployer::new(quoter, provider)
                    .quoteExactInputSingle(params).call().await
                    .map(|r| r.amountOut)
            }
            (AlgebraVariant::Integral, None) => {
                let params = IAlgebraQuoterV2::QuoteExactInputSingleParams {
                    tokenIn: token_in,
                    tokenOut: token_out,
                    amountIn: amount_in,
                    limitSqrtPrice: alloy::primitives::Uint::ZERO,
                };
                IAlgebraQuoterV2::new(quoter, provider)
                    .quoteExactInputSingle(params).call().await
                    .map(|r| r.amountOut)
            }
            _ => {
                IAlgebraQuoterClassic::new(quoter, provider)
                    .quoteExactInputSingle(token_in, token_out, amount_in, alloy::primitives::Uint::ZERO)
                    .call().await
                    .map(|r| r.amountOut)
            }
        }
        .map_err(|e| ArlandaError::RpcError(format!(
            "Algebra quoter reverted for pool {:?} ({:?}->{:?}, amount_in={}): {}",
            self.inner.id, token_in, token_out, amount_in, e
        )))?;
        Ok(QuoteResponse { amount_out, fee: U256::ZERO, price_impact_bps: 0 })
    }

    /// Quoter target + calldata for Multicall3-batched quoting.
    /// `amountOut` is the first return word in every quoter shape.
    pub fn quote_call(&self, token_in: Address, token_out: Address, amount_in: U256) -> (Address, Vec<u8>) {
        use alloy::sol_types::SolCall;
        let data = match (self.variant, self.deployer) {
            (AlgebraVariant::Integral, Some(deployer)) => {
                let params = IAlgebraQuoterV2Deployer::QuoteExactInputSingleParams {
                    tokenIn: token_in,
                    tokenOut: token_out,
                    deployer,
                    amountIn: amount_in,
                    limitSqrtPrice: alloy::primitives::Uint::ZERO,
                };
                IAlgebraQuoterV2Deployer::quoteExactInputSingleCall { params }.abi_encode()
            }
            (AlgebraVariant::Integral, None) => {
                let params = IAlgebraQuoterV2::QuoteExactInputSingleParams {
                    tokenIn: token_in,
                    tokenOut: token_out,
                    amountIn: amount_in,
                    limitSqrtPrice: alloy::primitives::Uint::ZERO,
                };
                IAlgebraQuoterV2::quoteExactInputSingleCall { params }.abi_encode()
            }
            _ => IAlgebraQuoterClassic::quoteExactInputSingleCall {
                tokenIn: token_in,
                tokenOut: token_out,
                amountIn: amount_in,
                limitSqrtPrice: alloy::primitives::Uint::ZERO,
            }
            .abi_encode(),
        };
        (self.inner.quoter, data)
    }

    /// Decode `amountOut` (first return word in all three quoter shapes).
    pub fn decode_quote_output(bytes: &[u8]) -> Option<U256> {
        if bytes.len() < 32 {
            return None;
        }
        Some(U256::from_be_slice(&bytes[..32]))
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        self.inner.balance_of(_provider, token).await
    }
}

impl Pool for AlgebraPool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.inner.tokens() }

    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        // Directional dynamic fee: substitute this direction's fee into
        // the shared CL analytic model.
        let mut model = self.inner.clone();
        model.fee_ppm = if token_in == self.inner.tokens[0] {
            self.fee_zto_ppm
        } else {
            self.fee_otz_ppm
        };
        model.quote_swap(token_in, token_out, amount_in)
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        self.inner.supports_pair(token_in, token_out)
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata {
            id: self.inner.id,
            dex_type: DexType::Algebra,
            tokens: self.inner.tokens,
            token0_decimals: self.inner.token0_decimals,
            token1_decimals: self.inner.token1_decimals,
            // Conservative summary (max of the two directional fees) for
            // single-fee consumers (topology edge weight, gas screens).
            fee_ppm: self.fee_zto_ppm.max(self.fee_otz_ppm),
        }
    }

    fn pool_type(&self) -> PoolType { PoolType::AMM }
    fn is_stale(&self) -> bool { self.inner.stale }
    fn reserves(&self) -> (U256, U256) { self.inner.reserves() }
    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) { self.inner.compute_delta(p0, p1) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    fn pool(variant: AlgebraVariant, deployer: Option<Address>) -> AlgebraPool {
        let t0 = address!("0000000000000000000000000000000000000001");
        let t1 = address!("0000000000000000000000000000000000000002");
        let mut p = AlgebraPool::new(
            Chain::Polygon, Address::ZERO, t0, t1, 18, 18,
            variant, deployer, Address::ZERO, Address::ZERO,
        );
        p.inner.sqrt_price_x96 = U256::from(1) << 96; // price 1
        p.inner.liquidity = 1_000_000 * 10u128.pow(18);
        p.fee_zto_ppm = 100;   // 0.01%
        p.fee_otz_ppm = 10_000; // 1%
        p
    }

    #[test]
    fn directional_fee_applies_per_direction() {
        let p = pool(AlgebraVariant::DirectionalFee, None);
        let (t0, t1) = (p.inner.tokens[0], p.inner.tokens[1]);
        let amt = U256::from(10u128.pow(18));
        let out_zto = p.quote_swap(t0, t1, amt).unwrap().amount_out;
        let out_otz = p.quote_swap(t1, t0, amt).unwrap().amount_out;
        // Same price/liquidity both ways: the 1%-fee direction must
        // return materially less than the 0.01%-fee direction.
        assert!(out_zto > out_otz);
        assert!(out_otz < amt * U256::from(995) / U256::from(1000));
        // Metadata fee is the conservative max.
        assert_eq!(p.metadata().fee_ppm, 10_000);
        assert_eq!(p.metadata().dex_type, DexType::Algebra);
    }

    #[test]
    fn quote_call_shapes_differ_by_variant() {
        let (t0, t1) = (
            address!("0000000000000000000000000000000000000001"),
            address!("0000000000000000000000000000000000000002"),
        );
        let amt = U256::from(1000u64);
        let classic = pool(AlgebraVariant::Classic, None).quote_call(t0, t1, amt).1;
        let integral = pool(AlgebraVariant::Integral, None).quote_call(t0, t1, amt).1;
        let integral_dep = pool(AlgebraVariant::Integral, Some(Address::ZERO)).quote_call(t0, t1, amt).1;
        // Flat classic: selector + 4 words. Struct: selector + 4 words
        // (different selector). Deployer struct: selector + 5 words.
        assert_eq!(classic.len(), 4 + 4 * 32);
        assert_eq!(integral.len(), 4 + 4 * 32);
        assert_ne!(classic[..4], integral[..4]);
        assert_eq!(integral_dep.len(), 4 + 5 * 32);
        assert_ne!(integral[..4], integral_dep[..4]);
    }

    #[test]
    fn decode_quote_first_word() {
        let mut bytes = vec![0u8; 64];
        bytes[31] = 42;
        assert_eq!(AlgebraPool::decode_quote_output(&bytes), Some(U256::from(42u64)));
        assert_eq!(AlgebraPool::decode_quote_output(&bytes[..16]), None);
    }
}
