//! Cycle calldata encoding + Flashbots submission — the reusable execution layer.
//!
//! Turns a solved [`RouteReport`](crate::RouteReport) into `ArbitrageRouter`
//! `multicall` calldata and submits it via Flashbots. Lifted out of the binary so
//! a continuously-running bot can `BackgroundRouteFinder` → encode → submit in a
//! loop without depending on `main.rs`.
//!
//! The per-pool execution metadata that the binary kept in process-global
//! `OnceLock`s (the Sushi/PancakeV3 router override, Balancer vault/poolId, Curve
//! coin indices, Sky leg kinds, V4 PoolKeys) lives here in an explicit
//! [`ExecContext`], rebuilt per route — globals don't fit a hot loop where the
//! pool set changes every generation.

use alloy::primitives::{Address, U256, Bytes, TxKind};
use alloy::rpc::types::{TransactionRequest, TransactionInput};
use alloy::sol;
use alloy::sol_types::{SolCall, SolValue};
use std::collections::HashMap;

use crate::pool::{AnyPool, DexType};
use crate::token_id::TokenId;
use crate::{Chain, RouteReport, TradeInstruction, constants};

/// Build the router CREATE bytecode for in-revm injection: the contract's
/// creation code with its single `address poolManager` constructor arg
/// abi-encoded (32-byte left-padded) appended. Deploying via `CREATE` runs the
/// constructor, so the immutable PoolManager is baked into the runtime code.
pub fn router_init_code(creation: &[u8], v4_pool_manager: Address) -> Vec<u8> {
    let mut code = creation.to_vec();
    code.extend_from_slice(&[0u8; 12]);
    code.extend_from_slice(v4_pool_manager.as_slice());
    code
}

/// Read the router creation bytecode from a Foundry artifact JSON (the
/// `bytecode.object` field) and build the CREATE bytecode for `chain`'s V4
/// PoolManager. `artifact_path` points at e.g.
/// `contracts/out/ArbitrageRouter.sol/ArbitrageRouter.json`.
pub fn router_init_code_from_artifact(artifact_path: &str, chain: Chain) -> Result<Vec<u8>, String> {
    let raw = std::fs::read_to_string(artifact_path)
        .map_err(|e| format!("read artifact {artifact_path}: {e}"))?;
    let v: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("parse artifact json: {e}"))?;
    let hex = v["bytecode"]["object"]
        .as_str()
        .ok_or("artifact missing bytecode.object")?;
    let creation = alloy::hex::decode(hex.trim_start_matches("0x"))
        .map_err(|e| format!("decode bytecode hex: {e}"))?;
    Ok(router_init_code(&creation, constants::uniswap_v4_pool_manager(chain)))
}

sol! {
    /// Multicall3-style interface; the contract wraps all calls in V4 flash accounting.
    #[sol(rpc)]
    interface IArbitrageRouter {
        struct Call3 { address target; bytes data; }
        function multicall(Call3[] calldata calls, address profitToken, uint256 minProfit)
            external payable returns (uint256 profit);
    }
    /// ABI-identical to v4-core PoolKey (Currency/IHooks encode as address).
    struct V4PoolKey {
        address currency0;
        address currency1;
        uint24 fee;
        int24 tickSpacing;
        address hooks;
    }
    /// ABI-identical to IPoolManager.SwapParams.
    struct V4SwapParams {
        bool zeroForOne;
        int256 amountSpecified;
        uint160 sqrtPriceLimitX96;
    }
}

// --- Leg sentinels (target address == low integer selects the router branch) ---
fn sentinel(n: u8) -> Address { let mut b = [0u8; 20]; b[19] = n; Address::new(b) }
fn take_sentinel() -> Address { sentinel(1) }
fn swap_v2_sentinel() -> Address { sentinel(2) }
fn swap_v3_sentinel() -> Address { sentinel(3) }
fn swap_v2_fixed_sentinel() -> Address { sentinel(4) }
fn swap_v3_fixed_sentinel() -> Address { sentinel(5) }
fn swap_balancer_sentinel() -> Address { sentinel(6) }
fn swap_curve_sentinel() -> Address { sentinel(7) }
fn swap_erc4626_sentinel() -> Address { sentinel(8) }
fn swap_wrap_sentinel() -> Address { sentinel(9) }
fn swap_v3_deadline_sentinel() -> Address { sentinel(10) }
fn swap_litepsm_sentinel() -> Address { sentinel(11) }
fn swap_daiusds_sentinel() -> Address { sentinel(12) }
fn swap_balancer_v3_sentinel() -> Address { sentinel(13) }
fn swap_curve_crypto_sentinel() -> Address { sentinel(14) }
fn swap_velo_v2_sentinel() -> Address { sentinel(15) }
fn swap_velo_v2_fixed_sentinel() -> Address { sentinel(16) }
fn swap_slipstream_sentinel() -> Address { sentinel(17) }
fn swap_slipstream_fixed_sentinel() -> Address { sentinel(18) }

/// V4 PoolKey components needed to encode a swap, keyed by the pool's synthetic id.
#[derive(Clone)]
pub struct V4Key {
    pub currency0: Address,
    pub currency1: Address,
    pub fee: u32,
    pub tick_spacing: i32,
    pub hooks: Address,
}

/// How a Sky-family synthetic leg is executed (Sky pools share id 0x0, so legs
/// are resolved by token pair, not pool id).
#[derive(Clone, Copy)]
pub enum SkyExec {
    Erc4626 { vault: Address, asset: Address, atomic: [bool; 2] },
    Wrap { wrapper: Address, underlying: Address, atomic: [bool; 2] },
    LitePsm { psm: Address, dai: Address, gem: Address },
    DaiUsds { converter: Address, dai: Address, usds: Address },
    Psm,
}

/// Per-pool execution metadata not captured by `pool_info`/`v4_keys`.
#[derive(Clone, Copy, Default)]
pub struct PoolExec {
    pub router: Option<Address>,
    pub balancer: Option<(Address, alloy::primitives::B256)>,
    pub balancer_v3: Option<(Address, Address)>,
    pub curve: Option<(Address, [u8; 2], bool)>,
}

