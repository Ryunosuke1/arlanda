//! Liquidity Book (Trader Joe / LFJ V2.1+V2.2, Merchant Moe) — bin AMM.
//!
//! Each LBPair discretizes price into *bins*: bin `id` trades at the constant
//! price `(1 + binStep/10_000)^(id - 2^23)` (raw tokenY per raw tokenX), bins
//! below the active id hold only tokenY, bins above only tokenX, and the
//! active bin holds both. A swap consumes bins sequentially from the active
//! id outward, paying a dynamic fee (static base fee + volatility-driven
//! variable fee) on the input.
//!
//! Model split (mirrors Maverick/iZiSwap):
//! - **Cycle-finding / solver seed:** exact marginal price from the active
//!   bin id, exposed through virtual CP reserves whose ratio is that price
//!   and whose scale is the fetched bin window's depth (see `reserves()`).
//!   The offline `quote_swap` traverses the fetched bins at their constant
//!   prices with the current total fee applied flat — accurate inside the
//!   window except for variable-fee growth while crossing bins, and capped
//!   (never extrapolated) beyond it.
//! - **Trusted profit gate:** `eth_call_quote` calls the pair's own
//!   `getSwapOut(amountIn, swapForY)` — the exact multi-bin, dynamic-fee
//!   quote for *this* pair. (LBQuoter's `findBestPathFromAmountIn` is a
//!   multi-hop router quote across pairs/versions, so it cannot gate a
//!   single leg; it is carried on the pool for cross-checks only.)
//!
//! Orientation: `tokens[0]` = tokenX, `tokens[1]` = tokenY (factory order,
//! not address-sorted).

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;

use crate::engine::Chain;
use crate::errors::ArlandaError;
use crate::pool::{DexType, Pool, PoolMetadata, PoolType, QuoteResponse};

sol! {
    #[sol(rpc)]
    interface ILBPair {
        function getTokenX() external view returns (address);
        function getTokenY() external view returns (address);
        function getFactory() external view returns (address);
        function getActiveId() external view returns (uint24);
        function getBinStep() external view returns (uint16);
        function getReserves() external view returns (uint128 reserveX, uint128 reserveY);
        function getBin(uint24 id) external view returns (uint128 binReserveX, uint128 binReserveY);
        function getStaticFeeParameters() external view returns (
            uint16 baseFactor,
            uint16 filterPeriod,
            uint16 decayPeriod,
            uint16 reductionFactor,
            uint24 variableFeeControl,
            uint16 protocolShare,
            uint24 maxVolatilityAccumulator
        );
        function getVariableFeeParameters() external view returns (
            uint24 volatilityAccumulator,
            uint24 volatilityReference,
            uint24 idReference,
            uint40 timeOfLastUpdate
        );
        function getSwapOut(uint128 amountIn, bool swapForY)
            external view returns (uint128 amountInLeft, uint128 amountOut, uint128 fee);
    }
}

/// Bin id of price 1.0 (raw units): price(id) = (1 + binStep/1e4)^(id - 2^23).
pub const LB_ID_OFFSET: i64 = 1 << 23;

/// Default half-width of the bin window fetched on refresh. 16 bins each way
/// covers ±16·binStep bps of price travel (binStep 25 → ±4%); beyond the
/// window the offline quote caps instead of extrapolating. Override with
/// `LB_BIN_RADIUS`.
pub fn lb_bin_radius() -> u32 {
    std::env::var("LB_BIN_RADIUS")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&r| r > 0 && r <= 256)
        .unwrap_or(16)
}

/// Raw tokenY-per-tokenX price of bin `id` at `bin_step`.
pub fn lb_bin_price(bin_step: u16, id: u32) -> f64 {
    (1.0 + bin_step as f64 / 10_000.0).powf(id as f64 - LB_ID_OFFSET as f64)
}

