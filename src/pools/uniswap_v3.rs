use alloy::primitives::{Address, U256};
use alloy::sol;
use alloy::providers::Provider;
use crate::engine::Chain;
use crate::pool::{Pool, PoolMetadata, DexType, PoolType, QuoteResponse};
use crate::errors::ArlandaError;

sol! {
    #[sol(rpc)]
    interface IUniswapV3Pool {
        function slot0() external view returns (uint160 sqrtPriceX96, int24 tick, uint16 observationIndex, uint16 observationCardinality, uint16 observationCardinalityNext, uint8 feeProtocol, bool unlocked);
        function liquidity() external view returns (uint128);
        function fee() external view returns (uint24);
        function token0() external view returns (address);
        function token1() external view returns (address);
    }

    /// Velodrome/Aerodrome Slipstream CLPool: `slot0` has NO `feeProtocol`
    /// field (6 return words vs Uniswap's 7) — decoding it with the
    /// Uniswap shape fails with a buffer overrun (hit live on Ink
    /// 2026-12-15). `fee()` is dynamic (factory `getSwapFee`).
    #[sol(rpc)]
    interface ISlipstreamPool {
        function slot0() external view returns (uint160 sqrtPriceX96, int24 tick, uint16 observationIndex, uint16 observationCardinality, uint16 observationCardinalityNext, bool unlocked);
    }

    /// Uniswap V3 QuoterV2. `quoteExactInputSingle` is NOT view (it actually
    /// runs the swap internally and then reverts), but calling it via `eth_call`
    /// (or `provider.call(...)`) gets the return values without state mutation.
    #[sol(rpc)]
    interface IQuoterV2 {
        struct QuoteExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            uint256 amountIn;
            uint24 fee;
            uint160 sqrtPriceLimitX96;
        }
        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external
            returns (uint256 amountOut, uint160 sqrtPriceX96After, uint32 initializedTicksCrossed, uint256 gasEstimate);
    }

    /// Slipstream/Ramses-style Quoter: same shape but the pool key is an
    /// `int24 tickSpacing`, which changes the function selector — the
    /// uint24-fee selector plain-reverts on these quoters (verified live
    /// 2026-12-15 against Velodrome's Ink Quoter: int24 selector reaches
    /// pool logic, uint24 selector reverts with no reason).
    #[sol(rpc)]
    interface IQuoterTickSpacing {
        struct QuoteExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            uint256 amountIn;
            int24 tickSpacing;
            uint160 sqrtPriceLimitX96;
        }
        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external
            returns (uint256 amountOut, uint160 sqrtPriceX96After, uint32 initializedTicksCrossed, uint256 gasEstimate);
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UniswapV3Pool {
    pub chain: Chain,
    pub id: Address,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    pub fee_ppm: u32,
    /// Value passed as the 4th `quoteExactInputSingle` param (the pool lookup
    /// key). Defaults to `fee_ppm` (Uniswap/Pancake semantics: the quoter
    /// resolves the pool via `factory.getPool(tokenIn, tokenOut, fee)`).
    /// Ramses V3's QuoterV2 instead keys pools by tickSpacing
    /// (verified 2026-12-07 on Elysium: its struct param is
    /// `(address,address,uint256,int24,uint160)`), so Ramses pools set this
    /// to the pool's tickSpacing at discovery time.
    pub quote_key: u32,
    /// When true, quotes are encoded with the int24-tickSpacing quoter ABI
    /// ([`IQuoterTickSpacing`]) instead of the uint24-fee one — Slipstream /
    /// Ramses quoters only expose that selector. `quote_key` then holds the
    /// pool's tickSpacing.
    pub quote_by_tick_spacing: bool,
    /// When true, `refresh`/`refresh_many` also read the pool's live `fee()`
    /// into `fee_ppm`. Ramses pools need this: their fee is dynamic
    /// (WHYPE/USDC: creation fee 3000, live fee 350) and the creation fee
    /// would overstate the analytic model's per-leg cost ~8.5x.
    /// Uniswap/Pancake fees are immutable, so this stays false for them.
    pub dynamic_fee: bool,
    /// Slipstream CLPool shape: 6-word `slot0` (no `feeProtocol`), decoded
    /// via [`ISlipstreamPool`]. Set only for Velodrome/Aerodrome CL pools;
    /// Ramses keeps the Uniswap 7-word shape.
    pub slipstream_slot0: bool,
    pub stale: bool,
    /// QuoterV2 address used for on-chain quotes. Defaults to the canonical
    /// Uniswap V3 mainnet QuoterV2; minor chains / V3 forks (PancakeV3 etc.)
    /// override it via [`with_quoter`](Self::with_quoter), since the quoter
    /// address differs per deployment and a wrong one silently reverts.
    pub quoter: Address,
    /// SwapRouter for the execution leg. `None` = use the chain's default Uniswap
    /// SwapRouter02; V3 forks (SushiSwap V3 etc.) set their own via
    /// [`with_router`](Self::with_router) so the arb leg hits the right pool.
    pub router: Option<Address>,
}