fn sky_pair_key(a: Address, b: Address) -> (Address, Address) { if a <= b { (a, b) } else { (b, a) } }

pub fn build_v4_keys(pools: &[AnyPool]) -> HashMap<Address, V4Key> {
    let mut m = HashMap::new();
    for p in pools {
        if let AnyPool::UniswapV4(v4) = p {
            m.insert(v4.id, V4Key {
                currency0: v4.tokens[0],
                currency1: v4.tokens[1],
                fee: v4.pool_key_fee,
                tick_spacing: v4.tick_spacing,
                hooks: v4.hooks,
            });
        }
    }
    m
}

pub fn build_pool_exec(pools: &[AnyPool]) -> HashMap<Address, PoolExec> {
    let mut m = HashMap::new();
    for p in pools {
        match p {
            AnyPool::UniswapV2(u) => { m.insert(u.id, PoolExec { router: u.router, ..Default::default() }); }
            AnyPool::UniswapV3(u) => { m.insert(u.id, PoolExec { router: u.router, ..Default::default() }); }
            AnyPool::Balancer(b) => {
                let pe = if let Some(router) = b.v3_router {
                    PoolExec { balancer_v3: Some((router, b.id)), ..Default::default() }
                } else {
                    PoolExec { balancer: Some((b.vault, b.pool_id)), ..Default::default() }
                };
                m.insert(b.id, pe);
            }
            AnyPool::Curve(c) => { m.insert(c.id, PoolExec { curve: Some((c.tokens[0], c.coin_index, c.is_crypto)), ..Default::default() }); }
            _ => {}
        }
    }
    m
}

pub fn build_sky_exec(pools: &[AnyPool]) -> HashMap<(Address, Address), SkyExec> {
    use crate::pools::sky::RateKind;
    let mut m = HashMap::new();
    for p in pools {
        if let AnyPool::Sky(s) = p {
            let pair = sky_pair_key(s.tokens[0], s.tokens[1]);
            let ex = if s.rate.is_none() {
                if pair == sky_pair_key(constants::DAI_ADDRESS, constants::USDC_ADDRESS) {
                    SkyExec::LitePsm { psm: constants::LITEPSM_USDC, dai: constants::DAI_ADDRESS, gem: constants::USDC_ADDRESS }
                } else if pair == sky_pair_key(constants::USDS_ADDRESS, constants::DAI_ADDRESS) {
                    SkyExec::DaiUsds { converter: constants::DAIUSDS_CONVERTER, dai: constants::DAI_ADDRESS, usds: constants::USDS_ADDRESS }
                } else { SkyExec::Psm }
            } else {
                match s.rate_kind {
                    RateKind::ConvertToAssets => SkyExec::Erc4626 { vault: s.tokens[0], asset: s.tokens[1], atomic: [true, true] },
                    RateKind::OneArg(_) | RateKind::NoArg(_) => SkyExec::Wrap { wrapper: s.tokens[0], underlying: s.tokens[1], atomic: [true, true] },
                }
            };
            m.insert(pair, ex);
        }
        // Linear mint/redeem legs: kind selects the router sentinel;
        // RateOnly (rETH/cbETH) and AaveAToken have no sentinel yet and stay
        // detection-only. Atomic flags gate direction encoding (e.g. sUSDe
        // redeem cooldown).
        if let AnyPool::Linear(l) = p {
            use crate::pools::linear::LinearKind;
            let pair = sky_pair_key(l.tokens[0], l.tokens[1]);
            let ex = match l.kind {
                LinearKind::Erc4626 => SkyExec::Erc4626 { vault: l.tokens[0], asset: l.tokens[1], atomic: l.atomic },
                LinearKind::Wrap => SkyExec::Wrap { wrapper: l.tokens[0], underlying: l.tokens[1], atomic: l.atomic },
                LinearKind::LitePsm => SkyExec::LitePsm { psm: l.id, dai: l.tokens[0], gem: l.tokens[1] },
                LinearKind::DaiUsds => SkyExec::DaiUsds { converter: l.id, dai: l.tokens[1], usds: l.tokens[0] },
                LinearKind::RateOnly | LinearKind::AaveAToken { .. } => SkyExec::Psm,
            };
            m.insert(pair, ex);
        }
    }
    m
}

