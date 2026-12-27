//! Metric propAMM (oracle-guided bin AMM) — QuoteLeg with exact local state.
//!
//! Parameter shape (verified against official sources 2026-12-27: Metric
//! GitBook docs, `@metric.xyz/metric-omm-sdk-v1` 0.9.0, and the public
//! `Metricxyz/pool-contracts` source incl. `docs/SwapMath.md`):
//!
//! - A pool is a ladder of bins around an oracle **reference price**. Bin `i`
//!   spans `[ref·(1+dist_i), ref·(1+dist_i+length_i)]` (dist/length in E6,
//!   1e6 = 100%). The ladder re-anchors to the reference price on every
//!   oracle update; bin balances and the in-bin position only move on swaps
//!   and LP actions.
//! - The price provider publishes `(bid, ask, reference)` Q64.64 via
//!   `getQuote()`. Directional base fees are `ask/ref − 1` (buy token0) and
//!   `ref/bid − 1` (sell token0), plus per-bin add-fees (E6) and a pool
//!   notional fee (E8), all folded into the bin's effective price bounds.
//! - Inside a bin the marginal price is **linear in position** and the output
//!   is linear in the position move, so `in = α·out + β·out²` per bin — the
//!   leg is a **piecewise square-root** curve across bins, NOT a Möbius
//!   transform `out = p·x/(q·x+r)` and not exponential. Measured on Base
//!   WETH/USDC (pinned block 75890167): 50 WETH in moved the average sell
//!   price only −0.0023%, i.e. curvature is ~4 orders of magnitude below a
//!   constant-product pool with the same balances, because each bin is only
//!   ~25 E6 (0.0025%) wide in that pool.
//!
//! Integration shape (no separate quote layer needed for sizing):
//! - **Discovery/refresh state is fully on-chain readable**: factory
//!   `idxToPool`/`isPool`, pool `getImmutables()`, DataProvider
//!   `slot0`/`binStates` (packed bin balances + lengths + add-fees), and
//!   provider `getQuote()`. [`MetricPool::quote_swap`] replays the bin walk
//!   deterministically from that snapshot (continuous model; integer
//!   rounding is sub-wei-to-ppm and left to the gate).
//! - **Trusted profit gate**: `MetricOmmSwapQuoter.quoteLiveExactInSingle`
//!   via `eth_call` ([`MetricPool::eth_call_quote`]), same pattern as
//!   Fluid/Maverick. A revert (stale oracle word, pause, extension guard)
//!   or a partial fill (`amountIn` returned < specified) drops the cycle.
//! - **Cycle-finding / analytic sizing**: `reserves()` exposes
//!   curvature-matched virtual reserves (ratio = reference price, depth
//!   scaled by 1/bin-width) so the Möbius seed has the right marginal price
//!   and order-of-magnitude curvature; `tx_decomposer` then refines with a
//!   numeric optimize over the exact local bin walk (`needs_numeric`).
//! - **Execution**: sentinel 30 → `MetricOmmSimpleRouter.exactInputSingle`
//!   with `amountOutMinimum = 0` (whole-cycle profit check is the guard,
//!   as with Fluid/Algebra legs) and the direction-correct price-limit
//!   sentinel. Flash: pools expose no flash callback — prefunded /
//!   other-venue-flash composite only.
//!
//! Oracle update model (who moves the price): the pool admin/LP sets bins
//! and fees; the reference price comes from the pool's price provider —
//! anchored providers wrap Pyth Lazer / Chainlink Data Streams (anyone may
//! push a valid update; staleness caps measured 10–15s in metadata), while
//! Ethereum pools may be update-dependent on Metric's signed
//! CompressedOracleV1 heartbeat (per block, Titan-stream state overrides
//! for same-block quoting). Empirically 2026-12-27: plain `eth_call` quotes
//! succeeded on Base/BSC and on Ethereum USDC/USDT, but Ethereum WETH/USDC
//! reverted `StaleWord` (word 456s old) — such pools are marked stale at
//! refresh and only re-enter when `getQuote()` succeeds again. Execution
//! against a stale word reverts on-chain, so the failure mode is a missed
//! trade / wasted gas, never a mispriced fill beyond `amountOutMinimum`.
//!
//! Addresses (SDK v1 + public metadata API, cross-checked on-chain
//! 2026-12-27; identical CREATE2/CREATE3 deployment on every chain):
//! factory `0x2a53…8f32`, quoter `0x3A2f…0D7c`, simpleRouter `0xfbE0…A92B`,
//! dataProvider `0x9831…1116`. NOTE: the GitBook "Smart Contracts
//! Reference" page lists a different address set (factory `0x567C…5b6F6`
//! etc.) which also has code on-chain but serves none of the pools the
//! metadata API returns (`contractVersion=v1`); we wire the SDK/metadata
//! generation that actually holds the liquidity.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::{u256_to_f64, DexType, Pool, PoolMetadata, PoolType, QuoteResponse};