impl UniswapV3Pool {
    #[allow(clippy::too_many_arguments)] // pool constructor needs all fields; a builder would add indirection without clarity gain
    pub fn new(chain: Chain, id: Address, token0: Address, token1: Address, token0_decimals: u8, token1_decimals: u8, sqrt_price_x96: U256, liquidity: u128, tick: i32, fee_ppm: u32) -> Self {
        Self { chain, id, tokens: [token0, token1], token0_decimals, token1_decimals, sqrt_price_x96, liquidity, tick, fee_ppm, quote_key: fee_ppm, quote_by_tick_spacing: false, dynamic_fee: false, slipstream_slot0: false, stale: false, quoter: crate::constants::UNISWAP_V3_QUOTER_V2, router: None }
    }

    /// Override the QuoterV2 address (for non-mainnet chains and V3 forks).
    pub fn with_quoter(mut self, quoter: Address) -> Self {
        self.quoter = quoter;
        self
    }

    /// Override the pool lookup key passed to the quoter (Ramses V3: the
    /// pool's tickSpacing, not its fee).
    pub fn with_quote_key(mut self, key: u32) -> Self {
        self.quote_key = key;
        self
    }

    /// Encode quotes with the int24-tickSpacing quoter ABI (Slipstream /
    /// Ramses). Pair with [`with_quote_key`](Self::with_quote_key) set to the
    /// pool's tickSpacing.
    pub fn with_quote_by_tick_spacing(mut self) -> Self {
        self.quote_by_tick_spacing = true;
        self
    }

    /// Refresh the live fee from the pool on every refresh (Ramses V3:
    /// dynamic fee; creation fee is not the live fee).
    pub fn with_dynamic_fee(mut self) -> Self {
        self.dynamic_fee = true;
        self
    }

    /// Mark as a Slipstream CLPool (6-word `slot0`, dynamic `fee()`).
    pub fn with_slipstream_slot0(mut self) -> Self {
        self.slipstream_slot0 = true;
        self
    }

    /// Override the SwapRouter (for V3 forks like SushiSwap V3).
    pub fn with_router(mut self, router: Address) -> Self {
        self.router = Some(router);
        self
    }