/// Current total fee in ppm from the pair's fee parameters, mirroring
/// FeeHelper: baseFee = baseFactor·binStep·1e10 (1e18 scale),
/// variableFee = (volatilityAccumulator·binStep)²·variableFeeControl/100,
/// total capped at 10%.
///
/// The stored volatility accumulator decays lazily (only updated on swaps),
/// so reading it raw overstates the fee on idle pairs — measured on BSC
/// WBNB/USDT: stored accumulator implied 3687 ppm while `getSwapOut`
/// charged the 1500 ppm base fee. We therefore replay FeeHelper's decay:
/// past `decayPeriod` the volatility reference resets to 0, past
/// `filterPeriod` it scales by `reductionFactor/10_000`; the accumulator is
/// then `min(volRef + |idReference - activeId|·10_000, maxVolAcc)`.
/// `now_ts` is the latest block timestamp (0 = unknown, decay skipped).
#[allow(clippy::too_many_arguments)]
pub fn lb_fee_ppm(
    base_factor: u16,
    filter_period: u16,
    decay_period: u16,
    reduction_factor: u16,
    variable_fee_control: u32,
    max_volatility_accumulator: u32,
    volatility_accumulator: u32,
    volatility_reference: u32,
    id_reference: u32,
    time_of_last_update: u64,
    active_id: u32,
    bin_step: u16,
    now_ts: u64,
) -> u32 {
    let vol_ref = if now_ts == 0 || time_of_last_update == 0 {
        volatility_reference as u64
    } else {
        let dt = now_ts.saturating_sub(time_of_last_update);
        if dt >= decay_period as u64 {
            0
        } else if dt >= filter_period as u64 {
            volatility_accumulator as u64 * reduction_factor as u64 / 10_000
        } else {
            volatility_reference as u64
        }
    };
    let id_delta = (id_reference as i64 - active_id as i64).unsigned_abs();
    let vol_acc = (vol_ref + id_delta * 10_000)
        .min(max_volatility_accumulator as u64) as u128;
    let base = base_factor as u128 * bin_step as u128 * 10_000_000_000u128; // 1e18 scale
    let prod = vol_acc * bin_step as u128;
    let variable = if variable_fee_control == 0 {
        0
    } else {
        (prod * prod * variable_fee_control as u128 + 99) / 100
    };
    let total = (base + variable).min(100_000_000_000_000_000u128); // 10% cap
    (total / 1_000_000_000_000u128) as u32 // 1e18 -> ppm
}