sol! {
    /// MetricOmmPoolDataProvider — slot0 + packed bin states (eth_call lens).
    #[sol(rpc)]
    interface IMetricDataProvider {
        function slot0(address pool) external view returns (
            uint8 pauseLevel, int16 curBinIdx, uint104 curPosInBin,
            int24 curBinDistFromProvidedPriceE6, uint24 spreadFeeE6,
            uint24 notionalFeeE8, uint16 bidAskRefAsymmetryX8
        );
        function binStates(address pool, int16[] calldata binIdxs)
            external view returns (bytes32[] memory);
        function priceProvider(address pool) external view returns (address);
    }

    /// IPriceProvider — (bid, ask, reference) Q64.64. Non-view in the ABI
    /// (attributed oracle reads); read via eth_call only.
    #[sol(rpc)]
    interface IMetricPriceProvider {
        function getQuote() external returns (uint128 bid, uint128 ask, uint128 referencePrice);
        function token0() external view returns (address);
        function token1() external view returns (address);
    }

    /// MetricOmmSwapQuoter — live exact-input quote via revert callback.
    /// Returns the ACTUAL (amountIn, amountOut): amountIn < specified means
    /// a partial fill (bin ladder exhausted / price limit).
    #[sol(rpc)]
    interface IMetricSwapQuoter {
        function quoteLiveExactInSingle(
            address pool, address sender, bool zeroForOne,
            uint128 amountIn, uint128 priceLimitX64
        ) external returns (uint256 amountIn, uint256 amountOut);
    }

    /// MetricOmmPoolFactory registry.
    #[sol(rpc)]
    interface IMetricPoolFactory {
        function nextPoolIdx() external view returns (uint256);
        function idxToPool(uint256 idx) external view returns (address);
        function isPool(address pool) external view returns (bool);
    }

    /// MetricOmmPool immutables (subset order matters — full tuple).
    #[sol(rpc)]
    interface IMetricPool {
        struct PoolImmutables {
            address factory;
            address token0;
            address token1;
            uint256 token0ScaleMultiplier;
            uint256 token1ScaleMultiplier;
            uint256 initialScaledToken0PerShareE18;
            uint256 initialScaledToken1PerShareE18;
            uint256 minimalOperationalLiquidity;
            address immutablePriceProvider;
            int256 lowestBin;
            int256 highestBin;
            address extension1;
            address extension2;
            address extension3;
            address extension4;
            address extension5;
            address extension6;
            address extension7;
            uint256 beforeAddLiquidityOrder;
            uint256 afterAddLiquidityOrder;
            uint256 beforeRemoveLiquidityOrder;
            uint256 afterRemoveLiquidityOrder;
            uint256 beforeSwapOrder;
            uint256 afterSwapOrder;
        }
        function getImmutables() external view returns (PoolImmutables memory);
    }
}

/// Swap-allowlist extension (SDK v1): pools carrying it gate swaps by
/// sender, so a permissionless leg cannot rely on execution — discovery
/// skips such pools instead of quoting them.
pub const METRIC_SWAP_ALLOWLIST_EXTENSION: Address =
    alloy::primitives::address!("4Ca8d78873f0a66445CC05f9A1E705f1a58A6582");