    pub async fn refresh_many<P: Provider + Clone + 'static>(provider: &P, pools: &mut [&mut Self]) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }
        // Chunks run concurrently (bounded): the old sequential pass needed
        // 3 multicalls per 100 pools, so a few thousand V3 pools (Sonic
        // Uni+Shadow+Sushi V3) blew the refresh timeout at public-RPC
        // latency, and one failed chunk aborted the whole family. A failed
        // chunk now marks just its pools stale.
        use futures::stream::{self, StreamExt};
        const BATCH_SIZE: usize = 100;
        const CONCURRENCY: usize = 8;
        // (id, slipstream_slot0, dynamic_fee) per pool, chunked by index.
        let meta: Vec<(Address, bool, bool)> =
            pools.iter().map(|p| (p.id, p.slipstream_slot0, p.dynamic_fee)).collect();
        let chunks: Vec<(usize, Vec<(Address, bool, bool)>)> = meta
            .chunks(BATCH_SIZE)
            .enumerate()
            .map(|(i, c)| (i * BATCH_SIZE, c.to_vec()))
            .collect();
        type ChunkOut = Vec<(U256, i32, u128, Option<u32>)>;
        let results = stream::iter(chunks)
            .map(|(start, chunk)| {
                let provider = provider.clone();
                async move {
                    let res: Result<ChunkOut, ArlandaError> = async {
                        // slot0 decode shape differs for Slipstream CLPools
                        // (6 words, no feeProtocol) vs Uniswap/Ramses (7) —
                        // batch each shape separately; a mixed typed
                        // multicall would fail wholesale.
                        let mut slot0_out: Vec<Option<(U256, i32)>> = vec![None; chunk.len()];
                        let uni_idx: Vec<usize> = chunk.iter().enumerate()
                            .filter(|(_, c)| !c.1).map(|(i, _)| i).collect();
                        let slip_idx: Vec<usize> = chunk.iter().enumerate()
                            .filter(|(_, c)| c.1).map(|(i, _)| i).collect();
                        if !uni_idx.is_empty() {
                            let mut mc = provider.multicall().dynamic();
                            for &i in &uni_idx {
                                mc = mc.add_dynamic(IUniswapV3Pool::new(chunk[i].0, &provider).slot0());
                            }
                            let res = mc.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
                            for (j, &i) in uni_idx.iter().enumerate() {
                                slot0_out[i] = Some((U256::from(res[j].sqrtPriceX96), res[j].tick.as_i32()));
                            }
                        }
                        if !slip_idx.is_empty() {
                            let mut mc = provider.multicall().dynamic();
                            for &i in &slip_idx {
                                mc = mc.add_dynamic(ISlipstreamPool::new(chunk[i].0, &provider).slot0());
                            }
                            let res = mc.aggregate().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
                            for (j, &i) in slip_idx.iter().enumerate() {
                                slot0_out[i] = Some((U256::from(res[j].sqrtPriceX96), res[j].tick.as_i32()));
                            }
                        }
                        let mut multicall_liq = provider.multicall().dynamic();
                        for c in &chunk {
                            multicall_liq = multicall_liq.add_dynamic(IUniswapV3Pool::new(c.0, &provider).liquidity());
                        }
                        let liq_results = multicall_liq.aggregate().await
                            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
                        // Dynamic-fee pools (Ramses V3): one extra batched
                        // fee() call per such pool; skipped when none present.
                        let dyn_idx: Vec<usize> = chunk.iter().enumerate()
                            .filter(|(_, c)| c.2).map(|(i, _)| i).collect();
                        let mut fee_out: Vec<Option<u32>> = vec![None; chunk.len()];
                        if !dyn_idx.is_empty() {
                            let mut multicall_fee = provider.multicall().dynamic();
                            for &i in &dyn_idx {
                                multicall_fee = multicall_fee.add_dynamic(IUniswapV3Pool::new(chunk[i].0, &provider).fee());
                            }
                            let fees = multicall_fee.aggregate().await
                                .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
                            for (j, &i) in dyn_idx.iter().enumerate() {
                                fee_out[i] = fees[j].try_into().ok();
                            }
                        }
                        Ok(chunk.iter().enumerate().map(|(i, _)| {
                            let (sqrt_price, tick) = slot0_out[i].expect("slot0 batched for every pool");
                            (sqrt_price, tick, liq_results[i], fee_out[i])
                        }).collect())
                    }.await;
                    (start, chunk.len(), res)
                }
            })
            .buffer_unordered(CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        let mut failed = 0usize;
        for (start, n, res) in results {
            match res {
                Ok(rows) => {
                    for (k, (sqrt_price, tick, liquidity, fee)) in rows.into_iter().enumerate() {
                        let pool = &mut *pools[start + k];
                        pool.sqrt_price_x96 = sqrt_price;
                        pool.tick = tick;
                        pool.liquidity = liquidity;
                        if let Some(fee) = fee { pool.fee_ppm = fee; }
                        pool.stale = false;
                    }
                }
                Err(_) => {
                    failed += n;
                    for k in 0..n { pools[start + k].stale = true; }
                }
            }
        }
        if failed > 0 {
            tracing::warn!("UniswapV3 refresh: {failed} pool(s) marked stale after batch RPC failure");
        }
        Ok(())
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let pool = IUniswapV3Pool::new(self.id, provider);
        let (sqrt_price, tick) = if self.slipstream_slot0 {
            let s0 = ISlipstreamPool::new(self.id, provider).slot0().call().await
                .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
            (U256::from(s0.sqrtPriceX96), s0.tick.as_i32())
        } else {
            let s0 = pool.slot0().call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
            (U256::from(s0.sqrtPriceX96), s0.tick.as_i32())
        };
        let liq = pool.liquidity().call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        if self.dynamic_fee {
            let fee = pool.fee().call().await.map_err(|e| ArlandaError::RpcError(e.to_string()))?;
            self.fee_ppm = fee.try_into().unwrap_or(self.fee_ppm);
        }

        self.sqrt_price_x96 = sqrt_price;
        self.tick = tick;
        self.liquidity = liq;
        self.stale = false;
        Ok(())
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        // V3 doesn't have reserves in the same way, but we return virtual balances for the solver
        let (r0, r1) = self.reserves();
        if token == self.tokens[0] { Ok(r0) }
        else if token == self.tokens[1] { Ok(r1) }
        else { Err(ArlandaError::UnsupportedPair(token, Address::ZERO)) }
    }
}