/// One fetched bin (non-empty bins only are stored).
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct LbBin {
    pub id: u32,
    pub reserve_x: u128,
    pub reserve_y: u128,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LiquidityBookPool {
    pub chain: Chain,
    pub id: Address,
    /// `tokens[0]` = tokenX, `tokens[1]` = tokenY.
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub bin_step: u16,
    /// LBFactory that created this pair (V2.1 / V2.2 / Merchant Moe).
    pub factory: Address,
    /// LBQuoter for the factory's version (cross-checks; not the leg gate).
    pub quoter: Address,
    /// LBRouter for the factory's version (execution leg target, future use).
    pub router: Address,
    pub active_id: u32,
    /// Current total fee (base + variable) in ppm, refreshed on-chain.
    pub fee_ppm: u32,
    /// Total pair reserves (`getReserves`), all bins.
    pub reserve_x: U256,
    pub reserve_y: U256,
    /// Non-empty bins inside the fetched window, sorted by id ascending.
    pub bins: Vec<LbBin>,
    /// Value of the fetched window in whole tokenY units
    /// ((ΣreserveY + price·ΣreserveX) / 10^decY) — the tradeable depth near
    /// the active price, used by the engine's liquidity floor.
    pub window_value_y: f64,
    pub stale: bool,
}

impl LiquidityBookPool {
    #[allow(clippy::too_many_arguments)] // pool constructor needs all fields; a builder would add indirection without clarity gain
    pub fn new(
        chain: Chain,
        id: Address,
        token_x: Address,
        token_y: Address,
        token_x_decimals: u8,
        token_y_decimals: u8,
        bin_step: u16,
        factory: Address,
        quoter: Address,
        router: Address,
    ) -> Self {
        Self {
            chain,
            id,
            tokens: [token_x, token_y],
            token0_decimals: token_x_decimals,
            token1_decimals: token_y_decimals,
            bin_step,
            factory,
            quoter,
            router,
            active_id: LB_ID_OFFSET as u32,
            fee_ppm: 0,
            reserve_x: U256::ZERO,
            reserve_y: U256::ZERO,
            bins: Vec::new(),
            window_value_y: 0.0,
            stale: true,
        }
    }

    /// Active-bin raw price (tokenY per tokenX, raw units).
    pub fn active_price(&self) -> f64 {
        lb_bin_price(self.bin_step, self.active_id)
    }

    /// Window bin totals (raw f64).
    fn window_totals(&self) -> (f64, f64) {
        let mut wx = 0.0f64;
        let mut wy = 0.0f64;
        for b in &self.bins {
            wx += b.reserve_x as f64;
            wy += b.reserve_y as f64;
        }
        (wx, wy)
    }

    fn recompute_window_value(&mut self) {
        let (wx, wy) = self.window_totals();
        let price = self.active_price();
        self.window_value_y = if price.is_finite() && price > 0.0 {
            (wy + wx * price) / 10.0f64.powi(self.token1_decimals as i32)
        } else {
            0.0
        };
    }

    /// Batch refresh: phase 1 reads activeId/reserves/fee params for every
    /// pool (multicall), phase 2 reads each pool's bin window around its
    /// (fresh) active id. Tolerant: a pool whose reads fail is flagged stale
    /// and keeps its last state; never returns Err (mirrors Maverick).
    pub async fn refresh_many<P: Provider + Clone + 'static>(
        provider: &P,
        pools: &mut [&mut Self],
    ) -> Result<(), ArlandaError> {
        if pools.is_empty() {
            return Ok(());
        }
        // Latest block timestamp for volatility decay (one call; 0 = skip).
        let now_ts = provider
            .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
            .await
            .ok()
            .flatten()
            .map(|b| b.header.timestamp)
            .unwrap_or(0);
        // Phase 1: activeId/reserves/fee params. alloy's dynamic multicall
        // is homogeneous per decoder, so one multicall per function, joined.
        let mut phase1_ok = vec![false; pools.len()];
        let mut base = 0usize;
        for chunk in pools.chunks_mut(128) {
            let chunk_len = chunk.len();
            let mut mc_active = provider.multicall().dynamic();
            let mut mc_reserves = provider.multicall().dynamic();
            let mut mc_static = provider.multicall().dynamic();
            let mut mc_variable = provider.multicall().dynamic();
            for pool in chunk.iter() {
                let pair = ILBPair::new(pool.id, provider);
                mc_active = mc_active.add_dynamic(pair.getActiveId());
                mc_reserves = mc_reserves.add_dynamic(pair.getReserves());
                mc_static = mc_static.add_dynamic(pair.getStaticFeeParameters());
                mc_variable = mc_variable.add_dynamic(pair.getVariableFeeParameters());
            }
            let (r_active, r_reserves, r_static, r_variable) = futures::join!(
                mc_active.try_aggregate(false),
                mc_reserves.try_aggregate(false),
                mc_static.try_aggregate(false),
                mc_variable.try_aggregate(false),
            );
            match (r_active, r_reserves, r_static, r_variable) {
                (Ok(actives), Ok(reserves), Ok(statics), Ok(variables)) => {
                    for (i, pool) in chunk.iter_mut().enumerate() {
                        let active = actives.get(i).and_then(|r| r.as_ref().ok()).copied();
                        let reserve = reserves.get(i).and_then(|r| r.as_ref().ok());
                        let static_fee = statics.get(i).and_then(|r| r.as_ref().ok());
                        let variable_fee = variables.get(i).and_then(|r| r.as_ref().ok());
                        match (active, reserve, static_fee, variable_fee) {
                            (Some(a), Some(r), Some(sf), Some(v)) => {
                                pool.active_id = a.as_limbs()[0] as u32;
                                pool.reserve_x = U256::from(r.reserveX);
                                pool.reserve_y = U256::from(r.reserveY);
                                pool.fee_ppm = lb_fee_ppm(
                                    sf.baseFactor,
                                    sf.filterPeriod,
                                    sf.decayPeriod,
                                    sf.reductionFactor,
                                    sf.variableFeeControl.as_limbs()[0] as u32,
                                    sf.maxVolatilityAccumulator.as_limbs()[0] as u32,
                                    v.volatilityAccumulator.as_limbs()[0] as u32,
                                    v.volatilityReference.as_limbs()[0] as u32,
                                    v.idReference.as_limbs()[0] as u32,
                                    v.timeOfLastUpdate.as_limbs()[0],
                                    pool.active_id,
                                    pool.bin_step,
                                    now_ts,
                                );
                                phase1_ok[base + i] = true;
                                // stale cleared only after the bin window lands.
                            }
                            _ => pool.stale = true,
                        }
                    }
                }
                _ => {
                    for pool in chunk.iter_mut() {
                        pool.stale = true;
                    }
                    tracing::warn!("LiquidityBook refresh: phase-1 multicall failed");
                }
            }
            base += chunk_len;
        }
        // Phase 2: bin windows. Chunk by total getBin calls (<=1024/multicall).
        let radius = lb_bin_radius();
        let width = (2 * radius + 1) as usize;
        let pools_per_chunk = (1024 / width).max(1);
        let mut base = 0usize;
        for chunk in pools.chunks_mut(pools_per_chunk) {
            let chunk_len = chunk.len();
            let mut mc = provider.multicall().dynamic();
            for pool in chunk.iter() {
                let pair = ILBPair::new(pool.id, provider);
                for d in -(radius as i64)..=(radius as i64) {
                    let id = (pool.active_id as i64 + d).clamp(0, (1 << 24) - 1) as u32;
                    mc = mc.add_dynamic(pair.getBin(alloy::primitives::Uint::from(id)));
                }
            }
            match mc.try_aggregate(false).await {
                Ok(results) => {
                    for (i, pool) in chunk.iter_mut().enumerate() {
                        if !phase1_ok[base + i] {
                            // Phase 1 failed: active id may be stale, so a
                            // window fetched around it would be wrong. Keep
                            // last state, flagged stale.
                            pool.stale = true;
                            continue;
                        }
                        let mut bins = Vec::new();
                        let mut ok = true;
                        for (j, d) in (-(radius as i64)..=(radius as i64)).enumerate() {
                            match results.get(i * width + j).and_then(|r| r.as_ref().ok()) {
                                Some(b) => {
                                    if b.binReserveX > 0 || b.binReserveY > 0 {
                                        let id = (pool.active_id as i64 + d).clamp(0, (1 << 24) - 1) as u32;
                                        bins.push(LbBin { id, reserve_x: b.binReserveX, reserve_y: b.binReserveY });
                                    }
                                }
                                None => ok = false,
                            }
                        }
                        if ok {
                            pool.bins = bins;
                            pool.recompute_window_value();
                            pool.stale = false;
                        } else {
                            pool.stale = true;
                        }
                    }
                }
                Err(e) => {
                    for pool in chunk.iter_mut() {
                        pool.stale = true;
                    }
                    tracing::warn!("LiquidityBook refresh: bin-window multicall failed: {}", e);
                }
            }
            base += chunk_len;
        }
        Ok(())
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        let pair = ILBPair::new(self.id, provider);
        let now_ts = provider
            .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
            .await
            .ok()
            .flatten()
            .map(|b| b.header.timestamp)
            .unwrap_or(0);
        let active = pair.getActiveId().call().await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let reserves = pair.getReserves().call().await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let sf = pair.getStaticFeeParameters().call().await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let v = pair.getVariableFeeParameters().call().await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        self.active_id = active.as_limbs()[0] as u32;
        self.reserve_x = U256::from(reserves.reserveX);
        self.reserve_y = U256::from(reserves.reserveY);
        self.fee_ppm = lb_fee_ppm(
            sf.baseFactor,
            sf.filterPeriod,
            sf.decayPeriod,
            sf.reductionFactor,
            sf.variableFeeControl.as_limbs()[0] as u32,
            sf.maxVolatilityAccumulator.as_limbs()[0] as u32,
            v.volatilityAccumulator.as_limbs()[0] as u32,
            v.volatilityReference.as_limbs()[0] as u32,
            v.idReference.as_limbs()[0] as u32,
            v.timeOfLastUpdate.as_limbs()[0],
            self.active_id,
            self.bin_step,
            now_ts,
        );
        let radius = lb_bin_radius();
        let mut mc = provider.multicall().dynamic();
        for d in -(radius as i64)..=(radius as i64) {
            let id = (self.active_id as i64 + d).clamp(0, (1 << 24) - 1) as u32;
            mc = mc.add_dynamic(pair.getBin(alloy::primitives::Uint::from(id)));
        }
        let results = mc.try_aggregate(false).await
            .map_err(|e| ArlandaError::RpcError(e.to_string()))?;
        let mut bins = Vec::new();
        for (j, d) in (-(radius as i64)..=(radius as i64)).enumerate() {
            let b = results.get(j).and_then(|r| r.as_ref().ok())
                .ok_or_else(|| ArlandaError::RpcError("LiquidityBook refresh: getBin failed".into()))?;
            if b.binReserveX > 0 || b.binReserveY > 0 {
                let id = (self.active_id as i64 + d).clamp(0, (1 << 24) - 1) as u32;
                bins.push(LbBin { id, reserve_x: b.binReserveX, reserve_y: b.binReserveY });
            }
        }
        self.bins = bins;
        self.recompute_window_value();
        self.stale = false;
        Ok(())
    }

    pub async fn balance_of<P: Provider>(&self, _provider: &P, token: Address) -> Result<U256, ArlandaError> {
        if token == self.tokens[0] {
            Ok(self.reserve_x)
        } else if token == self.tokens[1] {
            Ok(self.reserve_y)
        } else {
            Err(ArlandaError::UnsupportedPair(token, Address::ZERO))
        }
    }

    /// Exact amount-out via the pair's `getSwapOut` (`eth_call`, view). A
    /// partial fill (`amountInLeft > 0` — input exceeds all bin liquidity on
    /// that side) is reported as insufficient liquidity rather than a
    /// silently-capped quote.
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
        let amount_in_u128 = u128::try_from(amount_in)
            .map_err(|_| ArlandaError::InsufficientLiquidity)?;
        let swap_for_y = token_in == self.tokens[0];
        let quote = ILBPair::new(self.id, provider)
            .getSwapOut(amount_in_u128, swap_for_y)
            .call()
            .await
            .map_err(|e| ArlandaError::RpcError(format!(
                "LB getSwapOut reverted for pair {:?} ({:?} in, amount_in={}): {}",
                self.id, token_in, amount_in, e
            )))?;
        if quote.amountInLeft != 0 {
            return Err(ArlandaError::InsufficientLiquidity);
        }
        Ok(QuoteResponse {
            amount_out: U256::from(quote.amountOut),
            fee: U256::from(quote.fee),
            price_impact_bps: 0,
        })
    }

    /// (Pair target, calldata) for Multicall3-batched simulation.
    /// `getSwapOut` returns `(amountInLeft, amountOut, fee)` → `amountOut`
    /// is the 2nd word. A partial fill decodes to its capped amountOut,
    /// which only ever *under*-states the full-input output (fail-safe for
    /// the profit gate; the sequential `eth_call_quote` rejects partials).
    pub fn quote_call(&self, token_in: Address, _token_out: Address, amount_in: U256) -> (Address, Vec<u8>) {
        use alloy::sol_types::SolCall;
        let amount = u128::try_from(amount_in).unwrap_or(u128::MAX);
        (self.id, ILBPair::getSwapOutCall {
            amountIn: amount,
            swapForY: token_in == self.tokens[0],
        }.abi_encode())
    }

    /// `amountOut` is the 2nd ABI word of `(amountInLeft, amountOut, fee)`.
    pub fn decode_quote_output(bytes: &[u8]) -> Option<U256> {
        if bytes.len() >= 64 {
            Some(U256::from_be_slice(&bytes[32..64]))
        } else {
            None
        }
    }

    /// Offline bin-traversal quote (f64). Fee applied flat at the current
    /// total fee; output capped at the fetched window's liquidity.
    fn traverse_quote(&self, swap_for_y: bool, amount_in: U256) -> (f64, f64) {
        let amount_in_f = crate::pool::u256_to_f64(amount_in);
        let fee_rate = (self.fee_ppm as f64 / 1_000_000.0).clamp(0.0, 0.999_999);
        let fee = amount_in_f * fee_rate;
        let mut remaining = amount_in_f - fee;
        let mut amount_out = 0.0f64;
        // Selling X consumes Y from the active bin downward; selling Y
        // consumes X from the active bin upward.
        let ordered: Vec<&LbBin> = if swap_for_y {
            self.bins.iter().filter(|b| b.id <= self.active_id).rev().collect()
        } else {
            self.bins.iter().filter(|b| b.id >= self.active_id).collect()
        };
        for bin in ordered {
            if remaining <= 0.0 {
                break;
            }
            let price = lb_bin_price(self.bin_step, bin.id);
            if !price.is_finite() || price <= 0.0 {
                break;
            }
            if swap_for_y {
                let max_out = bin.reserve_y as f64;
                if max_out <= 0.0 {
                    continue;
                }
                let max_in = max_out / price;
                let take = remaining.min(max_in);
                amount_out += take * price;
                remaining -= take;
            } else {
                let max_out = bin.reserve_x as f64;
                if max_out <= 0.0 {
                    continue;
                }
                let max_in = max_out * price;
                let take = remaining.min(max_in);
                amount_out += take / price;
                remaining -= take;
            }
        }
        (amount_out, fee)
    }
}

