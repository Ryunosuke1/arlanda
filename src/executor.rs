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
    /// ABI-identical to PancakeSwap Infinity `PoolKey` (infinity-core
    /// src/types/PoolKey.sol): hooks third, poolManager fourth, tickSpacing
    /// packed inside `parameters`.
    struct InfinityPoolKey {
        address currency0;
        address currency1;
        address hooks;
        address poolManager;
        uint24 fee;
        bytes32 parameters;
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
/// Liquidity Book (LFJ V2.1/V2.2, Merchant Moe) — one sentinel, amountIn
/// 0 = dynamic (mirrors Balancer/Curve). Contract side:
/// `contracts/src/LiquidityBookLeg.sol` (proposal; deployed routers have no
/// LB branch yet). NOTE: sentinel 19 is the final assignment (Fluid 20,
/// Infinity 21, Aave 22, Rocket 23 follow) — keep in sync with the contract.
fn swap_liquidity_book_sentinel() -> Address { sentinel(19) }
/// Fluid DEX T1 leg (pool `swapIn`). One sentinel: amountIn == 0 → dynamic.
pub fn swap_fluid_sentinel() -> Address { sentinel(20) }
/// PancakeSwap Infinity CL leg (Vault lock + CLPoolManager.swap).
/// One sentinel: amountIn == 0 → dynamic.
pub fn swap_infinity_sentinel() -> Address { sentinel(21) }
/// Aave V3 supply/withdraw. Requires the updated ArbitrageRouter
/// (contracts/src/ArbitrageRouter.sol proposal); older deployments fall
/// through to `_execExternal` on address(22) and revert — whole-cycle
/// eth_call validation filters such cycles, never a silent mis-execution.
fn swap_aave_sentinel() -> Address { sentinel(22) }
/// Rocket Pool rETH mint (WETH→ETH→deposit pool) / burn (rETH→ETH→WETH).
fn swap_rocket_reth_sentinel() -> Address { sentinel(23) }
/// Original Solidly / Ramses-lineage swap (Shadow, Etherex, Equalizer,
/// Equilibre): Route `{from,to,stable}` WITHOUT factory — a different
/// swapExactTokensForTokens selector than Velodrome's. One sentinel,
/// amountIn == 0 -> dynamic. Added 2026-12-16 (Batch 3 L3 wiring).
fn swap_solidly_sentinel() -> Address { sentinel(24) }
/// Camelot-style V2 swap (HyperSwap on HyperEVM): router has no stock
/// swapExactTokensForTokens, only the SupportingFeeOnTransfer form with a
/// referrer arg. One sentinel, amountIn == 0 -> dynamic.
fn swap_camelot_v2_sentinel() -> Address { sentinel(25) }
/// Algebra CL swap (QuickSwap V3 / Camelot V3 / KittenSwap / nest): the
/// venue SwapRouter's exactInputSingle carries no fee/tickSpacing pool
/// key; Integral-with-deployer venues (KittenSwap) insert a deployer
/// address. One sentinel, amountIn == 0 -> dynamic. Data:
/// (router, tokenIn, tokenOut, deployer, hasDeployer, amountIn, deadline).
/// Dragon Kind 15 carries the same payload bytes.
pub fn swap_algebra_sentinel() -> Address { sentinel(26) }
/// Spark PSM3 swapExactIn among USDS/sUSDS/USDC (Base/Arbitrum). Data:
/// (psm, tokenIn, tokenOut, amountIn); amountIn == 0 -> dynamic. Dragon
/// Kind 16 carries the same payload. Added 2026-12-27 (stablecoin legs);
/// deployed routers predating it revert on address(27) — validation
/// filters, redeploy required before live PSM3 legs.
pub fn swap_psm3_sentinel() -> Address { sentinel(27) }
/// Compound III Comet supply/withdraw of the base asset. Data:
/// (comet, baseToken, tokenIn, amountIn); amountIn == 0 -> dynamic.
/// tokenIn == baseToken -> supply; tokenIn == comet -> withdraw.
/// Dragon Kind 17 carries the same payload.
pub fn swap_comet_sentinel() -> Address { sentinel(28) }
/// LST primary mint (stETH submit / frxETHMinter submit), mint only.
/// Data: (lst, weth, minter, tokenIn, amountIn); amountIn == 0 ->
/// dynamic. minter == ZERO -> lst.submit(address); else minter.submit().
/// Dragon Kind 18 carries the same payload.
pub fn swap_lst_mint_sentinel() -> Address { sentinel(29) }
/// Metric propAMM swap: the SimpleRouter's exactInputSingle with the pool
/// address + zeroForOne (no fee key; amountOutMinimum 0 — the whole-cycle
/// profit guard is the protection, as with Fluid/Algebra). One sentinel,
/// amountIn == 0 -> dynamic. Data: (simpleRouter, pool, tokenIn,
/// tokenOut, zeroForOne, amountIn, deadline). Dragon Kind 19 carries the
/// same payload bytes.
pub fn swap_metric_sentinel() -> Address { sentinel(30) }
/// Wrapped-native wrap/unwrap (WETH9 deposit/withdraw). Data:
/// (wrapped, tokenIn, amountIn); tokenIn == address(0) -> wrap
/// (deposit{value}), tokenIn == wrapped -> unwrap. amountIn == 0 ->
/// dynamic (full balance of tokenIn; native balance for wrap). Dragon
/// Kind 20 carries the same payload. Added 2026-12-28 (wrapped legs);
/// deployed routers predating it revert on address(30) — validation
/// filters, redeploy required before live wrapped-native legs.
pub fn swap_wrapped_native_sentinel() -> Address { sentinel(31) }
/// LST/LRT primary stake at a non-par rate (mETH stake / rsETH
/// depositETH), mint only. Data: (lst, weth, staking, mode, tokenIn,
/// amountIn); mode 0 = Mantle stake{value}(0), 1 = Kelp
/// depositETH{value}(0, ""). amountIn == 0 -> dynamic. Dragon Kind 21
/// carries the same payload.
pub fn swap_lst_stake_sentinel() -> Address { sentinel(32) }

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
    /// Aave V3: token_in == underlying → supply, token_in == aToken → withdraw.
    Aave { pool: Address, atoken: Address, underlying: Address, atomic: [bool; 2] },
    /// Rocket Pool rETH: token_in == weth → mint, token_in == reth → burn.
    RocketReth { reth: Address, weth: Address, deposit_pool: Address, atomic: [bool; 2] },
    /// Spark PSM3 pair swap (token_out is the pair's other asset).
    Psm3 { psm: Address, token0: Address, token1: Address, atomic: [bool; 2] },
    /// Compound III Comet: token_in == base → supply, == comet → withdraw.
    Comet { comet: Address, base: Address, atomic: [bool; 2] },
    /// LST primary mint: token_in == weth → mint (only atomic direction).
    LstMint { lst: Address, weth: Address, minter: Address, atomic: [bool; 2] },
    /// Wrapped-native: token_in == address(0) → wrap, == wrapped → unwrap.
    WrappedNative { wrapped: Address, atomic: [bool; 2] },
    /// LST/LRT primary stake: token_in == weth → mint (only atomic dir).
    LstStake { lst: Address, weth: Address, staking: Address, mode: u8, atomic: [bool; 2] },
    /// Detection-only (cbETH RateOnly / unhandled PSM): never encoded.
    Psm,
}

/// Liquidity Book execution metadata: the LBRouter for the pair's factory
/// version, the pair's bin step, and the LBRouter `Version` enum value the
/// swap path must carry (V2_1 = 2, V2_2 = 3; Merchant Moe's router is the
/// V2.2 codebase with the V2.1 factory unset, so Moe legs pass 3 —
/// verified on-chain 2026-12-15: version=3 resolves the pair and reaches
/// transferFrom, version=2 reverts in the zero-address factory lookup).
#[derive(Clone, Copy)]
pub struct LbExec {
    pub router: Address,
    pub bin_step: u16,
    pub version: u8,
}

/// LBRouter `Version` enum value for a pair created by `factory`, or `None`
/// for an unknown factory (fail closed: the leg is not encoded rather than
/// guessing a version the router would reject or misroute).
pub fn lb_router_version(factory: Address) -> Option<u8> {
    if factory == constants::LFJ_LB_V22_FACTORY
        || factory == constants::MERCHANT_MOE_LB_FACTORY
    {
        Some(3) // Version.V2_2 (incl. Merchant Moe's V2.2-codebase router)
    } else if factory == constants::LFJ_LB_V21_FACTORY {
        Some(2) // Version.V2_1
    } else {
        None
    }
}

/// Fluid DEX execution metadata: graph pair + raw pair (native side is the
/// `0xEeee…EEeE` sentinel) + wrapped native for wrap/unwrap of native legs.
#[derive(Clone, Copy)]
pub struct FluidExec {
    pub tokens: [Address; 2],
    pub raw_tokens: [Address; 2],
    pub wrapped_native: Address,
}

/// PancakeSwap Infinity CL execution metadata: everything the Vault-lock
/// leg needs. `currencies` are the raw PoolKey currencies (native =
/// `address(0)`); `tokens` are the graph pair (native mapped to wrapped).
#[derive(Clone, Copy)]
pub struct InfinityExec {
    pub vault: Address,
    pub wrapped_native: Address,
    pub tokens: [Address; 2],
    pub currencies: [Address; 2],
    pub hooks: Address,
    pub pool_manager: Address,
    /// Actual PoolKey fee (may be the `0x800000` dynamic sentinel).
    pub pool_key_fee: u32,
    pub parameters: alloy::primitives::B256,
}

/// Per-pool execution metadata not captured by `pool_info`/`v4_keys`.
#[derive(Clone, Copy, Default)]
pub struct PoolExec {
    pub router: Option<Address>,
    pub balancer: Option<(Address, alloy::primitives::B256)>,
    pub balancer_v3: Option<(Address, Address)>,
    pub curve: Option<(Address, [u8; 2], bool)>,
    pub liquidity_book: Option<LbExec>,
    pub fluid: Option<FluidExec>,
    pub infinity: Option<InfinityExec>,
    /// Solidly execution: (router, factory, route_with_factory) for THIS
    /// pool's fork. Router `None` inside = unknown, leg skipped.
    pub solidly: Option<(Option<Address>, Option<Address>, bool)>,
    /// Algebra execution: venue SwapRouter + deployer param (`Some` iff
    /// the router params carry a deployer field, KittenSwap-style).
    pub algebra: Option<AlgebraExec>,
    /// Metric execution: SimpleRouter + pool tokens (direction derives
    /// zeroForOne from the leg's tokenIn vs tokens[0]).
    pub metric: Option<MetricExec>,
}