impl UniswapV3Pool {
    /// Accurate quote via the Uniswap V3 QuoterV2 contract. Falls back to the
    /// in-memory constant-product approximation if the on-chain call fails
    /// (e.g. when running against a chain where QuoterV2 isn't deployed).
    ///
    /// QuoterV2 actually runs the swap internally and then reverts to return
    /// values via the revert data; alloy's generated `.call().await` handles
    /// this correctly via `eth_call`.
    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        // Slipstream/Ramses quoters expose only the int24-tickSpacing
        // selector; route those pools through the matching ABI.
        let quote_result = if self.quote_by_tick_spacing {
            let params = IQuoterTickSpacing::QuoteExactInputSingleParams {
                tokenIn: token_in,
                tokenOut: token_out,
                amountIn: amount_in,
                tickSpacing: alloy::primitives::Signed::<24, 1>::try_from(self.quote_key as i32)
                    .unwrap_or_default(),
                sqrtPriceLimitX96: alloy::primitives::Uint::ZERO,
            };
            IQuoterTickSpacing::new(self.quoter, provider)
                .quoteExactInputSingle(params).call().await
                .map(|ret| ret.amountOut)
        } else {
            let params = IQuoterV2::QuoteExactInputSingleParams {
                tokenIn: token_in,
                tokenOut: token_out,
                amountIn: amount_in,
                fee: alloy::primitives::Uint::<24, 1>::from(self.quote_key),
                sqrtPriceLimitX96: alloy::primitives::Uint::ZERO,
            };
            IQuoterV2::new(self.quoter, provider)
                .quoteExactInputSingle(params).call().await
                .map(|ret| ret.amountOut)
        };
        match quote_result {
            Ok(amount_out) => Ok(QuoteResponse {
                amount_out,
                fee: U256::ZERO,
                price_impact_bps: 0,
            }),
            Err(e) => {
                // A QuoterV2 revert is on-chain truth that the swap is non-viable
                // (e.g. amount_in crosses all initialized ticks / exhausts
                // liquidity). Falling back to the single-range in-memory quote
                // would return an optimistic amount that poisons the trusted
                // on-chain cycle filter and reverts on execution. Propagate it.
                Err(ArlandaError::RpcError(format!(
                    "V3 QuoterV2 reverted for pool {:?} ({:?}→{:?}, amount_in={}): {}",
                    self.id, token_in, token_out, amount_in, e
                )))
            }
        }
    }

    /// QuoterV2 target + `quoteExactInputSingle` calldata for an exact-input
    /// quote — for Multicall3-batched cycle simulation (vs the one-shot
    /// `eth_call_quote`). Decode the result with [`decode_quote_output`].
    pub fn quote_call(&self, token_in: Address, token_out: Address, amount_in: U256) -> (Address, Vec<u8>) {
        use alloy::sol_types::SolCall;
        if self.quote_by_tick_spacing {
            let params = IQuoterTickSpacing::QuoteExactInputSingleParams {
                tokenIn: token_in,
                tokenOut: token_out,
                amountIn: amount_in,
                tickSpacing: alloy::primitives::Signed::<24, 1>::try_from(self.quote_key as i32)
                    .unwrap_or_default(),
                sqrtPriceLimitX96: alloy::primitives::Uint::ZERO,
            };
            return (self.quoter, IQuoterTickSpacing::quoteExactInputSingleCall { params }.abi_encode());
        }
        let params = IQuoterV2::QuoteExactInputSingleParams {
            tokenIn: token_in,
            tokenOut: token_out,
            amountIn: amount_in,
            fee: alloy::primitives::Uint::<24, 1>::from(self.quote_key),
            sqrtPriceLimitX96: alloy::primitives::Uint::ZERO,
        };
        (self.quoter, IQuoterV2::quoteExactInputSingleCall { params }.abi_encode())
    }

    /// Decode `amountOut` from a `quoteExactInputSingle` return.
    pub fn decode_quote_output(bytes: &[u8]) -> Option<U256> {
        use alloy::sol_types::SolCall;
        IQuoterV2::quoteExactInputSingleCall::abi_decode_returns(bytes).ok().map(|r| r.amountOut)
    }
}