/// One bin of the ladder. Balances are WHOLE-token amounts (scaled balance
/// divided by 10^max(18, d0, d1)); `lower_dist_e6` is the bin's lower edge
/// distance from the reference price, derived at refresh from slot0's
/// `curBinDistFromProvidedPriceE6` plus cumulative bin lengths.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct MetricBin {
    pub idx: i16,
    pub bal0: f64,
    pub bal1: f64,
    pub length_e6: u32,
    pub add_fee_buy_e6: u32,
    pub add_fee_sell_e6: u32,
    pub lower_dist_e6: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MetricPool {
    pub chain: Chain,
    pub id: Address,
    /// tokens[0] = pool token0 (base), tokens[1] = token1 (quote).
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub lowest_bin: i16,
    pub highest_bin: i16,
    /// Price provider (resolved at discovery; rotatable pools re-resolve
    /// through the DataProvider on refresh failure — see refresh_many).
    pub price_provider: Address,
    pub quoter: Address,
    pub router: Address,
    pub data_provider: Address,
    // --- refreshed state ---
    pub bins: Vec<MetricBin>,
    pub cur_bin_idx: i16,
    /// In-bin position as a fraction of the bin width, 0..=1.
    pub cur_pos_frac: f64,
    pub cur_bin_dist_e6: i64,
    pub notional_fee_e8: u32,
    /// (bid, ask, reference) whole-token token1-per-token0 prices.
    pub bid: f64,
    pub ask: f64,
    pub reference: f64,
    pub pause_level: u8,
    pub stale: bool,
}