/// Algebra execution metadata (see `swap_algebra_sentinel`).
#[derive(Clone, Copy)]
pub struct AlgebraExec {
    pub router: Address,
    pub deployer: Option<Address>,
}

/// Metric execution metadata (see `swap_metric_sentinel`).
#[derive(Clone, Copy)]
pub struct MetricExec {
    pub router: Address,
    pub tokens: [Address; 2],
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
            AnyPool::LiquidityBook(lb) => {
                // Unknown factory → no exec entry: encode fails closed.
                if let Some(version) = lb_router_version(lb.factory) {
                    m.insert(lb.id, PoolExec {
                        liquidity_book: Some(LbExec { router: lb.router, bin_step: lb.bin_step, version }),
                        ..Default::default()
                    });
                }
            }
            AnyPool::Fluid(f) => {
                m.insert(f.id, PoolExec {
                    fluid: Some(FluidExec {
                        tokens: f.tokens,
                        raw_tokens: f.raw_tokens,
                        wrapped_native: constants::get_config(f.chain).weth,
                    }),
                    ..Default::default()
                });
            }
            AnyPool::PancakeInfinity(p) => {
                // No Vault wired for the chain → leave unset; the encoder
                // skips the leg instead of encoding a phantom target.
                if let Some(vault) = constants::pancake_infinity_vault(p.chain) {
                    m.insert(p.id, PoolExec {
                        infinity: Some(InfinityExec {
                            vault,
                            wrapped_native: constants::get_config(p.chain).weth,
                            tokens: p.tokens,
                            currencies: p.currencies,
                            hooks: p.hooks,
                            pool_manager: p.pool_manager,
                            pool_key_fee: p.pool_key_fee,
                            parameters: p.parameters,
                        }),
                        ..Default::default()
                    });
                }
            }
            AnyPool::Algebra(p) => {
                // Router unknown -> no exec entry: encode fails closed
                // rather than hitting a sibling venue's router.
                if let Some(router) = p.router() {
                    m.insert(p.id(), PoolExec {
                        router: Some(router),
                        algebra: Some(AlgebraExec { router, deployer: p.deployer }),
                        ..Default::default()
                    });
                }
            }
            AnyPool::Metric(p) => {
                m.insert(p.id, PoolExec {
                    router: Some(p.router),
                    metric: Some(MetricExec { router: p.router, tokens: p.tokens }),
                    ..Default::default()
                });
            }
            AnyPool::VelodromeV2Volatile(p) => {
                m.insert(p.id, PoolExec { solidly: Some((p.router, p.factory, p.route_with_factory)), ..Default::default() });
            }
            AnyPool::VelodromeV2Stable(p) => {
                m.insert(p.id, PoolExec { solidly: Some((p.router, p.factory, p.route_with_factory)), ..Default::default() });
            }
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
        // Linear mint/redeem legs: kind selects the router sentinel.
        // RateOnly (cbETH — no on-chain mint/redeem) stays detection-only.
        // Atomic flags gate direction encoding (e.g. sUSDe redeem cooldown).
        if let AnyPool::Linear(l) = p {
            use crate::pools::linear::LinearKind;
            let pair = sky_pair_key(l.tokens[0], l.tokens[1]);
            let ex = match l.kind {
                LinearKind::Erc4626 => SkyExec::Erc4626 { vault: l.tokens[0], asset: l.tokens[1], atomic: l.atomic },
                LinearKind::Wrap => SkyExec::Wrap { wrapper: l.tokens[0], underlying: l.tokens[1], atomic: l.atomic },
                LinearKind::LitePsm => SkyExec::LitePsm { psm: l.id, dai: l.tokens[0], gem: l.tokens[1] },
                LinearKind::DaiUsds => SkyExec::DaiUsds { converter: l.id, dai: l.tokens[1], usds: l.tokens[0] },
                LinearKind::AaveAToken { pool } => SkyExec::Aave {
                    pool, atoken: l.tokens[0], underlying: l.tokens[1], atomic: l.atomic,
                },
                LinearKind::RocketReth { deposit_pool, .. } => SkyExec::RocketReth {
                    reth: l.tokens[0], weth: l.tokens[1], deposit_pool, atomic: l.atomic,
                },
                LinearKind::Psm3 { psm } => SkyExec::Psm3 {
                    psm, token0: l.tokens[0], token1: l.tokens[1], atomic: l.atomic,
                },
                LinearKind::Comet => SkyExec::Comet {
                    comet: l.tokens[0], base: l.tokens[1], atomic: l.atomic,
                },
                LinearKind::LstMint { minter } => SkyExec::LstMint {
                    lst: l.tokens[0], weth: l.tokens[1], minter, atomic: l.atomic,
                },
                LinearKind::WrappedNative => SkyExec::WrappedNative {
                    wrapped: l.tokens[0], atomic: l.atomic,
                },
                LinearKind::LstStake { staking, mode } => SkyExec::LstStake {
                    lst: l.tokens[0], weth: l.tokens[1], staking,
                    mode: mode as u8, atomic: l.atomic,
                },
                LinearKind::RateOnly => SkyExec::Psm,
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
/// Aave V3 supply/withdraw leg. data = (pool, aToken, underlying, tokenIn,
/// amountIn); amountIn == 0 → dynamic (full balance; withdraw uses
/// type(uint256).max on-chain). Fixed withdraw is capped to the aToken
/// balance on-chain (scaled-rounding dust).
pub fn enc_aave(pool: Address, atoken: Address, underlying: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (pool, atoken, underlying, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_aave_sentinel(), data: data.into() }
}
/// Rocket Pool rETH mint/burn leg. data = (rETH, WETH, depositPool, tokenIn,
/// amountIn); amountIn == 0 → dynamic (full balance of tokenIn).
pub fn enc_rocket_reth(reth: Address, weth: Address, deposit_pool: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (reth, weth, deposit_pool, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_rocket_reth_sentinel(), data: data.into() }
}
/// Spark PSM3 swap leg. data = (psm, tokenIn, tokenOut, amountIn);
/// amountIn == 0 → dynamic (full balance of tokenIn).
pub fn enc_psm3(psm: Address, token_in: Address, token_out: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (psm, token_in, token_out, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_psm3_sentinel(), data: data.into() }
}
/// Compound III Comet supply/withdraw leg. data = (comet, baseToken,
/// tokenIn, amountIn); amountIn == 0 → dynamic. Withdraw is capped to
/// the Comet balance on-chain (present-value rounding dust).
pub fn enc_comet(comet: Address, base: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (comet, base, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_comet_sentinel(), data: data.into() }
}
/// LST primary mint leg (mint only). data = (lst, weth, minter, tokenIn,
/// amountIn); amountIn == 0 → dynamic. minter == ZERO → stETH-style
/// lst.submit(address(0)); else minter.submit() (frxETHMinter).
pub fn enc_lst_mint(lst: Address, weth: Address, minter: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (lst, weth, minter, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_lst_mint_sentinel(), data: data.into() }
}
/// Wrapped-native wrap/unwrap leg. data = (wrapped, tokenIn, amountIn);
/// tokenIn == address(0) -> deposit{value}, else withdraw. amountIn ==
/// 0 -> dynamic (full balance; native balance when wrapping).
pub fn enc_wrapped_native(wrapped: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (wrapped, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_wrapped_native_sentinel(), data: data.into() }
}
/// LST/LRT primary stake leg (mint only). data = (lst, weth, staking,
/// mode, tokenIn, amountIn); amountIn == 0 -> dynamic.
pub fn enc_lst_stake(lst: Address, weth: Address, staking: Address, mode: u8, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (lst, weth, staking, U256::from(mode), token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_lst_stake_sentinel(), data: data.into() }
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

/// Original Solidly / Ramses-lineage leg (sentinel 24). Data mirrors the
/// router's `_execSolidlySwap` decode: (router, tokenIn, tokenOut, stable,
/// amountIn, deadline); amountIn == 0 -> dynamic full balance.
fn enc_solidly_orig(
    router: Address,
    token_in: Address,
    token_out: Address,
    stable: bool,
    amount_in: Option<U256>,
    block_deadline: u64,
) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (router, token_in, token_out, stable, amount_in.unwrap_or(U256::ZERO), U256::from(block_deadline)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_solidly_sentinel(), data: data.into() }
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

/// Liquidity Book leg (LFJ V2.1/V2.2, Merchant Moe). The router branch
/// (`_execLiquidityBookSwap`, contracts/src/LiquidityBookLeg.sol) clamps
/// the input via the pair's `getSwapOut` — an LB swap that exceeds bin
/// liquidity partially fills and strands the remainder in the pair instead
/// of reverting — then calls LBRouter `swapExactTokensForTokens` with a
/// single-hop Path { pairBinSteps: [binStep], versions: [version],
/// tokenPath: [tokenIn, tokenOut] } (factory pair lookup is
/// order-insensitive, so both directions encode identically).
/// `amount_in = None` → dynamic (full current balance, clamped on-chain);
/// `Some` → fixed. Calldata layout mirrors the contract decode:
/// (lbRouter, pair, tokenIn, tokenOut, binStep, version, amountIn, deadline).
pub fn enc_liquidity_book(
    lb: Option<LbExec>,
    pair: Address,
    token_in: Address,
    token_out: Address,
    amount_in: Option<U256>,
    deadline: u64,
) -> Option<IArbitrageRouter::Call3> {
    let lb = lb?;
    let data: Vec<u8> = (
        lb.router,
        pair,
        token_in,
        token_out,
        U256::from(lb.bin_step),
        U256::from(lb.version),
        amount_in.unwrap_or(U256::ZERO),
        U256::from(deadline),
    ).abi_encode_params();
    Some(IArbitrageRouter::Call3 { target: swap_liquidity_book_sentinel(), data: data.into() })
}

/// Fluid DEX T1 leg. Calldata mirrors the router's `_execFluidSwap` decode:
/// `(pool, tokenIn, tokenOut, wrappedNative, swap0to1, inNative, outNative,
/// amountIn)`; `amount_in = None` → 0 = dynamic (full balance of tokenIn).
/// `tokenIn`/`tokenOut` are graph tokens (native side = wrapped native);
/// the native flags come from the raw pair, so a genuine wrapped-native
/// ERC20 leg is never mistaken for a native leg.
pub fn enc_fluid(
    pool: Address,
    exec: &FluidExec,
    token_in: Address,
    token_out: Address,
    amount_in: Option<U256>,
) -> IArbitrageRouter::Call3 {
    let swap0to1 = token_in == exec.tokens[0];
    let (raw_in, raw_out) = if swap0to1 {
        (exec.raw_tokens[0], exec.raw_tokens[1])
    } else {
        (exec.raw_tokens[1], exec.raw_tokens[0])
    };
    let native = crate::pools::fluid::FLUID_NATIVE_TOKEN;
    let data: Vec<u8> = (
        pool,
        token_in,
        token_out,
        exec.wrapped_native,
        swap0to1,
        raw_in == native,
        raw_out == native,
        amount_in.unwrap_or(U256::ZERO),
    ).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_fluid_sentinel(), data: data.into() }
}

/// PancakeSwap Infinity CL leg. Calldata mirrors the router's
/// `_execInfinitySwap` decode: `(vault, wrappedNative, PoolKey, zeroForOne,
/// amountIn)`; `amount_in = None` → 0 = dynamic (full balance of the graph
/// token-in). Direction keys off the graph pair; the PoolKey carries the
/// raw currencies (native = `address(0)`) and the real key fee (dynamic
/// sentinel preserved).
pub fn enc_infinity(
    exec: &InfinityExec,
    token_in: Address,
    amount_in: Option<U256>,
) -> IArbitrageRouter::Call3 {
    let key = InfinityPoolKey {
        currency0: exec.currencies[0],
        currency1: exec.currencies[1],
        hooks: exec.hooks,
        poolManager: exec.pool_manager,
        fee: alloy::primitives::Uint::<24, 1>::from(exec.pool_key_fee),
        parameters: exec.parameters,
    };
    let data: Vec<u8> = (
        exec.vault,
        exec.wrapped_native,
        key,
        token_in == exec.tokens[0],
        amount_in.unwrap_or(U256::ZERO),
    ).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_infinity_sentinel(), data: data.into() }
}

/// Algebra CL leg. Calldata mirrors the router's `_execAlgebraSwap`
/// decode: `(router, tokenIn, tokenOut, deployer, hasDeployer, amountIn,
/// deadline)`; `amount_in = None` -> 0 = dynamic (full balance).
pub fn enc_algebra(
    exec: &AlgebraExec,
    token_in: Address,
    token_out: Address,
    amount_in: Option<U256>,
    deadline: u64,
) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (
        exec.router,
        token_in,
        token_out,
        exec.deployer.unwrap_or(Address::ZERO),
        exec.deployer.is_some(),
        amount_in.unwrap_or(U256::ZERO),
        U256::from(deadline),
    ).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_algebra_sentinel(), data: data.into() }
}