// --- Leaf encoders (pure; no context needed) ---
fn enc_balancer(balancer: Option<(Address, alloy::primitives::B256)>, token_in: Address, token_out: Address, amount_in: Option<U256>, deadline: u64) -> Option<IArbitrageRouter::Call3> {
    let (vault, pool_id) = balancer?;
    let data: Vec<u8> = (vault, pool_id, token_in, token_out, amount_in.unwrap_or(U256::ZERO), U256::from(deadline)).abi_encode_params();
    Some(IArbitrageRouter::Call3 { target: swap_balancer_sentinel(), data: data.into() })
}
fn enc_balancer_v3(rp: Option<(Address, Address)>, token_in: Address, token_out: Address, amount_in: Option<U256>, deadline: u64) -> Option<IArbitrageRouter::Call3> {
    let (router, pool) = rp?;
    let data: Vec<u8> = (router, pool, token_in, token_out, amount_in.unwrap_or(U256::ZERO), U256::from(deadline)).abi_encode_params();
    Some(IArbitrageRouter::Call3 { target: swap_balancer_v3_sentinel(), data: data.into() })
}
fn enc_litepsm(psm: Address, dai: Address, gem: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (psm, dai, gem, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_litepsm_sentinel(), data: data.into() }
}
fn enc_daiusds(converter: Address, dai: Address, usds: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (converter, dai, usds, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_daiusds_sentinel(), data: data.into() }
}
fn enc_curve(pool: Address, tok0: Address, idx: [u8; 2], is_crypto: bool, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let (i, j): (u64, u64) = if token_in == tok0 { (idx[0] as u64, idx[1] as u64) } else { (idx[1] as u64, idx[0] as u64) };
    let data: Vec<u8> = (pool, token_in, U256::from(i), U256::from(j), amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    let target = if is_crypto { swap_curve_crypto_sentinel() } else { swap_curve_sentinel() };
    IArbitrageRouter::Call3 { target, data: data.into() }
}
fn enc_erc4626(vault: Address, asset: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (vault, asset, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_erc4626_sentinel(), data: data.into() }
}
fn enc_wrap(wrapper: Address, underlying: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (wrapper, underlying, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_wrap_sentinel(), data: data.into() }
}
/// Velodrome/Aerodrome V2 (Solidly) leg. `amount_in = Some` → fixed-amount
/// variant (cycles with a V4 leg need explicit per-leg amounts); `None` →
/// credit-based (router swaps the full current balance). Calldata layout mirrors
/// the router's `_execVelodromeV2Swap` decode.
fn enc_velo_v2(
    router: Address,
    factory: Address,
    token_in: Address,
    token_out: Address,
    stable: bool,
    amount_in: Option<U256>,
    block_deadline: u64,
) -> IArbitrageRouter::Call3 {
    let (target, data) = match amount_in {
        Some(amt) => (
            swap_velo_v2_fixed_sentinel(),
            (router, token_in, token_out, stable, factory, amt, U256::from(block_deadline)).abi_encode_params(),
        ),
        None => (
            swap_velo_v2_sentinel(),
            (router, token_in, token_out, stable, factory, U256::from(block_deadline)).abi_encode_params(),
        ),
    };
    IArbitrageRouter::Call3 { target, data: data.into() }
}

/// Velodrome Slipstream (CL) leg — keyed by `tickSpacing` (not `fee`). `amount_in
/// = Some` → fixed variant, `None` → credit-based. Calldata mirrors the router's
/// `_execSlipstreamSwap` decode.
fn enc_slipstream(
    router: Address,
    token_in: Address,
    token_out: Address,
    tick_spacing: i32,
    amount_in: Option<U256>,
    block_deadline: u64,
) -> IArbitrageRouter::Call3 {
    use alloy::primitives::aliases::I24;
    let ts = I24::try_from(tick_spacing).unwrap_or(I24::ZERO);
    let (target, data) = match amount_in {
        Some(amt) => (
            swap_slipstream_fixed_sentinel(),
            (router, token_in, token_out, ts, amt, U256::from(block_deadline)).abi_encode_params(),
        ),
        None => (
            swap_slipstream_sentinel(),
            (router, token_in, token_out, ts, U256::from(block_deadline)).abi_encode_params(),
        ),
    };
    IArbitrageRouter::Call3 { target, data: data.into() }
}

fn enc_v4(key: &V4Key, token_in: Address, amount_in: U256, v4_pm: Address) -> IArbitrageRouter::Call3 {
    use alloy::primitives::aliases::{I24, U24, U160};
    use alloy::primitives::I256;
    let zero_for_one = token_in == key.currency0;
    let amount_specified = I256::try_from(amount_in).map(|v| -v).unwrap_or(I256::ZERO);
    let sqrt_limit: U160 = if zero_for_one {
        U160::from(4295128740u64)
    } else {
        "1461446703485210103287273052203988822378723970341".parse::<U160>().unwrap()
    };
    let pool_key = V4PoolKey {
        currency0: key.currency0,
        currency1: key.currency1,
        fee: U24::from(key.fee),
        tickSpacing: I24::try_from(key.tick_spacing).unwrap_or(I24::ZERO),
        hooks: key.hooks,
    };
    let params = V4SwapParams { zeroForOne: zero_for_one, amountSpecified: amount_specified, sqrtPriceLimitX96: sqrt_limit };
    let data: Vec<u8> = (pool_key, params, Bytes::new()).abi_encode_params();
    IArbitrageRouter::Call3 { target: v4_pm, data: data.into() }
}

fn cycle_starts_with_v4(cycle: &[TradeInstruction], pool_info: &HashMap<Address, (DexType, u32)>) -> bool {
    cycle.first()
        .and_then(|leg| pool_info.get(&leg.pool_id))
        .map(|(dex, _)| *dex == DexType::UniswapV4)
        .unwrap_or(false)
}

/// All the per-route execution metadata + chain routers needed to encode calldata.
/// Rebuild this from each fresh [`RouteReport`] (see [`ExecContext::from_report`]).
pub struct ExecContext {
    pub pool_exec: HashMap<Address, PoolExec>,
    pub sky_exec: HashMap<(Address, Address), SkyExec>,
    pub v4_keys: HashMap<Address, V4Key>,
    pub v3_router: Address,
    pub v4_pm: Address,
    /// Velodrome/Aerodrome V2 (Solidly) Router + PoolFactory (zero if unconfigured).
    pub velo_v2: Option<(Address, Address)>,
    /// Velodrome Slipstream (CL) SwapRouter (None if unconfigured).
    pub velo_cl: Option<Address>,
    /// Per-pool CL tickSpacing for Velodrome Slipstream legs (keyed by pool id).
    pub cl_tick_spacing: HashMap<Address, i32>,
}

impl ExecContext {
    /// Build the context from a solved route + the target chain (for the chain's
    /// V3 SwapRouter02 and V4 PoolManager addresses).
    pub fn from_report(report: &RouteReport, chain: Chain) -> Self {
        Self::from_pools(&report.pools, chain)
    }

    /// Build the context directly from a pool set + chain.
    pub fn from_pools(pools: &[AnyPool], chain: Chain) -> Self {
        Self {
            pool_exec: build_pool_exec(pools),
            sky_exec: build_sky_exec(pools),
            v4_keys: build_v4_keys(pools),
            v3_router: constants::uniswap_v3_router(chain),
            v4_pm: constants::uniswap_v4_pool_manager(chain),
            velo_v2: constants::velodrome_v2_router(chain),
            velo_cl: constants::velodrome_cl_router(chain),
            cl_tick_spacing: pools.iter().filter_map(|p| match p {
                AnyPool::VelodromeSlipstream(s) => Some((s.id, s.tick_spacing)),
                _ => None,
            }).collect(),
        }
    }

    fn pool_exec(&self, id: Address) -> PoolExec { self.pool_exec.get(&id).copied().unwrap_or_default() }
    fn sky_exec(&self, token_in: Address, token_out: Address) -> Option<SkyExec> {
        self.sky_exec.get(&sky_pair_key(token_in, token_out)).copied()
    }

    /// Encode a single arbitrage cycle into `multicall` calldata. The entry leg's
    /// token_in is TAKEn from V4 (unless the entry leg is itself a V4 swap, which
    /// self-bootstraps its input debt). When any leg is V4, every leg is encoded
    /// fixed-amount so the V4 settle reserve survives.
    pub fn encode_cycle_calldata(
        &self,
        cycle: &[TradeInstruction],
        pool_info: &HashMap<Address, (DexType, u32)>,
        block_deadline: u64,
        profit_token: TokenId,
        min_profit: U256,
    ) -> Vec<u8> {
        // EVM-only calldata path: recover the raw profit-token address. Fail closed
        // (empty no-op multicall) if a non-EVM token reaches here — the gross-profit
        // gate rejects an empty cycle, never an unwrap panic on the money path.
        let profit_token = match profit_token.as_evm() {
            Ok(a) => a,
            Err(e) => { tracing::error!("encode_cycle_calldata: non-EVM profit token: {e}"); return Vec::new(); }
        };
        let mut calls: Vec<IArbitrageRouter::Call3> = Vec::new();
        let has_v4 = cycle.iter().any(|leg| matches!(pool_info.get(&leg.pool_id), Some((DexType::UniswapV4, _))));

        if !cycle.is_empty() && !cycle_starts_with_v4(cycle, pool_info) {
            let first = &cycle[0];
            let Ok(first_token_in) = first.token_in.as_evm() else {
                tracing::error!("encode_cycle_calldata: non-EVM entry token");
                return Vec::new();
            };
            let take_data = (first_token_in, first.amount_in).abi_encode_params();
            calls.push(IArbitrageRouter::Call3 { target: take_sentinel(), data: take_data.into() });
        }

        for leg in cycle.iter() {
            // EVM-only consumer: recover leg token addresses; skip a non-EVM leg
            // (consistent with the missing-exec skip arms below — never on the EVM path).
            let (Ok(token_in), Ok(token_out)) = (leg.token_in.as_evm(), leg.token_out.as_evm()) else {
                tracing::error!("encode_cycle_calldata: non-EVM leg token — skipping leg");
                continue;
            };
            let (dex_type, fee_bps) = pool_info.get(&leg.pool_id).copied().unwrap_or((DexType::UniswapV2, 0));
            let exec = self.pool_exec(leg.pool_id);
            let v2_router = exec.router.unwrap_or(constants::UNISWAP_V2_ROUTER);
            let v3_swap_router = exec.router.unwrap_or(self.v3_router);

            match dex_type {
                DexType::UniswapV4 => match self.v4_keys.get(&leg.pool_id) {
                    Some(key) => calls.push(enc_v4(key, token_in, leg.amount_in, self.v4_pm)),
                    None => tracing::debug!("encode_cycle: V4 pool {:?} missing PoolKey", leg.pool_id),
                },
                DexType::UniswapV2 if has_v4 => {
                    let data: Vec<u8> = (v2_router, token_in, token_out, leg.amount_in, U256::from(block_deadline)).abi_encode_params();
                    calls.push(IArbitrageRouter::Call3 { target: swap_v2_fixed_sentinel(), data: data.into() });
                }
                DexType::UniswapV2 => {
                    let data: Vec<u8> = (v2_router, token_in, token_out, U256::from(block_deadline)).abi_encode_params();
                    calls.push(IArbitrageRouter::Call3 { target: swap_v2_sentinel(), data: data.into() });
                }
                DexType::UniswapV3 => {
                    let fee = alloy::primitives::Uint::<24, 1>::from(fee_bps);
                    if exec.router.is_some_and(constants::is_deadline_v3_router) {
                        let amt = if has_v4 { leg.amount_in } else { U256::ZERO };
                        let data: Vec<u8> = (v3_swap_router, token_in, token_out, fee, amt, U256::from(block_deadline)).abi_encode_params();
                        calls.push(IArbitrageRouter::Call3 { target: swap_v3_deadline_sentinel(), data: data.into() });
                    } else if has_v4 {
                        let data: Vec<u8> = (v3_swap_router, token_in, token_out, fee, leg.amount_in, U256::from(block_deadline)).abi_encode_params();
                        calls.push(IArbitrageRouter::Call3 { target: swap_v3_fixed_sentinel(), data: data.into() });
                    } else {
                        let data: Vec<u8> = (v3_swap_router, token_in, token_out, fee, U256::from(block_deadline)).abi_encode_params();
                        calls.push(IArbitrageRouter::Call3 { target: swap_v3_sentinel(), data: data.into() });
                    }
                }
                DexType::Balancer => {
                    let amt = if has_v4 { Some(leg.amount_in) } else { None };
                    let call = if exec.balancer_v3.is_some() {
                        enc_balancer_v3(exec.balancer_v3, token_in, token_out, amt, block_deadline)
                    } else {
                        enc_balancer(exec.balancer, token_in, token_out, amt, block_deadline)
                    };
                    match call { Some(c) => calls.push(c), None => tracing::debug!("encode_cycle: Balancer pool {:?} missing exec", leg.pool_id) }
                }
                DexType::Curve => {
                    let amt = if has_v4 { Some(leg.amount_in) } else { None };
                    match exec.curve {
                        Some((tok0, idx, crypto)) => calls.push(enc_curve(leg.pool_id, tok0, idx, crypto, token_in, amt)),
                        None => tracing::debug!("encode_cycle: Curve pool {:?} missing exec", leg.pool_id),
                    }
                }
                DexType::Sky | DexType::Linear => {
                    let amt = if has_v4 { Some(leg.amount_in) } else { None };
                    match self.sky_exec(token_in, token_out) {
                        Some(SkyExec::Erc4626 { vault, asset, atomic }) if atomic[usize::from(token_in != vault)] => calls.push(enc_erc4626(vault, asset, token_in, amt)),
                        Some(SkyExec::Wrap { wrapper, underlying, atomic }) if atomic[usize::from(token_in != wrapper)] => calls.push(enc_wrap(wrapper, underlying, token_in, amt)),
                        Some(SkyExec::LitePsm { psm, dai, gem }) => calls.push(enc_litepsm(psm, dai, gem, token_in, amt)),
                        Some(SkyExec::DaiUsds { converter, dai, usds }) => calls.push(enc_daiusds(converter, dai, usds, token_in, amt)),
                        _ => tracing::debug!("encode_cycle: Sky/Linear leg not executable (non-atomic or no sentinel)"),
                    }
                }
                // Velodrome/Aerodrome V2 (Solidly) — separate stable/volatile pool
                // variants give the `stable` flag. Routed via the Velodrome Router's
                // Route[]-based swap (NOT the Uniswap V2 path). Fixed amount when the
                // cycle has a V4 leg, else credit-based (full balance).
                DexType::VelodromeV2Volatile | DexType::VelodromeV2Stable => {
                    let stable = matches!(dex_type, DexType::VelodromeV2Stable);
                    match self.velo_v2 {
                        Some((router, factory)) => {
                            let amt = if has_v4 { Some(leg.amount_in) } else { None };
                            calls.push(enc_velo_v2(router, factory, token_in, token_out, stable, amt, block_deadline));
                        }
                        None => tracing::debug!("encode_cycle: Velodrome V2 router not configured for chain"),
                    }
                }
                // Velodrome Slipstream (CL) — keyed by tickSpacing (looked up per
                // pool), routed via the CL SwapRouter.
                DexType::VelodromeSlipstream => {
                    match (self.velo_cl, self.cl_tick_spacing.get(&leg.pool_id)) {
                        (Some(router), Some(&ts)) => {
                            let amt = if has_v4 { Some(leg.amount_in) } else { None };
                            calls.push(enc_slipstream(router, token_in, token_out, ts, amt, block_deadline));
                        }
                        _ => tracing::debug!("encode_cycle: Slipstream router/tickSpacing missing for {:?}", leg.pool_id),
                    }
                }
                _ => {
                    let swap_data: Vec<u8> = (token_in, token_out, leg.amount_in, leg.amount_out).abi_encode_params();
                    calls.push(IArbitrageRouter::Call3 { target: leg.pool_id, data: swap_data.into() });
                }
            }
        }

        IArbitrageRouter::multicallCall { calls, profitToken: profit_token, minProfit: min_profit }.abi_encode()
    }

    /// Merge several cycles into ONE `multicall`: a single TAKE of the summed
    /// entry-leg seed, then every leg fixed-amount. Returns `None` if no cycle
    /// starts with the profit token.
    pub fn encode_merged_cycles(
        &self,
        cycles: &[Vec<TradeInstruction>],
        pool_info: &HashMap<Address, (DexType, u32)>,
        block_deadline: u64,
        profit_token: TokenId,
        min_profit: U256,
    ) -> Option<Vec<u8>> {
        // EVM-only calldata path: recover the raw profit-token address, fail closed.
        let profit_token = profit_token.as_evm().ok()?;
        let cycles: Vec<&Vec<TradeInstruction>> = cycles.iter()
            .filter(|c| !c.is_empty() && c[0].token_in.as_evm().ok() == Some(profit_token))
            .collect();
        if cycles.is_empty() { return None; }

        let total_take: U256 = cycles.iter()
            .filter(|c| !cycle_starts_with_v4(c, pool_info))
            .map(|c| c[0].amount_in)
            .fold(U256::ZERO, |a, b| a.saturating_add(b));

        let mut calls: Vec<IArbitrageRouter::Call3> = Vec::new();
        if total_take > U256::ZERO {
            let take_data = (profit_token, total_take).abi_encode_params();
            calls.push(IArbitrageRouter::Call3 { target: take_sentinel(), data: take_data.into() });
        }

        for cycle in &cycles {
            for leg in cycle.iter() {
                // EVM-only consumer: recover leg token addresses, skip a non-EVM leg.
                let (Ok(token_in), Ok(token_out)) = (leg.token_in.as_evm(), leg.token_out.as_evm()) else {
                    tracing::error!("encode_merged: non-EVM leg token — skipping leg");
                    continue;
                };
                let (dex_type, fee_bps) = pool_info.get(&leg.pool_id).copied().unwrap_or((DexType::UniswapV2, 0));
                let exec = self.pool_exec(leg.pool_id);
                match dex_type {
                    DexType::UniswapV4 => match self.v4_keys.get(&leg.pool_id) {
                        Some(key) => calls.push(enc_v4(key, token_in, leg.amount_in, self.v4_pm)),
                        None => tracing::debug!("encode_merged: V4 pool {:?} missing PoolKey", leg.pool_id),
                    },
                    DexType::UniswapV2 => {
                        let data: Vec<u8> = (exec.router.unwrap_or(constants::UNISWAP_V2_ROUTER), token_in, token_out, leg.amount_in, U256::from(block_deadline)).abi_encode_params();
                        calls.push(IArbitrageRouter::Call3 { target: swap_v2_fixed_sentinel(), data: data.into() });
                    }
                    DexType::UniswapV3 => {
                        let fee = alloy::primitives::Uint::<24, 1>::from(fee_bps);
                        let data: Vec<u8> = (exec.router.unwrap_or(self.v3_router), token_in, token_out, fee, leg.amount_in, U256::from(block_deadline)).abi_encode_params();
                        calls.push(IArbitrageRouter::Call3 { target: swap_v3_fixed_sentinel(), data: data.into() });
                    }
                    DexType::Balancer => {
                        let call = if exec.balancer_v3.is_some() {
                            enc_balancer_v3(exec.balancer_v3, token_in, token_out, Some(leg.amount_in), block_deadline)
                        } else {
                            enc_balancer(exec.balancer, token_in, token_out, Some(leg.amount_in), block_deadline)
                        };
                        match call { Some(c) => calls.push(c), None => tracing::debug!("encode_merged: Balancer missing exec") }
                    }
                    DexType::Curve => if let Some((tok0, idx, crypto)) = exec.curve {
                        calls.push(enc_curve(leg.pool_id, tok0, idx, crypto, token_in, Some(leg.amount_in)));
                    },
                    DexType::Sky | DexType::Linear => match self.sky_exec(token_in, token_out) {
                        Some(SkyExec::Erc4626 { vault, asset, atomic }) if atomic[usize::from(token_in != vault)] => calls.push(enc_erc4626(vault, asset, token_in, Some(leg.amount_in))),
                        Some(SkyExec::Wrap { wrapper, underlying, atomic }) if atomic[usize::from(token_in != wrapper)] => calls.push(enc_wrap(wrapper, underlying, token_in, Some(leg.amount_in))),
                        Some(SkyExec::LitePsm { psm, dai, gem }) => calls.push(enc_litepsm(psm, dai, gem, token_in, Some(leg.amount_in))),
                        Some(SkyExec::DaiUsds { converter, dai, usds }) => calls.push(enc_daiusds(converter, dai, usds, token_in, Some(leg.amount_in))),
                        _ => tracing::debug!("encode_merged: Sky leg not executable"),
                    },
                    _ => tracing::debug!("encode_merged: unsupported dex for {:?}", leg.pool_id),
                }
            }
        }

        Some(IArbitrageRouter::multicallCall { calls, profitToken: profit_token, minProfit: min_profit }.abi_encode())
    }
}

/// Submit each validated cycle as a plain signed transaction to `rpc_url` (no
/// Flashbots). For fork / testnet validation where a Flashbots relay can't see
/// local state — on mainnet prefer [`submit_flashbots`] (public-mempool revert
/// risk otherwise). Sends one tx per cycle sequentially and logs each receipt.
pub async fn submit_direct(
    report: &RouteReport,
    ctx: &ExecContext,
    router: Address,
    private_key: &str,
    rpc_url: &str,
) -> Result<(), String> {
    use alloy::signers::local::PrivateKeySigner;
    use alloy::network::EthereumWallet;
    use alloy::providers::{Provider, ProviderBuilder};
    use reqwest::Url;

    let signer: PrivateKeySigner = private_key.parse().map_err(|e| format!("PRIVATE_KEY parse: {}", e))?;
    let signer_addr = signer.address();
    let wallet = EthereumWallet::from(signer);
    let url = Url::parse(rpc_url).map_err(|e| format!("invalid RPC_URL: {}", e))?;
    let provider = ProviderBuilder::new().wallet(wallet).connect_http(url);

    let latest = provider.get_block_by_number(alloy::eips::BlockNumberOrTag::Latest).await
        .map_err(|e| format!("get_block: {}", e))?.ok_or("no latest block")?;
    let deadline = latest.header.timestamp + 86_400;
    // GAS_LIMIT, if set, caps the tx gas; otherwise the per-cycle estimate ×1.5.
    let gas_cap_env: Option<u64> = std::env::var("GAS_LIMIT").ok().and_then(|s| s.parse().ok());
    let pool_info = &report.pool_info;

    // On-chain net-of-gas guard: the router's `minProfit` is the *actual* expected
    // gas cost (estimateGas × gas_price) + optional margin, so a cycle whose gross
    // profit can't cover gas reverts on-chain (`InsufficientProfit`) instead of
    // landing net-negative. Basing it on estimateGas — not the gas *limit* — keeps
    // the guard from rejecting genuinely profitable cycles. (profit token ≈ WETH.)
    let gas_price = provider.get_gas_price().await.unwrap_or(1_000_000_000);
    let margin: U256 = std::env::var("MIN_PROFIT_WEI").ok()
        .and_then(|s| s.parse::<u128>().ok()).map(U256::from).unwrap_or(U256::ZERO);

    tracing::info!("direct: submitting {} cycle(s) to {:?} (gas_price={} gwei)",
        report.instructions.len(), router, gas_price / 1_000_000_000);
    for (i, cycle) in report.instructions.iter().enumerate() {
        // Estimate gas on a permissive (minProfit=0) encoding to size both the gas
        // cap and the net-of-gas minProfit.
        let probe = ctx.encode_cycle_calldata(cycle, pool_info, deadline, report.profit_token, U256::ZERO);
        let probe_tx = TransactionRequest {
            // Nonzero caller: multicall refunds profit to msg.sender; an
            // eth_call/estimate from the zero address reverts on OZ-ERC20
            // wrapped natives (Arb Sepolia WETH) — Sepolia WETH9 masked it.
            from: Some(signer_addr),
            to: Some(TxKind::Call(router)),
            input: TransactionInput::new(probe.into()),
            ..Default::default()
        };
        let est_gas: u64 = provider.estimate_gas(probe_tx).await.unwrap_or(1_000_000);
        let gas_limit = gas_cap_env.unwrap_or_else(|| (est_gas.saturating_mul(3) / 2).max(300_000));
        let min_profit = U256::from((est_gas as u128).saturating_mul(gas_price)).saturating_add(margin);

        let data = ctx.encode_cycle_calldata(cycle, pool_info, deadline, report.profit_token, min_profit);
        let tx = TransactionRequest {
            from: Some(signer_addr),
            to: Some(TxKind::Call(router)),
            input: TransactionInput::new(data.into()),
            gas: Some(gas_limit),
            ..Default::default()
        };
        tracing::info!("cycle {}: est_gas={} minProfit={} wei", i, est_gas, min_profit);
        match provider.send_transaction(tx).await {
            Ok(pending) => match pending.get_receipt().await {
                Ok(r) => tracing::info!("cycle {}: tx {:?} status={} gas={}", i, r.transaction_hash, r.status(), r.gas_used),
                Err(e) => tracing::warn!("cycle {}: receipt: {}", i, e),
            },
            Err(e) => tracing::warn!("cycle {}: send: {}", i, e),
        }
    }
    Ok(())
}

/// Validate + size a candidate cycle with a SINGLE whole-cycle `eth_call` to the
/// router's `multicall` per probed size, reading the returned profit — instead of
/// quoting each leg separately. This collapses `legs` sequential round-trips per
/// size into one, and tests the real atomic execution path (V4 flash settle,
/// hooks, dynamic balances) rather than a per-leg approximation.
///
/// Returns `(best_in, best_out, sized_cycle)` for the most profitable size, or
/// `None` if no probed size returns a positive profit. Cycles containing a V4 leg
/// are fixed-amount (legs can't be resized via the TAKE seed alone), so they are
/// validated at the solver's size only; pure V2/V3/Curve/… cycles are dynamic, so
/// the whole cycle resizes from the TAKE seed and the size grid is swept.
pub async fn optimize_cycle_via_router<P: alloy::providers::Provider>(
    cycle: &[TradeInstruction],
    pool_info: &HashMap<Address, (DexType, u32)>,
    ctx: &ExecContext,
    router: Address,
    profit_token: TokenId,
    provider: &P,
) -> Option<(U256, U256, Vec<TradeInstruction>)> {
    if cycle.is_empty() || cycle[0].amount_in.is_zero() { return None; }
    let has_v4 = cycle.iter().any(|l| matches!(pool_info.get(&l.pool_id), Some((DexType::UniswapV4, _))));
    // Same fractional grid as the per-leg optimizer: seed/256 .. seed*2.
    const FACTORS: [(u64, u64); 13] = [
        (1, 256), (1, 128), (1, 64), (1, 32), (1, 16), (1, 8), (1, 4),
        (1, 2), (2, 3), (1, 1), (4, 3), (3, 2), (2, 1),
    ];
    let base = cycle[0].amount_in;
    let seeds: Vec<U256> = if has_v4 {
        vec![base]
    } else {
        FACTORS.iter()
            .map(|(n, d)| base.saturating_mul(U256::from(*n)) / U256::from(*d))
            .filter(|a| !a.is_zero())
            .collect()
    };
    const DEADLINE: u64 = 4_000_000_000; // far future — passes the router's deadline checks
    let mut best: Option<(U256, U256, Vec<TradeInstruction>)> = None;
    let mut best_profit = U256::ZERO;
    for seed in seeds {
        let mut sized = cycle.to_vec();
        sized[0].amount_in = seed;
        let calldata = ctx.encode_cycle_calldata(&sized, pool_info, DEADLINE, profit_token, U256::ZERO);
        let tx = TransactionRequest {
            // Nonzero caller: multicall refunds profit to msg.sender; an
            // eth_call from the zero address reverts on OZ-ERC20 wrapped
            // natives (Arb Sepolia WETH) — Sepolia WETH9 masked it.
            from: Some(router),
            to: Some(TxKind::Call(router)),
            input: TransactionInput::new(calldata.into()),
            gas: Some(12_000_000),
            ..Default::default()
        };
        // A revert at this size (unprofitable / minProfit unmet) -> skip it.
        let bytes = match provider.call(tx).await {
            Ok(b) => b,
            Err(e) => {
                if std::env::var("DEBUG_ROUTER").is_ok() {
                    tracing::warn!("router validation call reverted (seed={}): {e}", seed);
                }
                continue;
            }
        };
        let Ok(profit) = IArbitrageRouter::multicallCall::abi_decode_returns(&bytes) else { continue };
        if profit > U256::ZERO && (best.is_none() || profit > best_profit) {
            best_profit = profit;
            // Record the validated cycle output on the last leg: downstream
            // (E2E estimate/balance-delta assertion) reads
            // last.amount_out - first.amount_in as the estimated profit.
            // Without this every router-validated cycle looked zero-profit.
            if let Some(last) = sized.last_mut() {
                last.amount_out = seed.saturating_add(profit);
            }
            best = Some((seed, seed.saturating_add(profit), sized));
        }
    }
    best
}

/// POST a Flashbots JSON-RPC request with the `X-Flashbots-Signature` header
/// (EIP-191 sig of keccak256(body) by the identity key).
pub async fn flashbots_post(
    client: &reqwest::Client,
    relay: &str,
    signer: &alloy::signers::local::PrivateKeySigner,
    body: &str,
) -> Result<serde_json::Value, String> {
    use alloy::signers::Signer;
    let hash = alloy::primitives::keccak256(body.as_bytes());
    let msg = format!("0x{}", alloy::hex::encode(hash));
    let sig = signer.sign_message(msg.as_bytes()).await.map_err(|e| e.to_string())?;
    let header = format!("{:?}:0x{}", signer.address(), alloy::hex::encode(sig.as_bytes()));
    let resp = client.post(relay)
        .header("content-type", "application/json")
        .header("X-Flashbots-Signature", header)
        .body(body.to_string())
        .send().await.map_err(|e| e.to_string())?;
    let txt = resp.text().await.map_err(|e| e.to_string())?;
    serde_json::from_str(&txt).map_err(|e| format!("parse error ({}): {}", e, txt))
}

/// Encode every validated cycle and submit each as a Flashbots bundle (one tx per
/// cycle, all sharing the current nonce so only one can land — they are competing
/// alternatives). Each bundle is pre-simulated via `eth_callBundle`; reverting
/// cycles are filtered and never `eth_sendBundle`'d. Read RPC supplies nonce/fee/
/// block/chainid; the relay is hit only for sim + send.
pub async fn submit_flashbots(
    report: &RouteReport,
    ctx: &ExecContext,
    router: Address,
    private_key: &str,
    read_rpc_url: &str,
    relay_url: &str,
) -> Result<(), String> {
    use alloy::signers::local::PrivateKeySigner;
    use alloy::network::{EthereumWallet, NetworkTransactionBuilder};
    use alloy::providers::{Provider, ProviderBuilder};
    use alloy::eips::eip2718::Encodable2718;
    use reqwest::Url;

    let signer: PrivateKeySigner = private_key.parse().map_err(|e| format!("PRIVATE_KEY parse: {}", e))?;
    let from = signer.address();
    let wallet = EthereumWallet::from(signer.clone());

    let read_url = Url::parse(read_rpc_url).map_err(|e| format!("invalid RPC_URL: {}", e))?;
    let read_provider = ProviderBuilder::new().connect_http(read_url);

    let chain_id = read_provider.get_chain_id().await.map_err(|e| format!("get_chain_id: {}", e))?;
    let base_nonce = read_provider.get_transaction_count(from).await.map_err(|e| format!("get_nonce: {}", e))?;
    let latest = read_provider.get_block_by_number(alloy::eips::BlockNumberOrTag::Latest).await
        .map_err(|e| format!("get_block: {}", e))?.ok_or("no latest block")?;
    let base_fee = latest.header.base_fee_per_gas.unwrap_or(2_000_000_000) as u128;
    let prio: u128 = 1_500_000_000;
    let max_fee = base_fee * 2 + prio;
    let target_block = latest.header.number + 1;
    let deadline = latest.header.timestamp + 86_400;

    let client = reqwest::Client::new();
    let pool_info = &report.pool_info;
    let gas_cap_env: Option<u64> = std::env::var("GAS_LIMIT").ok().and_then(|s| s.parse().ok());
    let fb_blocks: u64 = std::env::var("FLASHBOTS_BLOCKS").ok().and_then(|s| s.parse().ok()).unwrap_or(6);

    // On-chain net-of-gas guard: minProfit = actual expected gas cost (estimateGas ×
    // max_fee_per_gas) + optional margin. A cycle that can't cover gas reverts in
    // `eth_callBundle`, so it's filtered and never `eth_sendBundle`'d — a
    // net-negative cycle costs nothing. Basing it on estimateGas (not the gas
    // *limit*) avoids rejecting genuinely profitable cycles. (profit token ≈ WETH.)
    let margin: U256 = std::env::var("MIN_PROFIT_WEI").ok()
        .and_then(|s| s.parse::<u128>().ok()).map(U256::from).unwrap_or(U256::ZERO);

    tracing::info!(
        "flashbots({}): {} cycles, target block {} (signer {:?}, max_fee={} gwei)",
        relay_url, report.instructions.len(), target_block, from, max_fee / 1_000_000_000
    );

    for (i, cycle) in report.instructions.iter().enumerate() {
        let probe = ctx.encode_cycle_calldata(cycle, pool_info, deadline, report.profit_token, U256::ZERO);
        let probe_tx = TransactionRequest {
            from: Some(from),
            to: Some(TxKind::Call(router)),
            input: TransactionInput::new(probe.into()),
            ..Default::default()
        };
        let est_gas: u64 = read_provider.estimate_gas(probe_tx).await.unwrap_or(1_000_000);
        let gas_limit = gas_cap_env.unwrap_or_else(|| (est_gas.saturating_mul(3) / 2).max(300_000));
        let min_profit = U256::from((est_gas as u128).saturating_mul(max_fee)).saturating_add(margin);
        tracing::info!("cycle {}: est_gas={} minProfit={} wei", i, est_gas, min_profit);

        let data = ctx.encode_cycle_calldata(cycle, pool_info, deadline, report.profit_token, min_profit);
        let tx = TransactionRequest {
            from: Some(from),
            to: Some(TxKind::Call(router)),
            input: TransactionInput::new(data.into()),
            gas: Some(gas_limit),
            nonce: Some(base_nonce),
            chain_id: Some(chain_id),
            max_fee_per_gas: Some(max_fee),
            max_priority_fee_per_gas: Some(prio),
            ..Default::default()
        };
        let envelope = match tx.build(&wallet).await {
            Ok(e) => e,
            Err(e) => { tracing::warn!("cycle {}: build/sign failed: {}", i, e); continue; }
        };
        let raw = format!("0x{}", alloy::hex::encode(envelope.encoded_2718()));
        let block_hex = format!("0x{:x}", target_block);

        let sim_body = serde_json::json!({
            "jsonrpc":"2.0","id":1,"method":"eth_callBundle",
            "params":[{"txs":[raw],"blockNumber":block_hex,"stateBlockNumber":"latest"}]
        }).to_string();
        let sim_ok = match flashbots_post(&client, relay_url, &signer, &sim_body).await {
            Ok(v) => {
                let res0 = v.get("result").and_then(|r| r.get("results")).and_then(|a| a.get(0)).cloned();
                match res0 {
                    Some(r) if r.get("error").is_some() || r.get("revert").is_some() => {
                        tracing::info!("cycle {}: sim REVERT -> filtered", i); false
                    }
                    Some(_) => { tracing::info!("cycle {}: sim OK", i); true }
                    None => { tracing::info!("cycle {}: sim no result", i); false }
                }
            }
            Err(e) => { tracing::warn!("cycle {}: eth_callBundle failed: {}", i, e); false }
        };
        if !sim_ok { continue; }

        let mut last = String::new();
        for b in target_block..target_block + fb_blocks {
            let send_body = serde_json::json!({
                "jsonrpc":"2.0","id":1,"method":"eth_sendBundle",
                "params":[{"txs":[raw],"blockNumber":format!("0x{:x}", b)}]
            }).to_string();
            match flashbots_post(&client, relay_url, &signer, &send_body).await {
                Ok(v) => last = v.get("result").map(|r| r.to_string()).unwrap_or_else(|| v.to_string()),
                Err(e) => tracing::warn!("cycle {}: eth_sendBundle(block {}) failed: {}", i, b, e),
            }
        }
        tracing::info!("cycle {}: sent bundle (nonce {}, blocks {}..{}) -> {}", i, base_nonce, target_block, target_block + fb_blocks - 1, last);
    }
    Ok(())
}