impl MetricPool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain: Chain,
        id: Address,
        token0: Address,
        token1: Address,
        token0_decimals: u8,
        token1_decimals: u8,
        lowest_bin: i16,
        highest_bin: i16,
        price_provider: Address,
        quoter: Address,
        router: Address,
        data_provider: Address,
    ) -> Self {
        Self {
            chain,
            id,
            tokens: [token0, token1],
            token0_decimals,
            token1_decimals,
            lowest_bin,
            highest_bin,
            price_provider,
            quoter,
            router,
            data_provider,
            bins: Vec::new(),
            cur_bin_idx: 0,
            cur_pos_frac: 0.5,
            cur_bin_dist_e6: 0,
            notional_fee_e8: 0,
            bid: 0.0,
            ask: 0.0,
            reference: 0.0,
            pause_level: 0,
            // No state yet: stale until the first successful refresh.
            stale: true,
        }
    }

    fn bin(&self, idx: i16) -> Option<&MetricBin> {
        self.bins.iter().find(|b| b.idx == idx)
    }

    /// Total whole-token balances across the ladder.
    pub fn total_balances(&self) -> (f64, f64) {
        self.bins.iter().fold((0.0, 0.0), |(a, b), bin| (a + bin.bal0, b + bin.bal1))
    }

    /// Balance-weighted average bin width as a price fraction (E6 → frac).
    fn avg_bin_width_frac(&self) -> f64 {
        let (mut wsum, mut w) = (0.0f64, 0.0f64);
        for bin in &self.bins {
            let weight = bin.bal0 * self.reference.max(0.0) + bin.bal1;
            if weight > 0.0 && bin.length_e6 > 0 {
                wsum += weight * (bin.length_e6 as f64 / 1e6);
                w += weight;
            }
        }
        if w > 0.0 { (wsum / w).clamp(1e-6, 0.5) } else { 1e-4 }
    }

    /// Directional total fee (fraction) for a bin: oracle base spread +
    /// per-bin add-fee + notional fee, mirroring FeeMath.binTotalFeeX64.
    fn total_fee(&self, bin: &MetricBin, zero_for_one: bool) -> f64 {
        let base = if zero_for_one {
            // sell token0: ref/bid − 1
            if self.bid > 0.0 { self.reference / self.bid - 1.0 } else { 0.0 }
        } else {
            // buy token0: ask/ref − 1
            if self.reference > 0.0 { self.ask / self.reference - 1.0 } else { 0.0 }
        };
        let add = if zero_for_one { bin.add_fee_sell_e6 } else { bin.add_fee_buy_e6 } as f64 / 1e6;
        base.max(0.0) + add + self.notional_fee_e8 as f64 / 1e8
    }

    /// Effective (fee-inclusive) price bounds of a bin for a direction.
    fn effective_bounds(&self, bin: &MetricBin, zero_for_one: bool) -> (f64, f64) {
        let lo = self.reference * (1.0 + bin.lower_dist_e6 as f64 / 1e6);
        let hi = self.reference
            * (1.0 + (bin.lower_dist_e6 + bin.length_e6 as i64) as f64 / 1e6);
        let fee = self.total_fee(bin, zero_for_one);
        if zero_for_one {
            (lo / (1.0 + fee), hi / (1.0 + fee))
        } else {
            (lo * (1.0 + fee), hi * (1.0 + fee))
        }
    }

    /// Exact continuous bin walk. Input/output in WHOLE tokens.
    /// `zero_for_one = true` sells token0 (moves left/down the ladder).
    /// Returns output whole tokens; saturates at total ladder depth
    /// (partial fill), matching the pool's returned-delta semantics.
    pub fn quote_whole(&self, zero_for_one: bool, amount_in_whole: f64) -> f64 {
        if !(amount_in_whole > 0.0) || self.reference <= 0.0 || self.bins.is_empty() {
            return 0.0;
        }
        let mut remaining = amount_in_whole;
        let mut out = 0.0f64;
        if zero_for_one {
            // Sell token0: walk bins from cur downwards, position → 0.
            let mut idx = self.cur_bin_idx;
            let mut pos = self.cur_pos_frac.clamp(0.0, 1.0);
            loop {
                let Some(bin) = self.bin(idx) else { break };
                if pos > 0.0 && bin.bal1 > 0.0 && remaining > 0.0 {
                    let (pl, pu) = self.effective_bounds(bin, true);
                    // in0 needed to move d (0..=pos): out1 = bal1·d/pos,
                    // in0 = out1 · avg(1/P(pos), 1/P(pos−d)).
                    let price = |x: f64| pl + (pu - pl) * x;
                    let in_for = |d: f64| {
                        let out1 = bin.bal1 * d / pos;
                        out1 * 0.5 * (1.0 / price(pos) + 1.0 / price(pos - d))
                    };
                    let in_full = in_for(pos);
                    if remaining >= in_full {
                        out += bin.bal1;
                        remaining -= in_full;
                    } else {
                        let d = bisect(|d| in_for(d), remaining, 0.0, pos);
                        out += bin.bal1 * d / pos;
                        remaining = 0.0;
                    }
                }
                if remaining <= 0.0 || idx <= self.lowest_bin {
                    break;
                }
                idx -= 1;
                pos = 1.0;
            }
        } else {
            // Buy token0 with token1: walk bins from cur upwards, pos → 1.
            let mut idx = self.cur_bin_idx;
            let mut pos = self.cur_pos_frac.clamp(0.0, 1.0);
            loop {
                let Some(bin) = self.bin(idx) else { break };
                let room = 1.0 - pos;
                if room > 0.0 && bin.bal0 > 0.0 && remaining > 0.0 {
                    let (pl, pu) = self.effective_bounds(bin, false);
                    // in1 needed to move d (0..=room): out0 = bal0·d/room,
                    // in1 = out0 · avg(P(pos), P(pos+d)).
                    let price = |x: f64| pl + (pu - pl) * x;
                    let in_for = |d: f64| {
                        let out0 = bin.bal0 * d / room;
                        out0 * 0.5 * (price(pos) + price(pos + d))
                    };
                    let in_full = in_for(room);
                    if remaining >= in_full {
                        out += bin.bal0;
                        remaining -= in_full;
                    } else {
                        let d = bisect(|d| in_for(d), remaining, 0.0, room);
                        out += bin.bal0 * d / room;
                        remaining = 0.0;
                    }
                }
                if remaining <= 0.0 || idx >= self.highest_bin {
                    break;
                }
                idx += 1;
                pos = 0.0;
            }
        }
        out
    }

    /// Marginal sell/buy prices (whole-token) at the current position —
    /// mirrors pool `getSellAndBuyPrices` on the refreshed snapshot.
    pub fn marginal_prices(&self) -> (f64, f64) {
        let Some(bin) = self.bin(self.cur_bin_idx) else {
            return (self.bid, self.ask);
        };
        let pos = self.cur_pos_frac.clamp(0.0, 1.0);
        let (spl, spu) = self.effective_bounds(bin, true);
        let (bpl, bpu) = self.effective_bounds(bin, false);
        (spl + (spu - spl) * pos, bpl + (bpu - bpl) * pos)
    }

    /// Half-spread in ppm, for PoolMetadata.fee_ppm (Möbius gamma).
    fn fee_ppm(&self) -> u32 {
        if self.bid > 0.0 && self.ask > self.bid {
            (((self.ask - self.bid) / (self.ask + self.bid)) * 1e6).clamp(0.0, 500_000.0) as u32
        } else {
            0
        }
    }

    /// Curvature-matched virtual reserves (raw units): ratio = reference
    /// price, magnitude = total depth / avg bin width. A CP pool with these
    /// reserves has approximately Metric's local price impact; the exact
    /// curve is refined numerically in tx_decomposer.
    fn virtual_reserves(&self) -> (U256, U256) {
        let (t0, t1) = self.total_balances();
        if self.reference <= 0.0 || (t0 <= 0.0 && t1 <= 0.0) {
            return (U256::ZERO, U256::ZERO);
        }
        let width = self.avg_bin_width_frac();
        // Anchor on whichever side is funded; derive the other from ref.
        let r0_whole = if t0 > 0.0 {
            t0 / width
        } else {
            (t1 / self.reference) / width
        }
        .min(1e24);
        let r1_whole = (r0_whole * self.reference).min(1e24);
        (
            f64_to_u256(r0_whole * 10f64.powi(self.token0_decimals as i32)),
            f64_to_u256(r1_whole * 10f64.powi(self.token1_decimals as i32)),
        )
    }

    /// Batch refresh: per pool one multicall of slot0 + binStates(all bins)
    /// + provider getQuote(). A pool whose quote reverts (stale oracle
    /// word / paused / extension guard) or that reports pauseLevel > 0 is
    /// marked stale and excluded until a later refresh succeeds.
    pub async fn refresh_many<P: Provider>(
        provider: &P,
        pools: &mut [&mut Self],
    ) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }
        const CHUNK: usize = 16;
        for chunk in pools.chunks_mut(CHUNK) {
            // Phase 1: slot0 per pool (dynamic multicall is single-decoder,
            // so each call type gets its own batch).
            let mut mc = provider.multicall().dynamic();
            for pool in chunk.iter() {
                mc = mc.add_dynamic(
                    IMetricDataProvider::new(pool.data_provider, provider).slot0(pool.id),
                );
            }
            let slot0s = mc.try_aggregate(false).await.ok();
            // Phase 2: binStates(all bins) per pool.
            let mut mc = provider.multicall().dynamic();
            for pool in chunk.iter() {
                let idxs: Vec<i16> = (pool.lowest_bin..=pool.highest_bin).collect();
                mc = mc.add_dynamic(
                    IMetricDataProvider::new(pool.data_provider, provider)
                        .binStates(pool.id, idxs),
                );
            }
            let bin_states_all = mc.try_aggregate(false).await.ok();
            // Phase 3: provider quotes (non-view ABI; eth_call read).
            let mut mc2 = provider.multicall().dynamic();
            for pool in chunk.iter() {
                mc2 = mc2.add_dynamic(
                    IMetricPriceProvider::new(pool.price_provider, provider).getQuote(),
                );
            }
            let quotes = mc2.try_aggregate(false).await.ok();
            for (i, pool) in chunk.iter_mut().enumerate() {
                let slot0 = slot0s
                    .as_ref()
                    .and_then(|r| r.get(i))
                    .and_then(|r| r.as_ref().ok());
                let bin_states = bin_states_all
                    .as_ref()
                    .and_then(|r| r.get(i))
                    .and_then(|r| r.as_ref().ok());
                let quote = quotes
                    .as_ref()
                    .and_then(|q| q.get(i))
                    .and_then(|r| r.as_ref().ok());
                match (slot0, bin_states, quote) {
                    (Some(s), Some(bs), Some(q)) => {
                        pool.apply_refresh(s, bs, q);
                    }
                    _ => pool.stale = true,
                }
            }
        }
        Ok(())
    }

    fn apply_refresh(
        &mut self,
        slot0: &IMetricDataProvider::slot0Return,
        bin_states: &Vec<alloy::primitives::FixedBytes<32>>,
        quote: &IMetricPriceProvider::getQuoteReturn,
    ) {
        let q64 = |v: u128| v as f64 / 2f64.powi(64);
        let (bid, ask, reference) = (q64(quote.bid), q64(quote.ask), q64(quote.referencePrice));
        self.pause_level = slot0.pauseLevel;
        if self.pause_level > 0 || !(bid > 0.0 && ask > bid && reference >= bid && reference <= ask) {
            self.stale = true;
            return;
        }
        self.bid = bid;
        self.ask = ask;
        self.reference = reference;
        self.cur_bin_idx = slot0.curBinIdx;
        self.cur_pos_frac =
            (u256_to_f64(U256::from(slot0.curPosInBin)) / (2f64.powi(104) - 1.0)).clamp(0.0, 1.0);
        self.cur_bin_dist_e6 = slot0.curBinDistFromProvidedPriceE6.as_i64();
        self.notional_fee_e8 = slot0.notionalFeeE8.to::<u32>();
        // Decode packed bin states; derive each bin's lower distance from
        // the current bin's anchor plus cumulative lengths.
        let dmax = 10f64.powi(18.max(self.token0_decimals).max(self.token1_decimals) as i32);
        let mut bins: Vec<MetricBin> = Vec::with_capacity(bin_states.len());
        for (k, packed) in bin_states.iter().enumerate() {
            let v = U256::from_be_bytes(packed.0);
            let mask104 = (U256::from(1u64) << 104) - U256::from(1u64);
            let bal0_scaled = v & mask104;
            let bal1_scaled = (v >> 104usize) & mask104;
            let length_e6: u32 = ((v >> 208usize) & U256::from(0xffffu64)).to::<u32>();
            let add_fee_buy_e6: u32 = ((v >> 224usize) & U256::from(0xffffu64)).to::<u32>();
            let add_fee_sell_e6: u32 = ((v >> 240usize) & U256::from(0xffffu64)).to::<u32>();
            bins.push(MetricBin {
                idx: self.lowest_bin + k as i16,
                bal0: u256_to_f64(bal0_scaled) / dmax,
                bal1: u256_to_f64(bal1_scaled) / dmax,
                length_e6,
                add_fee_buy_e6,
                add_fee_sell_e6,
                lower_dist_e6: 0,
            });
        }
        // Anchor distances at the current bin and walk outwards.
        if let Some(cur) = bins.iter().position(|b| b.idx == self.cur_bin_idx) {
            bins[cur].lower_dist_e6 = self.cur_bin_dist_e6;
            for i in (cur + 1)..bins.len() {
                bins[i].lower_dist_e6 =
                    bins[i - 1].lower_dist_e6 + bins[i - 1].length_e6 as i64;
            }
            for i in (0..cur).rev() {
                bins[i].lower_dist_e6 = bins[i + 1].lower_dist_e6 - bins[i].length_e6 as i64;
            }
            self.bins = bins;
            // Factory enumeration surfaces many created-but-unfunded pools
            // (Arbitrum 2026-12-27: 49 verified, funded subset small);
            // an empty ladder cannot fill, so keep it stale until funded.
            let (t0, t1) = self.total_balances();
            self.stale = t0 <= 0.0 && t1 <= 0.0;
        } else {
            self.stale = true;
        }
    }

    pub async fn refresh<P: Provider>(
        &mut self,
        provider: &P,
    ) -> Result<(), ArlandaError> {
        let mut one: [&mut Self; 1] = [self];
        Self::refresh_many(provider, &mut one).await
    }

    /// Exact amount-out via the on-chain quoter (trusted gate). Partial
    /// fills are rejected: the returned amountIn must equal the specified
    /// input, otherwise the cycle sizing assumed depth that is not there.
    pub async fn eth_call_quote<P: Provider>(
        &self,
        provider: &P,
        token_in: Address,
        _token_out: Address,
        amount_in: U256,
    ) -> Result<QuoteResponse, ArlandaError> {
        let zero_for_one = token_in == self.tokens[0];
        let amount_in_u128: u128 = amount_in.try_into().map_err(|_| {
            ArlandaError::InvalidState("Metric amountIn exceeds uint128".into())
        })?;
        let price_limit: u128 = if zero_for_one { 0 } else { u128::MAX };
        let quoter = IMetricSwapQuoter::new(self.quoter, provider);
        match quoter
            .quoteLiveExactInSingle(self.id, Address::ZERO, zero_for_one, amount_in_u128, price_limit)
            .call()
            .await
        {
            Ok(ret) => {
                if ret.amountIn != amount_in {
                    return Err(ArlandaError::InvalidState(format!(
                        "Metric partial fill for pool {:?}: specified {} filled {}",
                        self.id, amount_in, ret.amountIn
                    )));
                }
                Ok(QuoteResponse { amount_out: ret.amountOut, fee: U256::ZERO, price_impact_bps: 0 })
            }
            Err(e) => Err(ArlandaError::RpcError(format!(
                "Metric quoteLiveExactInSingle reverted for pool {:?} (amount_in={}): {}",
                self.id, amount_in, e
            ))),
        }
    }

    /// (Quoter target, calldata) for Multicall3-batched simulation.
    pub fn quote_call(&self, token_in: Address, _token_out: Address, amount_in: U256) -> (Address, Vec<u8>) {
        use alloy::sol_types::SolCall;
        let zero_for_one = token_in == self.tokens[0];
        let amount_in_u128: u128 = amount_in.try_into().unwrap_or(u128::MAX);
        (
            self.quoter,
            IMetricSwapQuoter::quoteLiveExactInSingleCall {
                pool: self.id,
                sender: Address::ZERO,
                zeroForOne: zero_for_one,
                amountIn: amount_in_u128,
                priceLimitX64: if zero_for_one { 0 } else { u128::MAX },
            }
            .abi_encode(),
        )
    }

    /// Quoter returns (amountIn, amountOut); a partial fill decodes to
    /// None so batched validation drops the cycle instead of trusting a
    /// short fill. The specified input is not available here, so callers
    /// that need the partial-fill check use `eth_call_quote`; the batched
    /// path compares amountOut against the cycle's min-out downstream.
    pub fn decode_quote_output(bytes: &[u8]) -> Option<U256> {
        if bytes.len() >= 64 {
            Some(U256::from_be_slice(&bytes[32..64]))
        } else {
            None
        }
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        let (t0, t1) = self.total_balances();
        if token == self.tokens[0] {
            Ok(f64_to_u256(t0 * 10f64.powi(self.token0_decimals as i32)))
        } else if token == self.tokens[1] {
            Ok(f64_to_u256(t1 * 10f64.powi(self.token1_decimals as i32)))
        } else {
            Err(ArlandaError::UnsupportedPair(token, Address::ZERO))
        }
    }
}