fn f64_to_u256(v: f64) -> U256 {
    if v.is_finite() && v > 0.0 {
        U256::from(v.min(u128::MAX as f64) as u128)
    } else {
        U256::ZERO
    }
}

impl Pool for LiquidityBookPool {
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
        if amount_in.is_zero() {
            return Ok(QuoteResponse { amount_out: U256::ZERO, fee: U256::ZERO, price_impact_bps: 0 });
        }
        let (amount_out, fee) = self.traverse_quote(token_in == self.tokens[0], amount_in);
        Ok(QuoteResponse {
            amount_out: f64_to_u256(amount_out),
            fee: f64_to_u256(fee),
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

    /// Virtual CP reserves: ratio = active-bin marginal price (exact spot
    /// for topology), scale = geometric mean of the window's bin totals, so
    /// CP curvature approximates the window's tradeable depth. Zero when the
    /// window is one-sided/empty (topology then drops the pool).
    fn reserves(&self) -> (U256, U256) {
        let (wx, wy) = self.window_totals();
        let price = self.active_price();
        if wx <= 0.0 || wy <= 0.0 || !price.is_finite() || price <= 0.0 {
            return (U256::ZERO, U256::ZERO);
        }
        let geom = (wx * wy).sqrt();
        (f64_to_u256(geom / price.sqrt()), f64_to_u256(geom * price.sqrt()))
    }

    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        // CP closed form over the virtual reserves (same as Maverick): the
        // exact bin traversal is available via quote_swap/eth_call_quote;
        // this is only the solver's sizing seed.
        let (r0u, r1u) = self.reserves();
        let r0 = crate::pool::u256_to_f64(r0u);
        let r1 = crate::pool::u256_to_f64(r1u);
        if r0 == 0.0 || r1 == 0.0 || !p0.is_finite() || !p1.is_finite() || p1 <= 0.0 {
            return (0.0, 0.0);
        }
        let target = (p0 / p1) * 10.0f64.powi(self.token1_decimals as i32 - self.token0_decimals as i32);
        if !target.is_finite() || target <= 0.0 {
            return (0.0, 0.0);
        }
        let current = r1 / r0;
        let gamma = 1.0 - (self.fee_ppm as f64 / 1_000_000.0);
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

    fn sample_pool() -> LiquidityBookPool {
        // X/Y both 18 dec, binStep 100 (1% bins), active id at price 1.0.
        let mut p = LiquidityBookPool::new(
            Chain::Avalanche,
            Address::ZERO,
            address!("0000000000000000000000000000000000000001"),
            address!("0000000000000000000000000000000000000002"),
            18, 18, 100,
            Address::ZERO, Address::ZERO, Address::ZERO,
        );
        p.active_id = LB_ID_OFFSET as u32;
        p.fee_ppm = 1000; // 0.1%
        // Below-active bins hold Y, above hold X, active holds both.
        p.bins = vec![
            LbBin { id: p.active_id - 2, reserve_x: 0, reserve_y: 1_000_000 },
            LbBin { id: p.active_id - 1, reserve_x: 0, reserve_y: 1_000_000 },
            LbBin { id: p.active_id, reserve_x: 1_000_000, reserve_y: 1_000_000 },
            LbBin { id: p.active_id + 1, reserve_x: 1_000_000, reserve_y: 0 },
            LbBin { id: p.active_id + 2, reserve_x: 1_000_000, reserve_y: 0 },
        ];
        p.recompute_window_value();
        p.stale = false;
        p
    }

    #[test]
    fn bin_price_at_offset_is_one_and_steps() {
        assert_eq!(lb_bin_price(100, LB_ID_OFFSET as u32), 1.0);
        assert!((lb_bin_price(100, LB_ID_OFFSET as u32 + 1) - 1.01).abs() < 1e-12);
        assert!((lb_bin_price(25, LB_ID_OFFSET as u32 - 4) - 1.0025f64.powi(-4)).abs() < 1e-12);
    }

    #[test]
    fn fee_ppm_matches_feehelper_math() {
        // binStep 100, baseFactor 8000 -> base 0.8% = 8000 ppm (measured
        // on-chain preset, Avalanche WAVAX/USDC binStep-100 pair).
        // No volatility, idReference == activeId.
        assert_eq!(
            lb_fee_ppm(8000, 300, 1200, 5000, 7500, 150_000, 0, 0, 100, 0, 100, 100, 0),
            8000
        );
        // Volatility reference at the preset max adds
        // (150000*100)^2*7500/100 = 1.6875%.
        assert_eq!(
            lb_fee_ppm(8000, 300, 1200, 5000, 7500, 150_000, 150_000, 150_000, 100, 0, 100, 100, 0),
            8000 + 16_875
        );
        // Idle pair past decayPeriod: reference resets, fee = base only
        // (BSC WBNB/USDT measurement: stored accumulator implied 3687 ppm,
        // getSwapOut charged the 1500 ppm base).
        assert_eq!(
            lb_fee_ppm(10_000, 30, 600, 5000, 30_000, 350_000, 180_000, 0, 100, 1_000, 100, 15, 1_000 + 601),
            1500
        );
        // Cap at 10%.
        assert_eq!(
            lb_fee_ppm(65_535, 0, 0, 0, u32::MAX / 2, 16_777_215, 16_777_215, 16_777_215, 0, 0, 0, 10_000, 0),
            100_000
        );
    }

    #[test]
    fn active_bin_quote_is_constant_sum_net_of_fee() {
        let p = sample_pool();
        let q = p.quote_swap(p.tokens[0], p.tokens[1], U256::from(100_000u64)).unwrap();
        // 100_000 * (1 - 0.001) at price 1.0.
        assert_eq!(q.amount_out, U256::from(99_900u64));
        assert_eq!(q.fee, U256::from(100u64));
    }

    #[test]
    fn traversal_crosses_bins_at_stepped_prices() {
        let p = sample_pool();
        // Sell 2.5M X: net 2_497_500 after fee. Active bin absorbs 1M at
        // 1.0, id-1 absorbs 1M/0.990099... in for 1M out, remainder into id-2.
        let q = p.quote_swap(p.tokens[0], p.tokens[1], U256::from(2_500_000u64)).unwrap();
        let net = 2_497_500.0f64;
        let p_m1 = 1.01f64.powi(-1);
        let p_m2 = 1.01f64.powi(-2);
        let expected = 1_000_000.0 + 1_000_000.0 + (net - 1_000_000.0 - 1_000_000.0 / p_m1) * p_m2;
        assert_eq!(q.amount_out, U256::from(expected as u128));
        // Worse than active-price extrapolation, better than worst bin.
        assert!(q.amount_out < U256::from(2_497_500u64));
    }

    #[test]
    fn traversal_caps_at_window_liquidity() {
        let p = sample_pool();
        let q = p.quote_swap(p.tokens[0], p.tokens[1], U256::from(100_000_000u64)).unwrap();
        assert_eq!(q.amount_out, U256::from(3_000_000u64)); // all Y in window
        let q2 = p.quote_swap(p.tokens[1], p.tokens[0], U256::from(100_000_000u64)).unwrap();
        assert_eq!(q2.amount_out, U256::from(3_000_000u64)); // all X in window
    }

    #[test]
    fn virtual_reserves_ratio_is_active_price() {
        let mut p = sample_pool();
        p.active_id += 3; // price 1.01^3; bins unchanged (window totals same)
        let (r0, r1) = p.reserves();
        let ratio = crate::pool::u256_to_f64(r1) / crate::pool::u256_to_f64(r0);
        assert!((ratio / 1.01f64.powi(3) - 1.0).abs() < 1e-5); // u128 truncation on small reserves
    }

    #[test]
    fn one_sided_window_has_zero_reserves() {
        let mut p = sample_pool();
        p.bins.retain(|b| b.reserve_y == 0);
        assert_eq!(p.reserves(), (U256::ZERO, U256::ZERO));
    }

    #[test]
    fn decode_quote_reads_second_word() {
        let mut bytes = vec![0u8; 96];
        bytes[63] = 0x2a;
        assert_eq!(LiquidityBookPool::decode_quote_output(&bytes), Some(U256::from(42)));
        assert_eq!(LiquidityBookPool::decode_quote_output(&[0u8; 40]), None);
    }

    #[test]
    fn stale_and_foreign_pair_rejected() {
        let mut p = sample_pool();
        p.stale = true;
        assert!(p.quote_swap(p.tokens[0], p.tokens[1], U256::from(1u8)).is_err());
        let p = sample_pool();
        assert!(p.quote_swap(address!("0000000000000000000000000000000000000003"), p.tokens[1], U256::from(1u8)).is_err());
    }
}