impl Pool for UniswapV3Pool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> { self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect() }
    fn quote_swap(&self, token_in: Address, _token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        let sqrt_p = crate::pool::u256_to_f64(self.sqrt_price_x96) / (2.0f64.powi(96));
        let liq = self.liquidity as f64;
        if liq <= 0.0 || sqrt_p <= 0.0 {
            return Ok(QuoteResponse { amount_out: U256::ZERO, fee: U256::ZERO, price_impact_bps: 0 });
        }
        let amount_in_f = crate::pool::u256_to_f64(amount_in);
        let fee_factor = 1.0 - (self.fee_ppm as f64 / 1000000.0);
        let amount_in_after_fee = amount_in_f * fee_factor;

        let amount_out_f = if token_in == self.tokens[0] {
            let p = sqrt_p * sqrt_p;
            let denom = liq + sqrt_p * amount_in_after_fee;
            if denom <= 0.0 { 0.0 } else { p * liq * amount_in_after_fee / denom }
        } else {
            let p = sqrt_p * sqrt_p;
            let denom = liq * p - sqrt_p * amount_in_after_fee;
            if denom <= 0.0 { 0.0 } else { liq * amount_in_after_fee / denom }
        };

        let amount_out = if amount_out_f.is_finite() && amount_out_f > 0.0 {
            U256::from(amount_out_f as u128)
        } else {
            U256::ZERO
        };

        Ok(QuoteResponse { amount_out, fee: U256::ZERO, price_impact_bps: 0 })
    }

    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        (token_in == self.tokens[0] && token_out == self.tokens[1]) || (token_in == self.tokens[1] && token_out == self.tokens[0])
    }

    fn metadata(&self) -> PoolMetadata {
        PoolMetadata { id: self.id, dex_type: DexType::UniswapV3, tokens: [self.tokens[0], self.tokens[1]], token0_decimals: self.token0_decimals, token1_decimals: self.token1_decimals, fee_ppm: self.fee_ppm }
    }

    fn pool_type(&self) -> PoolType { PoolType::AMM }
    fn is_stale(&self) -> bool { self.stale }
    fn reserves(&self) -> (U256, U256) {
        if self.liquidity == 0 || self.sqrt_price_x96 == U256::ZERO {
            return (U256::ZERO, U256::ZERO);
        }
        let liq = U256::from(self.liquidity);
        let two_96 = U256::from(1) << 96;
        let x = liq * two_96 / self.sqrt_price_x96;
        let y = liq * self.sqrt_price_x96 / two_96;
        (x, y)
    }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        if !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 { return (0.0, 0.0); }
        let target_price = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target_price.is_finite() || target_price <= 0.0 { return (0.0, 0.0); }
        let current_sqrt_p = crate::pool::u256_to_f64(self.sqrt_price_x96) / (2.0f64.powi(96));
        let liq = self.liquidity as f64;

        if liq == 0.0 || current_sqrt_p == 0.0 { return (0.0, 0.0); }

        let target_sqrt_p = target_price.sqrt();

        let delta_x = liq * (1.0 / target_sqrt_p - 1.0 / current_sqrt_p);
        let delta_y = liq * (target_sqrt_p - current_sqrt_p);

        (delta_x, delta_y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Chain;

    #[test]
    fn test_uniswap_v3_quote_swap_token0_to_token1() {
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

        let amount_in = U256::from(10u128.pow(18));
        let res = pool.quote_swap(t0, t1, amount_in).unwrap();
        assert!(res.amount_out > U256::ZERO);
        assert!(res.amount_out < amount_in);
    }

    #[test]
    fn test_uniswap_v3_quote_swap_token1_to_token0() {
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

        let amount_in = U256::from(10u128.pow(18));
        let res = pool.quote_swap(t1, t0, amount_in).unwrap();
        assert!(res.amount_out > U256::ZERO);
        assert!(res.amount_out < amount_in);
    }

    #[test]
    fn test_uniswap_v3_quote_swap_asymmetric() {
        let t0 = crate::constants::WETH_ADDRESS;
        let t1 = crate::constants::USDC_ADDRESS;

        // sqrtPriceX96 for 2:1 price (token0 worth twice token1): √2 * 2^96 ≈ 1.414 * 2^96
        let sqrt_p = (2.0f64).sqrt();
        let sqrt_p_96 = U256::from((sqrt_p * (2.0f64.powi(96))) as u128);

        let liq_amount = 100_000_000_000_000_000_000u128;
        let pool = UniswapV3Pool::new(
            Chain::Ethereum, Address::ZERO, t0, t1, 18, 18,
            sqrt_p_96,
            liq_amount,
            0,
            0
        );

        let amount_in = U256::from(10u128.pow(18));

        let res_0_1 = pool.quote_swap(t0, t1, amount_in).unwrap();
        let res_1_0 = pool.quote_swap(t1, t0, amount_in).unwrap();

        // At P=2, selling token0 (worth 2 token1) should yield ~2x output
        assert!(res_0_1.amount_out > U256::ZERO);
        // At P=2, selling token1 (worth 0.5 token0) should yield ~0.5x output
        assert!(res_1_0.amount_out > U256::ZERO);
        assert!(res_1_0.amount_out < amount_in);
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

        let (d0, d1) = pool.compute_delta(1.1, 1.0);
        assert!(d0 < 0.0);
        assert!(d1 > 0.0);
    }
}