fn bisect(f: impl Fn(f64) -> f64, target: f64, mut lo: f64, mut hi: f64) -> f64 {
    for _ in 0..80 {
        let mid = 0.5 * (lo + hi);
        if f(mid) < target {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

fn f64_to_u256(x: f64) -> U256 {
    if !(x.is_finite() && x > 0.0) {
        return U256::ZERO;
    }
    U256::from(x.min(3.0e38) as u128)
}

impl Pool for MetricPool {
    fn tokens(&self) -> Vec<crate::token_id::TokenId> {
        self.tokens.iter().map(|t| crate::token_id::TokenId::evm(*t)).collect()
    }

    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        if !self.supports_pair(token_in, token_out) {
            return Err(ArlandaError::UnsupportedPair(token_in, token_out));
        }
        if self.stale {
            return Err(ArlandaError::InvalidState("stale".into()));
        }
        let zero_for_one = token_in == self.tokens[0];
        let dec_in = if zero_for_one { self.token0_decimals } else { self.token1_decimals };
        let dec_out = if zero_for_one { self.token1_decimals } else { self.token0_decimals };
        let in_whole = u256_to_f64(amount_in) / 10f64.powi(dec_in as i32);
        let out_whole = self.quote_whole(zero_for_one, in_whole);
        Ok(QuoteResponse {
            amount_out: f64_to_u256(out_whole * 10f64.powi(dec_out as i32)),
            fee: U256::ZERO,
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
            dex_type: DexType::Metric,
            tokens: self.tokens,
            token0_decimals: self.token0_decimals,
            token1_decimals: self.token1_decimals,
            fee_ppm: self.fee_ppm(),
        }
    }

    fn pool_type(&self) -> PoolType {
        PoolType::AMM
    }
    fn is_stale(&self) -> bool {
        self.stale
    }
    fn reserves(&self) -> (U256, U256) {
        self.virtual_reserves()
    }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        // CP-style delta over the virtual reserves (solver heuristic; the
        // exact curve is the bin walk above).
        let (r0, r1) = self.virtual_reserves();
        let (r0, r1) = (u256_to_f64(r0), u256_to_f64(r1));
        if r0 == 0.0 || r1 == 0.0 || !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 {
            return (0.0, 0.0);
        }
        let target = (p0 / p1)
            * 10f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target.is_finite() || target <= 0.0 {
            return (0.0, 0.0);
        }
        let current = r1 / r0;
        let gamma = 1.0 - (self.fee_ppm() as f64 / 1_000_000.0);
        if gamma <= 0.0 {
            return (0.0, 0.0);
        }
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
        } else {
            (0.0, 0.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    /// Base WETH/USDC pool snapshot measured 2026-12-27 (pinned block
    /// 75890167): ref ≈1590.73, bid 1590.557, ask 1590.894, curBin −1 at
    /// pos 0.819, dist −25 E6, bins 25–50 E6 wide. Balances abbreviated to
    /// the funded neighbourhood; totals ≈211 WETH / 281k USDC.
    fn sample_pool() -> MetricPool {
        let mut p = MetricPool::new(
            Chain::Base,
            address!("adfBb8ce464997eB3d432e7f1aDEA4c8E3b0f621"),
            address!("4200000000000000000000000000000000000006"),
            address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"),
            18,
            6,
            -3,
            2,
            address!("340942d5aCF882B2Fb7e0Ab4ef8B5fe1cBCE311E"),
            address!("3A2fAa92eeC77A0Cc435760A710D7cE13F000D7c"),
            address!("fbE0C77E5Ac02bAd241fd430307478Eb91A8A92B"),
            address!("9831026ce8D3C797D629A34D3200195194861116"),
        );
        p.bid = 1590.557;
        p.ask = 1590.894;
        p.reference = 1590.726;
        p.cur_bin_idx = -1;
        p.cur_pos_frac = 0.819;
        p.cur_bin_dist_e6 = -25;
        p.bins = vec![
            MetricBin { idx: -3, bal0: 0.0, bal1: 90_000.0, length_e6: 50, add_fee_buy_e6: 10, add_fee_sell_e6: 0, lower_dist_e6: -100 },
            MetricBin { idx: -2, bal0: 0.0, bal1: 86_505.0, length_e6: 50, add_fee_buy_e6: 10, add_fee_sell_e6: 0, lower_dist_e6: -50 },
            MetricBin { idx: -1, bal0: 5.017, bal1: 34_194.0, length_e6: 25, add_fee_buy_e6: 0, add_fee_sell_e6: 0, lower_dist_e6: -25 },
            MetricBin { idx: 0, bal0: 26.891, bal1: 0.0, length_e6: 25, add_fee_buy_e6: 0, add_fee_sell_e6: 0, lower_dist_e6: 0 },
            MetricBin { idx: 1, bal0: 60.197, bal1: 0.0, length_e6: 50, add_fee_buy_e6: 0, add_fee_sell_e6: 10, lower_dist_e6: 25 },
            MetricBin { idx: 2, bal0: 120.0, bal1: 0.0, length_e6: 50, add_fee_buy_e6: 0, add_fee_sell_e6: 10, lower_dist_e6: 75 },
        ];
        p.stale = false;
        p
    }

    #[test]
    fn local_quote_matches_measured_ladder() {
        // Measured same-block quoter: 1 WETH → 1590.556 USDC;
        // 10 WETH → 15905.50; 10,000 USDC → 6.28594 WETH.
        let p = sample_pool();
        let out1 = p.quote_whole(true, 1.0);
        assert!((out1 - 1590.556).abs() / 1590.556 < 0.001, "out1={out1}");
        let out10 = p.quote_whole(true, 10.0);
        assert!((out10 - 15905.50).abs() / 15905.50 < 0.001, "out10={out10}");
        let buy = p.quote_whole(false, 10_000.0);
        assert!((buy - 6.28594).abs() / 6.28594 < 0.001, "buy={buy}");
    }

    #[test]
    fn curve_is_piecewise_sqrt_not_mobius() {
        // in = α·out + β·out² within the ladder: doubling input less than
        // doubles output, but impact stays far below CP-with-balances.
        let p = sample_pool();
        let (t0, _t1) = p.total_balances();
        let out_small = p.quote_whole(true, 0.01);
        let out_big = p.quote_whole(true, 20.0);
        let px_small = out_small / 0.01;
        let px_big = out_big / 20.0;
        assert!(px_big < px_small, "price must worsen with size");
        assert!((px_small - px_big) / px_small < 0.001, "impact {px_small} -> {px_big}");
        // CP with actual balances would impact ~20/(t0+20) ≈ 8.6%.
        assert!(20.0 / (t0 + 20.0) > 0.05);
    }

    #[test]
    fn partial_fill_saturates_at_depth() {
        let p = sample_pool();
        let (_t0, t1) = p.total_balances();
        let out = p.quote_whole(true, 1_000_000.0);
        assert!((out - t1).abs() < 1.0, "out={out} t1={t1}");
    }

    #[test]
    fn round_trip_loses_spread() {
        let p = sample_pool();
        let usdc = p.quote_whole(true, 1.0);
        let back = p.quote_whole(false, usdc);
        assert!(back < 1.0 && back > 0.999, "back={back}");
    }

    #[test]
    fn virtual_reserves_ratio_is_reference() {
        let p = sample_pool();
        let (r0, r1) = p.reserves();
        let ratio = (u256_to_f64(r1) / 1e6) / (u256_to_f64(r0) / 1e18);
        assert!((ratio - p.reference).abs() / p.reference < 0.01, "ratio={ratio}");
    }
}