/// Metric propAMM leg. Calldata mirrors the router's `_execMetricSwap`
/// decode: `(simpleRouter, pool, tokenIn, tokenOut, zeroForOne, amountIn,
/// deadline)`; `amount_in = None` -> 0 = dynamic (full balance).
pub fn enc_metric(
    exec: &MetricExec,
    pool: Address,
    token_in: Address,
    token_out: Address,
    amount_in: Option<U256>,
    deadline: u64,
) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (
        exec.router,
        pool,
        token_in,
        token_out,
        token_in == exec.tokens[0],
        amount_in.unwrap_or(U256::ZERO),
        U256::from(deadline),
    ).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_metric_sentinel(), data: data.into() }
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
    /// Per-pool Slipstream execution info keyed by pool id:
    /// (tickSpacing, SwapRouter for that pool's CLFactory). Router is
    /// per-pool because a chain can run several Slipstream factory
    /// generations (Base legacy x3 + Aero, OP legacy x2), each with its
    /// own single-factory SwapRouter; `None` router = unverified factory,
    /// leg skipped (fail closed, no chain-level fallback).
    pub cl_exec: HashMap<Address, (i32, Option<Address>)>,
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
            cl_exec: pools.iter().filter_map(|p| match p {
                AnyPool::VelodromeSlipstream(s) => Some((s.id, (s.tick_spacing, s.router))),
                // Ink/Soneium Slipstream CL pools are UniswapV3-typed
                // (on-chain CLPoolCreated scan): quote_key holds the
                // tickSpacing and `router` the CL SwapRouter. They must
                // encode via the Slipstream sentinel, not the V3 one —
                // the CL router's exactInputSingle keys by int24
                // tickSpacing (different selector than uint24-fee V3).
                // Ramses-lineage V3 (Shadow/Etherex) shares the Slipstream
                // exactInputSingle shape (int24 tickSpacing + deadline),
                // so quote_by_tick_spacing pools encode the same way.
                AnyPool::UniswapV3(v) if v.slipstream_slot0 || v.quote_by_tick_spacing => {
                    Some((v.id, (v.quote_key as i32, v.router)))
                }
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
        // Fixed-amount legs only where the leg actually carries an amount.
        // The loop solver seeds ONLY leg 0 (`seed_size`); later legs have
        // amount_in == 0, and encoding those as fixed-0 made the router
        // SKIP the leg (`if (amountIn == 0) return;` in the V2/V3/Velo/
        // Slipstream fixed branches), so every has_v4 cycle with a non-V4
        // leg after leg 0 broke mid-chain and reverted empty at the final
        // WETH settle transfer (balance < owed). A zero amount therefore
        // encodes DYNAMIC (full current balance — the previous leg's
        // output), matching the 0 = dynamic convention of the other
        // sentinels and the V4 leg's own credit sentinel. Safe for the
        // settle reserve in a simple cycle (topology `visited` set: each
        // token is token_in of exactly one leg, so no later dynamic leg
        // can spend a currency reserved for settle).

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
                DexType::UniswapV2 if constants::is_camelot_v2_router(v2_router) => {
                    // Camelot form: (router, tokenIn, tokenOut, amountIn, deadline),
                    // amountIn 0 = dynamic full balance.
                    let amt = if has_v4 && !leg.amount_in.is_zero() { leg.amount_in } else { U256::ZERO };
                    let data: Vec<u8> = (v2_router, token_in, token_out, amt, U256::from(block_deadline)).abi_encode_params();
                    calls.push(IArbitrageRouter::Call3 { target: swap_camelot_v2_sentinel(), data: data.into() });
                }
                DexType::UniswapV2 if has_v4 && !leg.amount_in.is_zero() => {
                    let data: Vec<u8> = (v2_router, token_in, token_out, leg.amount_in, U256::from(block_deadline)).abi_encode_params();
                    calls.push(IArbitrageRouter::Call3 { target: swap_v2_fixed_sentinel(), data: data.into() });
                }
                DexType::UniswapV2 => {
                    let data: Vec<u8> = (v2_router, token_in, token_out, U256::from(block_deadline)).abi_encode_params();
                    calls.push(IArbitrageRouter::Call3 { target: swap_v2_sentinel(), data: data.into() });
                }
                DexType::UniswapV3 if self.cl_exec.contains_key(&leg.pool_id) => {
                    // Slipstream CL pool in UniswapV3 clothing (Ink/Soneium).
                    match self.cl_exec.get(&leg.pool_id) {
                        Some(&(ts, Some(router))) => {
                            let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                            calls.push(enc_slipstream(router, token_in, token_out, ts, amt, block_deadline));
                        }
                        _ => tracing::debug!("encode_cycle: Slipstream (V3-typed) router missing for {:?}", leg.pool_id),
                    }
                }
                DexType::UniswapV3 => {
                    let fee = alloy::primitives::Uint::<24, 1>::from(fee_bps);
                    if exec.router.is_some_and(constants::is_deadline_v3_router) {
                        let amt = if has_v4 { leg.amount_in } else { U256::ZERO };
                        let data: Vec<u8> = (v3_swap_router, token_in, token_out, fee, amt, U256::from(block_deadline)).abi_encode_params();
                        calls.push(IArbitrageRouter::Call3 { target: swap_v3_deadline_sentinel(), data: data.into() });
                    } else if has_v4 && !leg.amount_in.is_zero() {
                        let data: Vec<u8> = (v3_swap_router, token_in, token_out, fee, leg.amount_in, U256::from(block_deadline)).abi_encode_params();
                        calls.push(IArbitrageRouter::Call3 { target: swap_v3_fixed_sentinel(), data: data.into() });
                    } else {
                        let data: Vec<u8> = (v3_swap_router, token_in, token_out, fee, U256::from(block_deadline)).abi_encode_params();
                        calls.push(IArbitrageRouter::Call3 { target: swap_v3_sentinel(), data: data.into() });
                    }
                }
                DexType::Balancer => {
                    let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                    let call = if exec.balancer_v3.is_some() {
                        enc_balancer_v3(exec.balancer_v3, token_in, token_out, amt, block_deadline)
                    } else {
                        enc_balancer(exec.balancer, token_in, token_out, amt, block_deadline)
                    };
                    match call { Some(c) => calls.push(c), None => tracing::debug!("encode_cycle: Balancer pool {:?} missing exec", leg.pool_id) }
                }
                DexType::Curve => {
                    let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                    match exec.curve {
                        Some((tok0, idx, crypto)) => calls.push(enc_curve(leg.pool_id, tok0, idx, crypto, token_in, amt)),
                        None => tracing::debug!("encode_cycle: Curve pool {:?} missing exec", leg.pool_id),
                    }
                }
                DexType::Sky | DexType::Linear => {
                    let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                    match self.sky_exec(token_in, token_out) {
                        Some(SkyExec::Erc4626 { vault, asset, atomic }) if atomic[usize::from(token_in != vault)] => calls.push(enc_erc4626(vault, asset, token_in, amt)),
                        Some(SkyExec::Wrap { wrapper, underlying, atomic }) if atomic[usize::from(token_in != wrapper)] => calls.push(enc_wrap(wrapper, underlying, token_in, amt)),
                        Some(SkyExec::LitePsm { psm, dai, gem }) => calls.push(enc_litepsm(psm, dai, gem, token_in, amt)),
                        Some(SkyExec::DaiUsds { converter, dai, usds }) => calls.push(enc_daiusds(converter, dai, usds, token_in, amt)),
                        Some(SkyExec::Aave { pool, atoken, underlying, atomic }) if atomic[usize::from(token_in != atoken)] => calls.push(enc_aave(pool, atoken, underlying, token_in, amt)),
                        Some(SkyExec::RocketReth { reth, weth, deposit_pool, atomic }) if atomic[usize::from(token_in != reth)] => calls.push(enc_rocket_reth(reth, weth, deposit_pool, token_in, amt)),
                        Some(SkyExec::Psm3 { psm, token0, atomic, .. }) if atomic[usize::from(token_in != token0)] => calls.push(enc_psm3(psm, token_in, token_out, amt)),
                        Some(SkyExec::Comet { comet, base, atomic }) if atomic[usize::from(token_in != comet)] => calls.push(enc_comet(comet, base, token_in, amt)),
                        Some(SkyExec::LstMint { lst, weth, minter, atomic }) if atomic[usize::from(token_in != lst)] => calls.push(enc_lst_mint(lst, weth, minter, token_in, amt)),
                        Some(SkyExec::WrappedNative { wrapped, atomic }) if atomic[usize::from(token_in != wrapped)] => calls.push(enc_wrapped_native(wrapped, token_in, amt)),
                        Some(SkyExec::LstStake { lst, weth, staking, mode, atomic }) if atomic[usize::from(token_in != lst)] => calls.push(enc_lst_stake(lst, weth, staking, mode, token_in, amt)),
                        _ => tracing::debug!("encode_cycle: Sky/Linear leg not executable (non-atomic or no sentinel)"),
                    }
                }
                // Velodrome/Aerodrome V2 (Solidly) — separate stable/volatile pool
                // variants give the `stable` flag. Routed via the Velodrome Router's
                // Route[]-based swap (NOT the Uniswap V2 path). Fixed amount when the
                // cycle has a V4 leg, else credit-based (full balance).
                DexType::VelodromeV2Volatile | DexType::VelodromeV2Stable => {
                    let stable = matches!(dex_type, DexType::VelodromeV2Stable);
                    let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                    // Per-pool routing first (Sonic Shadow+Equalizer coexist);
                    // chain-level Velodrome router is the fallback for
                    // subgraph-discovered OP/Ink/Soneium pools.
                    match exec.solidly {
                        Some((Some(router), factory, true)) => match factory.or(self.velo_v2.map(|(_, f)| f)) {
                            Some(factory) => calls.push(enc_velo_v2(router, factory, token_in, token_out, stable, amt, block_deadline)),
                            None => tracing::debug!("encode_cycle: Solidly factory missing for {:?}", leg.pool_id),
                        },
                        Some((Some(router), _, false)) => {
                            calls.push(enc_solidly_orig(router, token_in, token_out, stable, amt, block_deadline));
                        }
                        _ => match self.velo_v2 {
                            Some((router, factory)) => {
                                calls.push(enc_velo_v2(router, factory, token_in, token_out, stable, amt, block_deadline));
                            }
                            None => tracing::debug!("encode_cycle: Solidly router not configured for pool {:?}", leg.pool_id),
                        },
                    }
                }
                // Velodrome/Aerodrome/Aero Slipstream (CL) — keyed by
                // tickSpacing, routed via the SwapRouter of THIS pool's
                // CLFactory (per-pool; see `cl_exec`). Unknown factory =>
                // router None => leg skipped, never a sibling router.
                DexType::VelodromeSlipstream => {
                    match self.cl_exec.get(&leg.pool_id) {
                        Some(&(ts, Some(router))) => {
                            let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                            calls.push(enc_slipstream(router, token_in, token_out, ts, amt, block_deadline));
                        }
                        _ => tracing::debug!("encode_cycle: Slipstream router/tickSpacing missing for {:?}", leg.pool_id),
                    }
                }
                // Liquidity Book (LFJ/Merchant Moe) — LBRouter single-hop
                // Path keyed by (binStep, version); pair carried for the
                // on-chain partial-fill clamp. Fixed amount when the cycle
                // has a V4 leg, else dynamic (full balance, clamped).
                DexType::LiquidityBook => {
                    let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                    match enc_liquidity_book(exec.liquidity_book, leg.pool_id, token_in, token_out, amt, block_deadline) {
                        Some(c) => calls.push(c),
                        None => tracing::debug!("encode_cycle: LiquidityBook pool {:?} missing exec (unknown factory?)", leg.pool_id),
                    }
                }
                // Fluid DEX T1 — pool swapIn (sentinel 20). Fixed amount when
                // the cycle has a V4 leg (preserve the V4 settle reserve),
                // else dynamic full-balance.
                DexType::Fluid => {
                    let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                    match exec.fluid {
                        Some(f) => calls.push(enc_fluid(leg.pool_id, &f, token_in, token_out, amt)),
                        None => tracing::debug!("encode_cycle: Fluid pool {:?} missing exec", leg.pool_id),
                    }
                }
                // PancakeSwap Infinity CL — Vault lock + CLPoolManager.swap
                // (sentinel 21), same fixed/dynamic rule as Fluid.
                DexType::PancakeInfinity => {
                    let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                    match exec.infinity {
                        Some(p) => calls.push(enc_infinity(&p, token_in, amt)),
                        None => tracing::debug!("encode_cycle: Infinity pool {:?} missing exec (no Vault for chain?)", leg.pool_id),
                    }
                }
                // Algebra CL — venue SwapRouter exactInputSingle, no pool
                // key (sentinel 26), same fixed/dynamic rule as Fluid.
                DexType::Algebra => {
                    let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                    match exec.algebra {
                        Some(a) => calls.push(enc_algebra(&a, token_in, token_out, amt, block_deadline)),
                        None => tracing::debug!("encode_cycle: Algebra pool {:?} missing exec (router unknown?)", leg.pool_id),
                    }
                }
                // Metric propAMM — SimpleRouter exactInputSingle
                // (sentinel 27), same fixed/dynamic rule as Fluid.
                DexType::Metric => {
                    let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                    match exec.metric {
                        Some(m) => calls.push(enc_metric(&m, leg.pool_id, token_in, token_out, amt, block_deadline)),
                        None => tracing::debug!("encode_cycle: Metric pool {:?} missing exec", leg.pool_id),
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
                        let router = exec.router.unwrap_or(constants::UNISWAP_V2_ROUTER);
                        let data: Vec<u8> = (router, token_in, token_out, leg.amount_in, U256::from(block_deadline)).abi_encode_params();
                        let target = if constants::is_camelot_v2_router(router) { swap_camelot_v2_sentinel() } else { swap_v2_fixed_sentinel() };
                        calls.push(IArbitrageRouter::Call3 { target, data: data.into() });
                    }
                    DexType::UniswapV3 if self.cl_exec.contains_key(&leg.pool_id) => {
                        match self.cl_exec.get(&leg.pool_id) {
                            Some(&(ts, Some(router))) => {
                                calls.push(enc_slipstream(router, token_in, token_out, ts, Some(leg.amount_in), block_deadline));
                            }
                            _ => tracing::debug!("encode_merged: Slipstream (V3-typed) router missing for {:?}", leg.pool_id),
                        }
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
                        Some(SkyExec::Aave { pool, atoken, underlying, atomic }) if atomic[usize::from(token_in != atoken)] => calls.push(enc_aave(pool, atoken, underlying, token_in, Some(leg.amount_in))),
                        Some(SkyExec::RocketReth { reth, weth, deposit_pool, atomic }) if atomic[usize::from(token_in != reth)] => calls.push(enc_rocket_reth(reth, weth, deposit_pool, token_in, Some(leg.amount_in))),
                        Some(SkyExec::Psm3 { psm, token0, atomic, .. }) if atomic[usize::from(token_in != token0)] => calls.push(enc_psm3(psm, token_in, token_out, Some(leg.amount_in))),
                        Some(SkyExec::Comet { comet, base, atomic }) if atomic[usize::from(token_in != comet)] => calls.push(enc_comet(comet, base, token_in, Some(leg.amount_in))),
                        Some(SkyExec::LstMint { lst, weth, minter, atomic }) if atomic[usize::from(token_in != lst)] => calls.push(enc_lst_mint(lst, weth, minter, token_in, Some(leg.amount_in))),
                        Some(SkyExec::WrappedNative { wrapped, atomic }) if atomic[usize::from(token_in != wrapped)] => calls.push(enc_wrapped_native(wrapped, token_in, Some(leg.amount_in))),
                        Some(SkyExec::LstStake { lst, weth, staking, mode, atomic }) if atomic[usize::from(token_in != lst)] => calls.push(enc_lst_stake(lst, weth, staking, mode, token_in, Some(leg.amount_in))),
                        _ => tracing::debug!("encode_merged: Sky leg not executable"),
                    },
                    DexType::VelodromeSlipstream => {
                        match self.cl_exec.get(&leg.pool_id) {
                            Some(&(ts, Some(router))) => {
                                calls.push(enc_slipstream(router, token_in, token_out, ts, Some(leg.amount_in), block_deadline));
                            }
                            _ => tracing::debug!("encode_merged: Slipstream router missing for {:?}", leg.pool_id),
                        }
                    }
                    DexType::LiquidityBook => {
                        match enc_liquidity_book(exec.liquidity_book, leg.pool_id, token_in, token_out, Some(leg.amount_in), block_deadline) {
                            Some(c) => calls.push(c),
                            None => tracing::debug!("encode_merged: LiquidityBook missing exec"),
                        }
                    }
                    DexType::Fluid => match exec.fluid {
                        Some(f) => calls.push(enc_fluid(leg.pool_id, &f, token_in, token_out, Some(leg.amount_in))),
                        None => tracing::debug!("encode_merged: Fluid missing exec"),
                    },
                    DexType::PancakeInfinity => match exec.infinity {
                        Some(p) => calls.push(enc_infinity(&p, token_in, Some(leg.amount_in))),
                        None => tracing::debug!("encode_merged: Infinity missing exec"),
                    },
                    DexType::Algebra => match exec.algebra {
                        Some(a) => calls.push(enc_algebra(&a, token_in, token_out, Some(leg.amount_in), block_deadline)),
                        None => tracing::debug!("encode_merged: Algebra missing exec"),
                    },
                    DexType::Metric => match exec.metric {
                        Some(m) => calls.push(enc_metric(&m, leg.pool_id, token_in, token_out, Some(leg.amount_in), block_deadline)),
                        None => tracing::debug!("encode_merged: Metric missing exec"),
                    },
                    DexType::VelodromeV2Volatile | DexType::VelodromeV2Stable => {
                        let stable = matches!(dex_type, DexType::VelodromeV2Stable);
                        match exec.solidly {
                            Some((Some(router), factory, true)) => match factory.or(self.velo_v2.map(|(_, f)| f)) {
                                Some(factory) => calls.push(enc_velo_v2(router, factory, token_in, token_out, stable, Some(leg.amount_in), block_deadline)),
                                None => tracing::debug!("encode_merged: Solidly factory missing for {:?}", leg.pool_id),
                            },
                            Some((Some(router), _, false)) => {
                                calls.push(enc_solidly_orig(router, token_in, token_out, stable, Some(leg.amount_in), block_deadline));
                            }
                            _ => match self.velo_v2 {
                                Some((router, factory)) => calls.push(enc_velo_v2(router, factory, token_in, token_out, stable, Some(leg.amount_in), block_deadline)),
                                None => tracing::debug!("encode_merged: Solidly router missing for {:?}", leg.pool_id),
                            },
                        }
                    }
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
/// `None` if no probed size returns a positive profit. Since the encoder
/// dynamic-leg fix, resizing leg 0 resizes the whole cycle even with a V4
/// leg; V4 cycles get a downward grid (thin CL pools peak far below the
/// solver seed — the analytic optimum is a within-tick upper bound), pure
/// V2/V3/Curve/… cycles sweep seed/256 .. seed*2.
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
        // Downward ladder seed/65,536 .. seed (16× spacing), matching the
        // revm path's `cycle_probe_sizes`.
        [16u32, 12, 8, 4, 0].iter()
            .map(|k| base >> (*k as usize))
            .filter(|a| !a.is_zero())
            .collect()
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

#[cfg(test)]
mod slipstream_encode_tests {
    use super::*;
    use crate::pools::VelodromeSlipstreamPool;
    use crate::token_id::TokenId;

    fn slip_pool(id: u8, ts: i32, router: Option<Address>) -> AnyPool {
        AnyPool::VelodromeSlipstream(
            VelodromeSlipstreamPool::new(
                Chain::Base,
                Address::repeat_byte(id),
                Address::repeat_byte(0xaa),
                Address::repeat_byte(0xbb),
                18, 18,
                U256::from(1u64) << 96,
                1_000_000_000_000_000_000,
                0, 500, ts,
            ).with_router(router),
        )
    }

    fn leg(pool: u8, tin: u8, tout: u8) -> TradeInstruction {
        TradeInstruction {
            pool_id: Address::repeat_byte(pool),
            token_in: TokenId::evm(Address::repeat_byte(tin)),
            token_out: TokenId::evm(Address::repeat_byte(tout)),
            amount_in: U256::from(1_000_000u64),
            amount_out: U256::from(1_000_000u64),
        }
    }

    #[test]
    fn slipstream_leg_uses_per_pool_router() {
        // Same pair, two factory generations => two different routers.
        let r_legacy = constants::BASE_AERO_LEGACY_CL_ROUTER;
        let r_aero = constants::AERO_CL_SWAP_ROUTER;
        let pools = vec![
            slip_pool(1, 100, Some(r_legacy)),
            slip_pool(2, 50, Some(r_aero)),
        ];
        let ctx = ExecContext::from_pools(&pools, Chain::Base);
        let pool_info: HashMap<Address, (DexType, u32)> = pools.iter()
            .map(|p| (p.metadata().id, (DexType::VelodromeSlipstream, 500)))
            .collect();
        let cycle = vec![leg(1, 0xaa, 0xbb), leg(2, 0xbb, 0xaa)];
        let data = ctx.encode_cycle_calldata(
            &cycle, &pool_info, 4_000_000_000,
            TokenId::evm(Address::repeat_byte(0xaa)), U256::ZERO);
        let decoded = IArbitrageRouter::multicallCall::abi_decode(&data).unwrap();
        // TAKE + 2 slipstream legs (credit-based sentinel 17, no V4 leg).
        assert_eq!(decoded.calls.len(), 3);
        assert_eq!(decoded.calls[1].target, swap_slipstream_sentinel());
        assert_eq!(decoded.calls[2].target, swap_slipstream_sentinel());
        // Each leg's calldata starts with ITS pool's router.
        assert_eq!(&decoded.calls[1].data[12..32], r_legacy.as_slice());
        assert_eq!(&decoded.calls[2].data[12..32], r_aero.as_slice());
    }

    #[test]
    fn slipstream_leg_without_router_is_skipped() {
        let pools = vec![slip_pool(1, 100, None)];
        let ctx = ExecContext::from_pools(&pools, Chain::Base);
        let pool_info: HashMap<Address, (DexType, u32)> = pools.iter()
            .map(|p| (p.metadata().id, (DexType::VelodromeSlipstream, 500)))
            .collect();
        let cycle = vec![leg(1, 0xaa, 0xbb)];
        let data = ctx.encode_cycle_calldata(
            &cycle, &pool_info, 4_000_000_000,
            TokenId::evm(Address::repeat_byte(0xaa)), U256::ZERO);
        let decoded = IArbitrageRouter::multicallCall::abi_decode(&data).unwrap();
        // Only the TAKE seed; the router-less leg fails closed.
        assert_eq!(decoded.calls.len(), 1);
        assert_eq!(decoded.calls[0].target, take_sentinel());
    }
}

#[cfg(test)]
mod liquidity_book_tests {
    use super::*;
    use alloy::primitives::address;

    fn lb_exec() -> LbExec {
        LbExec { router: constants::LFJ_LB_V22_ROUTER, bin_step: 25, version: 3 }
    }

    #[test]
    fn lb_version_derivation_fails_closed_on_unknown_factory() {
        assert_eq!(lb_router_version(constants::LFJ_LB_V22_FACTORY), Some(3));
        assert_eq!(lb_router_version(constants::LFJ_LB_V21_FACTORY), Some(2));
        // Merchant Moe's router is V2.2-codebase (V2.1 factory unset).
        assert_eq!(lb_router_version(constants::MERCHANT_MOE_LB_FACTORY), Some(3));
        assert_eq!(lb_router_version(Address::ZERO), None);
        assert_eq!(lb_router_version(constants::LFJ_LB_V22_ROUTER), None);
    }

    #[test]
    fn lb_leg_encoding_layout_both_directions() {
        let pair = address!("00000000000000000000000000000000000000aa");
        let tok_x = address!("0000000000000000000000000000000000000001");
        let tok_y = address!("0000000000000000000000000000000000000002");
        // X->Y dynamic, Y->X fixed: same layout, token order flips,
        // amountIn 0 = dynamic sentinel value.
        for (tin, tout, amt, want_amt) in [
            (tok_x, tok_y, None, U256::ZERO),
            (tok_y, tok_x, Some(U256::from(123u64)), U256::from(123u64)),
        ] {
            let call = enc_liquidity_book(Some(lb_exec()), pair, tin, tout, amt, 999).unwrap();
            assert_eq!(call.target, swap_liquidity_book_sentinel());
            assert_eq!(call.target, sentinel(19));
            let (router, p, i, o, bin_step, version, amount_in, deadline) =
                <(Address, Address, Address, Address, U256, U256, U256, U256)>::abi_decode_params(&call.data)
                    .expect("LB leg data decodes as contract layout");
            assert_eq!(router, constants::LFJ_LB_V22_ROUTER);
            assert_eq!(p, pair);
            assert_eq!((i, o), (tin, tout));
            assert_eq!(bin_step, U256::from(25u64));
            assert_eq!(version, U256::from(3u64));
            assert_eq!(amount_in, want_amt);
            assert_eq!(deadline, U256::from(999u64));
        }
        // No exec metadata (unknown factory) → leg not encoded.
        assert!(enc_liquidity_book(None, pair, tok_x, tok_y, None, 999).is_none());
    }
}

#[cfg(test)]
mod fluid_infinity_tests {
    use super::*;
    use alloy::primitives::{address, b256};
    use alloy::sol_types::SolValue;

    const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    const USDC: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    const USDT: Address = address!("dac17f958d2ee523a2206206994597c13d831ec7");

    fn fluid_exec_native0() -> FluidExec {
        // Native/WETH graph token0, USDC token1; raw token0 is the sentinel.
        FluidExec {
            tokens: [WETH, USDC],
            raw_tokens: [crate::pools::fluid::FLUID_NATIVE_TOKEN, USDC],
            wrapped_native: WETH,
        }
    }

    #[test]
    fn fluid_encoding_both_directions_and_native_flags() {
        let pool = address!("667701e51b4d1ca244f17c78f7ab8744b4c99f9b");
        let ex = fluid_exec_native0();
        // WETH(native) -> USDC, dynamic amount.
        let call = enc_fluid(pool, &ex, WETH, USDC, None);
        assert_eq!(call.target, sentinel(20));
        let (p, tin, tout, w, s01, in_nat, out_nat, amt) =
            <(Address, Address, Address, Address, bool, bool, bool, U256)>::abi_decode_params(&call.data).unwrap();
        assert_eq!((p, tin, tout, w), (pool, WETH, USDC, WETH));
        assert!(s01 && in_nat && !out_nat);
        assert_eq!(amt, U256::ZERO);
        // USDC -> WETH(native), fixed amount.
        let call = enc_fluid(pool, &ex, USDC, WETH, Some(U256::from(123u64)));
        let (_, _, _, _, s01, in_nat, out_nat, amt) =
            <(Address, Address, Address, Address, bool, bool, bool, U256)>::abi_decode_params(&call.data).unwrap();
        assert!(!s01 && !in_nat && out_nat);
        assert_eq!(amt, U256::from(123u64));
        // Genuine WETH ERC20 leg (raw == WETH) must NOT set native flags.
        let erc20 = FluidExec { raw_tokens: [WETH, USDC], ..ex };
        let call = enc_fluid(pool, &erc20, WETH, USDC, None);
        let (_, _, _, _, _, in_nat, out_nat, _) =
            <(Address, Address, Address, Address, bool, bool, bool, U256)>::abi_decode_params(&call.data).unwrap();
        assert!(!in_nat && !out_nat);
        let _ = USDT;
    }

    #[test]
    fn infinity_encoding_both_directions_preserves_key() {
        // Live BSC BNB/CAKE shape: currency0 native, dynamic-fee key.
        let wbnb = address!("bb4CdB9CBd36B01bD1cBaEBF2De08d9173bc095c");
        let cake = address!("0E09FaBB73Bd3Ade0a17ECC321fD13a19e81cE82");
        let ex = InfinityExec {
            vault: constants::PANCAKE_INFINITY_VAULT,
            wrapped_native: wbnb,
            tokens: [wbnb, cake],
            currencies: [Address::ZERO, cake],
            hooks: address!("32C59D556B16DB81DFc32525eFb3CB257f7e493d"),
            pool_manager: constants::PANCAKE_INFINITY_CL_POOL_MANAGER,
            pool_key_fee: crate::pools::uniswap_v4::DYNAMIC_FEE_FLAG,
            parameters: b256!("00000000000000000000000000000000000000000000000000000000000a00c2"),
        };
        for (tin, zfo) in [(wbnb, true), (cake, false)] {
            let call = enc_infinity(&ex, tin, Some(U256::from(7u64)));
            assert_eq!(call.target, sentinel(21));
            let (vault, wrapped, key, got_zfo, amt) =
                <(Address, Address, InfinityPoolKey, bool, U256)>::abi_decode_params(&call.data).unwrap();
            assert_eq!(vault, constants::PANCAKE_INFINITY_VAULT);
            assert_eq!(wrapped, wbnb);
            assert_eq!(key.currency0, Address::ZERO);
            assert_eq!(key.currency1, cake);
            assert_eq!(key.hooks, ex.hooks);
            assert_eq!(key.poolManager, ex.pool_manager);
            assert_eq!(key.fee, alloy::primitives::Uint::<24, 1>::from(crate::pools::uniswap_v4::DYNAMIC_FEE_FLAG));
            assert_eq!(key.parameters, ex.parameters);
            assert_eq!(got_zfo, zfo);
            assert_eq!(amt, U256::from(7u64));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pools::linear::{LinearKind, LinearPool, LinearRateSource};

    fn addr(b: u8) -> Address { Address::repeat_byte(b) }

    /// Aave / Rocket legs encode sentinel 22/23 + the exact tuple the
    /// proposed router decodes; None amount → dynamic 0.
    #[test]
    fn aave_and_rocket_legs_encode_sentinels_and_payloads() {
        let (pool, atoken, underlying) = (addr(0xaa), addr(0xbb), addr(0xcc));
        let c = enc_aave(pool, atoken, underlying, underlying, Some(U256::from(7u64)));
        assert_eq!(c.target, sentinel(22));
        let exp: Vec<u8> = (pool, atoken, underlying, underlying, U256::from(7u64)).abi_encode_params();
        assert_eq!(c.data.as_ref(), exp.as_slice());
        // Withdraw direction, dynamic.
        let c2 = enc_aave(pool, atoken, underlying, atoken, None);
        let exp2: Vec<u8> = (pool, atoken, underlying, atoken, U256::ZERO).abi_encode_params();
        assert_eq!(c2.data.as_ref(), exp2.as_slice());

        let (reth, weth, dp) = (addr(0xdd), addr(0xee), addr(0x11));
        let r = enc_rocket_reth(reth, weth, dp, weth, Some(U256::from(9u64)));
        assert_eq!(r.target, sentinel(23));
        let expr: Vec<u8> = (reth, weth, dp, weth, U256::from(9u64)).abi_encode_params();
        assert_eq!(r.data.as_ref(), expr.as_slice());
        let r2 = enc_rocket_reth(reth, weth, dp, reth, None);
        let expr2: Vec<u8> = (reth, weth, dp, reth, U256::ZERO).abi_encode_params();
        assert_eq!(r2.data.as_ref(), expr2.as_slice());
    }

    /// Solidly legs encode per-pool: original Route (Shadow/Etherex/
    /// Equalizer/leaf-Velodrome) -> sentinel 24, Velodrome Route with
    /// factory -> sentinel 15/16. Chain fallback must not override the
    /// per-pool shape (Sonic Shadow+Equalizer coexist on one chain).
    #[test]
    fn solidly_legs_encode_per_pool_route_shape() {
        let (a, b) = (addr(0x01), addr(0x02));
        let (orig_pool, velo_pool) = (addr(0x20), addr(0x21));
        let (orig_router, velo_router, factory) = (addr(0x30), addr(0x31), addr(0x32));
        let mut pool_exec = HashMap::new();
        pool_exec.insert(orig_pool, PoolExec {
            solidly: Some((Some(orig_router), Some(factory), false)), ..Default::default()
        });
        pool_exec.insert(velo_pool, PoolExec {
            solidly: Some((Some(velo_router), Some(factory), true)), ..Default::default()
        });
        let ctx = ExecContext {
            pool_exec,
            sky_exec: HashMap::new(),
            v4_keys: HashMap::new(),
            v3_router: addr(0x77),
            v4_pm: addr(0x99),
            // Chain fallback present: per-pool shape must still win.
            velo_v2: Some((addr(0x40), addr(0x41))),
            cl_exec: HashMap::new(),
        };
        let pool_info = HashMap::from([
            (orig_pool, (DexType::VelodromeV2Volatile, 0)),
            (velo_pool, (DexType::VelodromeV2Stable, 0)),
        ]);
        let cycle = vec![
            TradeInstruction { pool_id: orig_pool, token_in: TokenId::evm(a),
                token_out: TokenId::evm(b), amount_in: U256::from(1_000u64), amount_out: U256::ZERO },
            TradeInstruction { pool_id: velo_pool, token_in: TokenId::evm(b),
                token_out: TokenId::evm(a), amount_in: U256::ZERO, amount_out: U256::ZERO },
        ];
        let cd = ctx.encode_cycle_calldata(&cycle, &pool_info, 4_000_000_000, TokenId::evm(a), U256::ZERO);
        let decoded = IArbitrageRouter::multicallCall::abi_decode(&cd).unwrap();
        let targets: Vec<Address> = decoded.calls.iter().map(|c| c.target).collect();
        // TAKE seed, sentinel 24 (original), sentinel 15 (velo dynamic).
        assert_eq!(targets, vec![take_sentinel(), sentinel(24), sentinel(15)]);
        let exp: Vec<u8> = (orig_router, a, b, false, U256::ZERO, U256::from(4_000_000_000u64)).abi_encode_params();
        assert_eq!(decoded.calls[1].data.as_ref(), exp.as_slice());
    }

    /// Dragon kind assignment for Batch-3 leg types: Curve=10,
    /// Balancer=11, V3Router02=12 (no-deadline), Slipstream/Ramses=13,
    /// Solidly original=3, SolidlyVelo=9. Unknown Solidly router fails
    /// closed (None), never a sibling fork's router.
    #[test]
    fn dragon_kinds_for_batch3_legs() {
        use crate::pools::curve::CurvePool;
        use crate::pools::balancer::BalancerPool;
        use crate::pools::uniswap_v3::UniswapV3Pool;
        use crate::pools::velodrome_v2_volatile::VelodromeV2VolatilePool;
        let (a, b) = (addr(0x01), addr(0x02));
        let mk_cycle = |pool_id: Address| vec![
            TradeInstruction { pool_id, token_in: TokenId::evm(a),
                token_out: TokenId::evm(b), amount_in: U256::from(1_000u64), amount_out: U256::ZERO },
            TradeInstruction { pool_id, token_in: TokenId::evm(b),
                token_out: TokenId::evm(a), amount_in: U256::ZERO, amount_out: U256::ZERO },
        ];
        let kind_of = |pools: &[AnyPool]| -> u8 {
            let cd = encode_dragon_cycle_calldata(
                &mk_cycle(pools[0].metadata().id), pools, Chain::Sonic,
                TokenId::evm(a), 4_000_000_000).expect("dragon encode");
            let decoded = IDragonArbExecutor::executeCyclePrefundedCall::abi_decode(&cd).unwrap();
            decoded.legs[0].kind
        };
        // Curve
        let curve = AnyPool::Curve(CurvePool::new(
            Chain::Monad, addr(0x50), a, b, 18, 18, U256::ZERO, U256::ZERO, 100, 0));
        assert_eq!(kind_of(&[curve]), 10);
        // Balancer
        let bal = AnyPool::Balancer(BalancerPool::new(
            Chain::Sonic, addr(0x52), alloy::primitives::B256::ZERO, addr(0x51),
            a, b, 18, 18, U256::ZERO, U256::ZERO, U256::ZERO, U256::ZERO, U256::ZERO));
        assert_eq!(kind_of(&[bal]), 11);
        // V3 SwapRouter02 (per-pool router, not deadline-listed)
        let v3 = AnyPool::UniswapV3(UniswapV3Pool::new(
            Chain::Ink, addr(0x53), a, b, 18, 18, U256::ZERO, 0, 0, 3000)
            .with_router(addr(0x60)));
        assert_eq!(kind_of(&[v3]), 12);
        // Ramses-lineage V3 (tickSpacing quoter + router)
        let ramses = AnyPool::UniswapV3(UniswapV3Pool::new(
            Chain::Sonic, addr(0x54), a, b, 18, 18, U256::ZERO, 0, 0, 3000)
            .with_quote_key(50).with_quote_by_tick_spacing().with_router(addr(0x61)));
        assert_eq!(kind_of(&[ramses]), 13);
        // Solidly original vs Velodrome shape
        let orig = AnyPool::VelodromeV2Volatile(VelodromeV2VolatilePool::new(
            Chain::Sonic, addr(0x55), a, b, 18, 18, U256::ZERO, U256::ZERO, 3000)
            .with_exec(Some(addr(0x62)), Some(addr(0x63)), false));
        assert_eq!(kind_of(&[orig]), 3);
        let velo = AnyPool::VelodromeV2Volatile(VelodromeV2VolatilePool::new(
            Chain::Base, addr(0x56), a, b, 18, 18, U256::ZERO, U256::ZERO, 3000)
            .with_exec(Some(addr(0x64)), Some(addr(0x65)), true));
        assert_eq!(kind_of(&[velo]), 9);
        // Unknown Solidly router on Sonic: fail closed.
        let unknown = AnyPool::VelodromeV2Volatile(VelodromeV2VolatilePool::new(
            Chain::Sonic, addr(0x57), a, b, 18, 18, U256::ZERO, U256::ZERO, 3000));
        assert!(encode_dragon_cycle_calldata(
            &mk_cycle(addr(0x57)), &[unknown], Chain::Sonic,
            TokenId::evm(a), 4_000_000_000).is_none());
    }

    /// Regression (sized-execution 0 on V4 chains): the loop solver seeds
    /// only leg 0, so a has_v4 cycle's later non-V4 legs carry
    /// amount_in == 0. They must encode DYNAMIC (sentinel 3), not
    /// fixed-0 (sentinel 5) — the router skips fixed amountIn == 0,
    /// breaking the chain and reverting empty at the WETH settle.
    #[test]
    fn v4_cycle_zero_amount_leg_encodes_dynamic_not_fixed_zero() {
        let (weth, alt) = (addr(0x01), addr(0x02));
        let (v4_pool, v3_pool, pm) = (addr(0x10), addr(0x11), addr(0x99));
        let ctx = ExecContext {
            pool_exec: HashMap::new(),
            sky_exec: HashMap::new(),
            v4_keys: HashMap::from([(v4_pool, V4Key {
                currency0: weth, currency1: alt, fee: 3000,
                tick_spacing: 60, hooks: Address::ZERO,
            })]),
            v3_router: addr(0x77),
            v4_pm: pm,
            velo_v2: None,
            cl_exec: HashMap::new(),
        };
        let pool_info = HashMap::from([
            (v4_pool, (DexType::UniswapV4, 0)),
            (v3_pool, (DexType::UniswapV3, 3000)),
        ]);
        let cycle = vec![
            TradeInstruction {
                pool_id: v4_pool, token_in: TokenId::evm(weth),
                token_out: TokenId::evm(alt),
                amount_in: U256::from(1_000u64), amount_out: U256::ZERO,
            },
            TradeInstruction {
                pool_id: v3_pool, token_in: TokenId::evm(alt),
                token_out: TokenId::evm(weth),
                amount_in: U256::ZERO, amount_out: U256::ZERO,
            },
        ];
        let cd = ctx.encode_cycle_calldata(
            &cycle, &pool_info, 4_000_000_000, TokenId::evm(weth), U256::ZERO);
        let decoded = IArbitrageRouter::multicallCall::abi_decode(&cd).unwrap();
        let targets: Vec<Address> = decoded.calls.iter().map(|c| c.target).collect();
        assert_eq!(targets, vec![pm, swap_v3_sentinel()]);
    }

    /// build_sky_exec maps AaveAToken/RocketReth to executable variants and
    /// keeps RateOnly (cbETH) detection-only.
    #[test]
    fn build_sky_exec_maps_aave_rocket_and_rateonly() {
        let mk = |kind: LinearKind, t0: Address, t1: Address| {
            AnyPool::Linear(LinearPool::new(
                Chain::Ethereum, t0, kind, LinearRateSource::Fixed, t0, t1, 18, 18, [true, true],
            ))
        };
        let pools = vec![
            mk(LinearKind::AaveAToken { pool: addr(0xaa) }, addr(0xbb), addr(0xcc)),
            mk(
                LinearKind::RocketReth { deposit_pool: addr(0x11), settings: addr(0x22) },
                addr(0xdd), addr(0xee),
            ),
            mk(LinearKind::RateOnly, addr(0x33), addr(0xee)),
        ];
        let m = build_sky_exec(&pools);
        assert!(matches!(
            m.get(&sky_pair_key(addr(0xbb), addr(0xcc))),
            Some(SkyExec::Aave { pool, atoken, underlying, .. })
                if *pool == addr(0xaa) && *atoken == addr(0xbb) && *underlying == addr(0xcc)
        ));
        assert!(matches!(
            m.get(&sky_pair_key(addr(0xdd), addr(0xee))),
            Some(SkyExec::RocketReth { reth, weth, deposit_pool, .. })
                if *reth == addr(0xdd) && *weth == addr(0xee) && *deposit_pool == addr(0x11)
        ));
        assert!(matches!(
            m.get(&sky_pair_key(addr(0x33), addr(0xee))),
            Some(SkyExec::Psm)
        ));
    }

    /// build_sky_exec maps Psm3/Comet/LstMint to executable variants and
    /// the leaf encoders target sentinels 27/28/29.
    #[test]
    fn build_sky_exec_maps_psm3_comet_lst_mint() {
        let mk = |kind: LinearKind, t0: Address, t1: Address| {
            AnyPool::Linear(LinearPool::new(
                Chain::Base, t0, kind, LinearRateSource::Fixed, t0, t1, 18, 6, [true, true],
            ))
        };
        let pools = vec![
            mk(LinearKind::Psm3 { psm: addr(0x50) }, addr(0x51), addr(0x52)),
            mk(LinearKind::Comet, addr(0x53), addr(0x52)),
            mk(LinearKind::LstMint { minter: Address::ZERO }, addr(0x54), addr(0x55)),
        ];
        let m = build_sky_exec(&pools);
        assert!(matches!(
            m.get(&sky_pair_key(addr(0x51), addr(0x52))),
            Some(SkyExec::Psm3 { psm, token0, token1, .. })
                if *psm == addr(0x50) && *token0 == addr(0x51) && *token1 == addr(0x52)
        ));
        assert!(matches!(
            m.get(&sky_pair_key(addr(0x53), addr(0x52))),
            Some(SkyExec::Comet { comet, base, .. })
                if *comet == addr(0x53) && *base == addr(0x52)
        ));
        assert!(matches!(
            m.get(&sky_pair_key(addr(0x54), addr(0x55))),
            Some(SkyExec::LstMint { lst, weth, minter, .. })
                if *lst == addr(0x54) && *weth == addr(0x55) && minter.is_zero()
        ));
        assert_eq!(enc_psm3(addr(0x50), addr(0x51), addr(0x52), None).target, sentinel(27));
        assert_eq!(enc_comet(addr(0x53), addr(0x52), addr(0x52), None).target, sentinel(28));
        assert_eq!(
            enc_lst_mint(addr(0x54), addr(0x55), Address::ZERO, addr(0x55), None).target,
            sentinel(29)
        );
    }
}

// ---------------------------------------------------------------------------
// DragonArbExecutor encoding (PM-less chains: BSC/Avalanche/Mantle/Kaia...)
// ---------------------------------------------------------------------------

sol! {
    interface IDragonArbExecutor {
        struct DragonLeg {
            uint8 kind;
            address router;
            address tokenIn;
            address tokenOut;
            uint24 fee;
            bytes data;
        }
        function executeCyclePrefunded(
            DragonLeg[] calldata legs,
            address profitToken,
            uint256 minOut,
            uint256 deadline
        ) external returns (uint256 out);
    }
}

/// Dragon CREATE bytecode from artifact JSON; constructor arg is the
/// wrapped native (wkaia/WBNB/WAVAX...).
pub fn dragon_init_code_from_artifact(artifact_path: &str, chain: Chain) -> Result<Vec<u8>, String> {
    let raw = std::fs::read_to_string(artifact_path)
        .map_err(|e| format!("read artifact {artifact_path}: {e}"))?;
    let v: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("parse artifact json: {e}"))?;
    // Guard against a stale artifact: the REVM Dragon validation path calls
    // executeCyclePrefunded, which older Dragon builds (pre-Kind-expansion)
    // do not have. Injecting one silently reverts every sized call
    // (0/768 executed, gross/net 0 — indistinguishable from a real zero),
    // so refuse it here and let the caller fall back loudly instead.
    let has_prefunded = v["abi"].as_array().is_some_and(|abi| {
        abi.iter().any(|e| {
            e["type"].as_str() == Some("function")
                && e["name"].as_str() == Some("executeCyclePrefunded")
        })
    });
    if !has_prefunded {
        return Err(format!(
            "stale Dragon artifact {artifact_path}: ABI has no executeCyclePrefunded \
             (rebuild contracts/out/DragonArbExecutor.sol/DragonArbExecutor.json)"
        ));
    }
    let hex = v["bytecode"]["object"].as_str().ok_or("artifact missing bytecode.object")?;
    let creation = alloy::hex::decode(hex.trim_start_matches("0x"))
        .map_err(|e| format!("decode bytecode hex: {e}"))?;
    Ok(router_init_code(&creation, constants::get_config(chain).weth))
}

/// Encode a cycle as DragonArbExecutor `executeCyclePrefunded` calldata.
/// Returns None if any leg kind has no Dragon branch (fail closed).
/// Kinds: 0 V2, 1 V3 (deadline params, Pancake-style), 2 KlaySwap,
/// 3 Solidly (original Route), 4 LiquidityBook, 5 Fluid, 6 InfinityCLAMM,
/// 7 Aave, 8 RocketRETH, 9 SolidlyVelo (Velodrome Route, data=factory),
/// 10 Curve, 11 Balancer, 12 V3Router02 (no-deadline params),
/// 13 Slipstream/Ramses tickSpacing, 14 CamelotV2, 15 Algebra, 16 Metric. Kinds 5-8
/// and 10-11 carry the same sentinel payload bytes as the
/// ArbitrageRouter legs (dynamic amount).
pub fn encode_dragon_cycle_calldata(
    cycle: &[TradeInstruction],
    pools: &[AnyPool],
    chain: Chain,
    profit_token: TokenId,
    deadline: u64,
) -> Option<Vec<u8>> {
    let by_id: HashMap<Address, &AnyPool> = pools.iter().map(|p| (p.metadata().id, p)).collect();
    let pool_exec = build_pool_exec(pools);
    let sky_exec = build_sky_exec(pools);
    let zero24 = alloy::primitives::Uint::<24, 1>::ZERO;
    let mut legs = Vec::with_capacity(cycle.len());
    for leg in cycle {
        let pool = by_id.get(&leg.pool_id)?;
        let meta = pool.metadata();
        let token_in = leg.token_in.as_evm().ok()?;
        let token_out = leg.token_out.as_evm().ok()?;
        let dl = match meta.dex_type {
            DexType::UniswapV2 => {
                let router = pool_exec.get(&leg.pool_id).and_then(|e| e.router)
                    .unwrap_or_else(|| constants::uniswap_v2_router(chain));
                IDragonArbExecutor::DragonLeg {
                    // Camelot-style routers (HyperSwap) need Kind 14; the
                    // stock V2 call would revert on ABI mismatch.
                    kind: if constants::is_camelot_v2_router(router) { 14 } else { 0 },
                    router,
                    tokenIn: token_in, tokenOut: token_out, fee: zero24, data: Bytes::new(),
                }
            }
            DexType::UniswapV3 if matches!(pool, AnyPool::UniswapV3(v) if v.quote_by_tick_spacing) => {
                // Ramses-lineage: tickSpacing-keyed router (kind 13).
                // Router unknown -> fail closed.
                let AnyPool::UniswapV3(v) = pool else { return None };
                IDragonArbExecutor::DragonLeg {
                    kind: 13,
                    router: v.router?,
                    tokenIn: token_in, tokenOut: token_out,
                    fee: alloy::primitives::Uint::<24, 1>::from(v.quote_key),
                    data: Bytes::new(),
                }
            }
            DexType::UniswapV3 => {
                let router = pool_exec.get(&leg.pool_id).and_then(|e| e.router)
                    .unwrap_or_else(|| constants::uniswap_v3_router(chain));
                // Deadline-params routers (Pancake SmartRouter lineage) use
                // kind 1; SwapRouter02 (no deadline) uses kind 12. The two
                // exactInputSingle selectors differ — encoding the wrong
                // form reverts. Chain-default routers with no per-pool
                // override: Kaia/Kairos (DragonSwap) and BSC testnet
                // (Pancake) are deadline-form; the rest are SwapRouter02.
                let deadline_form = if pool_exec.get(&leg.pool_id).and_then(|e| e.router).is_some() {
                    constants::is_deadline_v3_router(router)
                } else {
                    matches!(chain, Chain::Kaia | Chain::KaiaKairos | Chain::BscTestnet)
                };
                IDragonArbExecutor::DragonLeg {
                    kind: if deadline_form { 1 } else { 12 },
                    router,
                    tokenIn: token_in, tokenOut: token_out,
                    fee: alloy::primitives::Uint::<24, 1>::from(meta.fee_ppm), data: Bytes::new(),
                }
            }
            DexType::VelodromeSlipstream => {
                // Aero/Velodrome Slipstream: tickSpacing-keyed router
                // (Dragon kind 13, same form as Ramses CL). Router is
                // resolved per pool by factory; unknown -> fail closed,
                // never a chain-default substitute.
                let AnyPool::VelodromeSlipstream(s) = pool else { return None };
                IDragonArbExecutor::DragonLeg {
                    kind: 13,
                    router: s.router?,
                    tokenIn: token_in, tokenOut: token_out,
                    fee: alloy::primitives::Uint::<24, 1>::from(s.tick_spacing as u32),
                    data: Bytes::new(),
                }
            }
            DexType::KlaySwap => {
                let AnyPool::KlaySwap(ks) = pool else { return None };
                IDragonArbExecutor::DragonLeg {
                    kind: 2, router: leg.pool_id,
                    tokenIn: ks.onchain_token(token_in)?,
                    tokenOut: ks.onchain_token(token_out)?,
                    fee: zero24, data: Bytes::new(),
                }
            }
            DexType::VelodromeV2Volatile | DexType::VelodromeV2Stable => {
                let stable = matches!(meta.dex_type, DexType::VelodromeV2Stable);
                let fee = alloy::primitives::Uint::<24, 1>::from(if stable { 1u32 } else { 0u32 });
                // Per-pool routing first (Sonic Shadow+Equalizer coexist);
                // chain fallbacks: solidly_router (Kava Equilibre, original
                // Route) and velodrome_v2_router (OP/Ink/Soneium, factory
                // Route) for subgraph-discovered pools.
                match pool_exec.get(&leg.pool_id).and_then(|e| e.solidly) {
                    Some((Some(router), factory, true)) => {
                        let factory = factory.or_else(|| constants::velodrome_v2_router(chain).map(|(_, f)| f))?;
                        IDragonArbExecutor::DragonLeg {
                            kind: 9, router, tokenIn: token_in, tokenOut: token_out, fee,
                            data: (factory,).abi_encode_params().into(),
                        }
                    }
                    Some((Some(router), _, false)) => IDragonArbExecutor::DragonLeg {
                        kind: 3, router, tokenIn: token_in, tokenOut: token_out, fee,
                        data: Bytes::new(),
                    },
                    _ => {
                        if let Some(router) = constants::solidly_router(chain) {
                            IDragonArbExecutor::DragonLeg {
                                kind: 3, router, tokenIn: token_in, tokenOut: token_out, fee,
                                data: Bytes::new(),
                            }
                        } else if let Some((router, factory)) = constants::velodrome_v2_router(chain) {
                            IDragonArbExecutor::DragonLeg {
                                kind: 9, router, tokenIn: token_in, tokenOut: token_out, fee,
                                data: (factory,).abi_encode_params().into(),
                            }
                        } else {
                            return None;
                        }
                    }
                }
            }
            DexType::Curve => {
                let (tok0, idx, crypto) = pool_exec.get(&leg.pool_id).and_then(|e| e.curve)?;
                let call = enc_curve(leg.pool_id, tok0, idx, crypto, token_in, None);
                IDragonArbExecutor::DragonLeg {
                    kind: 10, router: leg.pool_id, tokenIn: token_in, tokenOut: token_out,
                    fee: alloy::primitives::Uint::<24, 1>::from(if crypto { 1u32 } else { 0u32 }),
                    data: call.data,
                }
            }
            DexType::Balancer => {
                // Balancer V3 (Permit2 router) has no Dragon branch yet.
                let exec = pool_exec.get(&leg.pool_id)?;
                if exec.balancer_v3.is_some() { return None; }
                let call = enc_balancer(exec.balancer, token_in, token_out, None, deadline)?;
                IDragonArbExecutor::DragonLeg {
                    kind: 11, router: exec.balancer.map(|(v, _)| v).unwrap_or(Address::ZERO),
                    tokenIn: token_in, tokenOut: token_out, fee: zero24, data: call.data,
                }
            }
            DexType::LiquidityBook => {
                let AnyPool::LiquidityBook(lb) = pool else { return None };
                let version = lb_router_version(lb.factory)?;
                IDragonArbExecutor::DragonLeg {
                    kind: 4, router: lb.router, tokenIn: token_in, tokenOut: token_out,
                    fee: alloy::primitives::Uint::<24, 1>::from(
                        (lb.bin_step as u32) | ((version as u32) << 16)),
                    data: Bytes::new(),
                }
            }
            DexType::Fluid => {
                let exec = pool_exec.get(&leg.pool_id).and_then(|e| e.fluid)?;
                let call = enc_fluid(leg.pool_id, &exec, token_in, token_out, None);
                IDragonArbExecutor::DragonLeg {
                    kind: 5, router: leg.pool_id, tokenIn: token_in, tokenOut: token_out,
                    fee: zero24, data: call.data,
                }
            }
            DexType::PancakeInfinity => {
                let exec = pool_exec.get(&leg.pool_id).and_then(|e| e.infinity)?;
                let call = enc_infinity(&exec, token_in, None);
                IDragonArbExecutor::DragonLeg {
                    kind: 6, router: exec.vault, tokenIn: token_in, tokenOut: token_out,
                    fee: zero24, data: call.data,
                }
            }
            DexType::Linear => {
                let key = sky_pair_key(token_in, token_out);
                match sky_exec.get(&key) {
                    Some(SkyExec::Aave { pool, atoken, underlying, atomic })
                        if atomic[usize::from(token_in != *atoken)] =>
                    {
                        let call = enc_aave(*pool, *atoken, *underlying, token_in, None);
                        IDragonArbExecutor::DragonLeg {
                            kind: 7, router: *pool, tokenIn: token_in, tokenOut: token_out,
                            fee: zero24, data: call.data,
                        }
                    }
                    Some(SkyExec::RocketReth { reth, weth, deposit_pool, atomic })
                        if atomic[usize::from(token_in != *reth)] =>
                    {
                        let call = enc_rocket_reth(*reth, *weth, *deposit_pool, token_in, None);
                        IDragonArbExecutor::DragonLeg {
                            kind: 8, router: *deposit_pool, tokenIn: token_in, tokenOut: token_out,
                            fee: zero24, data: call.data,
                        }
                    }
                    Some(SkyExec::Psm3 { psm, token0, atomic, .. })
                        if atomic[usize::from(token_in != *token0)] =>
                    {
                        let call = enc_psm3(*psm, token_in, token_out, None);
                        IDragonArbExecutor::DragonLeg {
                            kind: 16, router: *psm, tokenIn: token_in, tokenOut: token_out,
                            fee: zero24, data: call.data,
                        }
                    }
                    Some(SkyExec::Comet { comet, base, atomic })
                        if atomic[usize::from(token_in != *comet)] =>
                    {
                        let call = enc_comet(*comet, *base, token_in, None);
                        IDragonArbExecutor::DragonLeg {
                            kind: 17, router: *comet, tokenIn: token_in, tokenOut: token_out,
                            fee: zero24, data: call.data,
                        }
                    }
                    Some(SkyExec::LstMint { lst, weth, minter, atomic })
                        if atomic[usize::from(token_in != *lst)] =>
                    {
                        let call = enc_lst_mint(*lst, *weth, *minter, token_in, None);
                        IDragonArbExecutor::DragonLeg {
                            kind: 18, router: *lst, tokenIn: token_in, tokenOut: token_out,
                            fee: zero24, data: call.data,
                        }
                    }
                    Some(SkyExec::WrappedNative { wrapped, atomic })
                        if atomic[usize::from(token_in != *wrapped)] =>
                    {
                        let call = enc_wrapped_native(*wrapped, token_in, None);
                        IDragonArbExecutor::DragonLeg {
                            kind: 20, router: *wrapped, tokenIn: token_in, tokenOut: token_out,
                            fee: zero24, data: call.data,
                        }
                    }
                    Some(SkyExec::LstStake { lst, weth, staking, mode, atomic })
                        if atomic[usize::from(token_in != *lst)] =>
                    {
                        let call = enc_lst_stake(*lst, *weth, *staking, *mode, token_in, None);
                        IDragonArbExecutor::DragonLeg {
                            kind: 21, router: *lst, tokenIn: token_in, tokenOut: token_out,
                            fee: zero24, data: call.data,
                        }
                    }
                    _ => return None,
                }
            }
            DexType::Algebra => {
                let exec = pool_exec.get(&leg.pool_id).and_then(|e| e.algebra)?;
                let call = enc_algebra(&exec, token_in, token_out, None, deadline);
                IDragonArbExecutor::DragonLeg {
                    kind: 15, router: exec.router, tokenIn: token_in, tokenOut: token_out,
                    fee: zero24, data: call.data,
                }
            }
            DexType::Metric => {
                let exec = pool_exec.get(&leg.pool_id).and_then(|e| e.metric)?;
                let call = enc_metric(&exec, leg.pool_id, token_in, token_out, None, deadline);
                IDragonArbExecutor::DragonLeg {
                    kind: 16, router: exec.router, tokenIn: token_in, tokenOut: token_out,
                    fee: zero24, data: call.data,
                }
            }
            _ => return None,
        };
        legs.push(dl);
    }
    let profit = profit_token.as_evm().ok()?;
    Some(IDragonArbExecutor::executeCyclePrefundedCall {
        legs, profitToken: profit, minOut: U256::ZERO, deadline: U256::from(deadline),
    }.abi_encode())
}
