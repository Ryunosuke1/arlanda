//! Calldata encoding + execution-metadata layer for the arbitrage binary.
//!
//! This module was extracted verbatim from `main.rs` (behaviour-preserving
//! relocation — no logic changes). It owns the V4 flash-accounting router
//! interface (`IArbitrageRouter`), the swap-leg sentinel addresses, the per-DEX
//! `Call3` encoders, the per-route execution-metadata lookups
//! (`PoolExec`/`SkyExec`/`V4Key` + their builders and `OnceLock` globals), and
//! the three whole-multicall encoders (`encode_cycle_calldata`,
//! `encode_mpo_dag`, `encode_merged_cycles`). It also keeps a few small RPC/util
//! helpers used by the submit + diagnostics paths.

use arlanda::{ArlandaError, Chain, TradeInstruction, constants};
use arlanda::pool::DexType;
use arlanda::token_id::TokenId;
use alloy::primitives::{Address, U256, Bytes, TxKind};
use alloy::rpc::types::{TransactionRequest, TransactionInput};
use alloy::sol;
use alloy::sol_types::{SolCall, SolValue};
use alloy::providers::Provider;
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Arbitrage Router Interface (Uniswap V4 flash accounting)
// ---------------------------------------------------------------------------
// The contract uses V4 PoolManager flash accounting:
//   1. take() tokens from the first pool in the callback
//   2. swap through intermediate pools
//   3. settle() back — the net delta must be >= 0
// Profit = what remains after settling.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// DEX swap interfaces
// ---------------------------------------------------------------------------

sol! {
    interface IUniswapV2Router {
        function swapExactTokensForTokens(
            uint256 amountIn,
            uint256 amountOutMin,
            address[] calldata path,
            address to,
            uint256 deadline
        ) external returns (uint256[] memory amounts);
    }
}

sol! {
    struct ExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        uint24 fee;
        address recipient;
        uint256 deadline;
        uint256 amountIn;
        uint256 amountOutMin;
        uint160 sqrtPriceLimitX96;
    }

    interface IUniswapV3Router {
        function exactInputSingle(ExactInputSingleParams calldata params)
            external payable returns (uint256 amountOut);
    }
}

// ERC20 minimal interface (approve + balanceOf for post-submission verification)
sol! {
    interface IERC20 {
        function approve(address spender, uint256 amount) external returns (bool);
        function balanceOf(address account) external view returns (uint256);
    }
}

// ---------------------------------------------------------------------------
// Arbitrage Router Interface (Uniswap V4 flash accounting)
// ---------------------------------------------------------------------------

sol! {
    /// Multicall3-style interface.
    /// The contract wraps all calls in Uniswap V4 flash accounting.
    #[sol(rpc)]
    interface IArbitrageRouter {
        struct Call3 {
            address target;
            bytes data;
        }

        function multicall(
            Call3[] calldata calls,
            address profitToken,
            uint256 minProfit
        ) external payable returns (uint256 profit);
    }
}

// ---------------------------------------------------------------------------
// DragonArbExecutor (V4-independent V2/V3 cycle executor — Kaia/DragonSwap)
// ---------------------------------------------------------------------------
sol! {
    #[sol(rpc)]
    interface IDragonArbExecutor {
        struct Leg {
            uint8 kind; // 0 V2,1 V3,2 KlaySwap,3 Solidly,4 LiquidityBook,
                        // 5 Fluid,6 InfinityCLAMM,7 Aave,8 RocketRETH
            address router;
            address tokenIn;
            address tokenOut;
            uint24 fee;       // V3 tier / Solidly stable / LB binStep|version<<16
            bytes data;       // sentinel payload for kinds 5-8, else empty
        }
        function executeCycle(
            Leg[] calldata legs,
            uint256 startAmount,
            address profitToken,
            uint256 minOut,
            uint256 deadline
        ) external returns (uint256 out);
        function executeCycleFlash(
            Leg[] calldata legs,
            address flashPair,
            uint256 borrowAmount,
            address profitToken,
            uint256 minProfit,
            uint256 deadline
        ) external;
        function executeCycleFlashV3(
            Leg[] calldata legs,
            address flashPool,
            uint256 borrowAmount,
            address profitToken,
            uint256 minProfit,
            uint256 deadline
        ) external;
    }
}

/// Sentinel address: target == THIS means "take tokens from V4".
/// The contract will call poolManager.take(currency, address(this), amount).
/// Chain-aware Uniswap V3 SwapRouter02 address, set once at startup from CHAIN.
/// Encoded into V3 swap calldata so `ArbitrageRouter._execV3Swap` calls the
/// right router per chain (Sepolia vs mainnet).
pub(crate) static V3_ROUTER: std::sync::OnceLock<Address> = std::sync::OnceLock::new();
pub(crate) fn v3_router() -> Address {
    V3_ROUTER.get().copied().unwrap_or_else(|| constants::uniswap_v3_router(Chain::Ethereum))
}

/// Chain-aware Uniswap V4 PoolManager, set once at startup from CHAIN. The V4
/// swap-leg target must equal the deployed router's poolManager.
pub(crate) static V4_PM: std::sync::OnceLock<Address> = std::sync::OnceLock::new();
pub(crate) fn v4_pool_manager() -> Address {
    V4_PM.get().copied().unwrap_or_else(|| constants::uniswap_v4_pool_manager(Chain::Ethereum))
}

pub(crate) fn take_sentinel() -> Address {
    let mut b = [0u8; 20];
    b[19] = 1;
    Address::new(b)
}

/// Sentinel for dynamic-amount V2-style swap: the contract reads
/// `balanceOf(this, tokenIn)` at execution time and swaps the full balance.
/// data layout: abi.encode(router, tokenIn, tokenOut, deadline).
pub(crate) fn swap_v2_sentinel() -> Address {
    let mut b = [0u8; 20];
    b[19] = 2;
    Address::new(b)
}

/// Sentinel for dynamic-amount V3-style swap. Same dynamic balanceOf semantics.
/// data layout: abi.encode(router, tokenIn, tokenOut, fee, deadline).
pub(crate) fn swap_v3_sentinel() -> Address {
    let mut b = [0u8; 20];
    b[19] = 3;
    Address::new(b)
}

/// Sentinel for fixed-amount V2 swap. data = (router, tokenIn, tokenOut, amountIn, deadline).
pub(crate) fn swap_v2_fixed_sentinel() -> Address {
    let mut b = [0u8; 20];
    b[19] = 4;
    Address::new(b)
}

/// Sentinel for fixed-amount V3 swap. data = (router, tokenIn, tokenOut, fee, amountIn, deadline).
pub(crate) fn swap_v3_fixed_sentinel() -> Address {
    let mut b = [0u8; 20];
    b[19] = 5;
    Address::new(b)
}

/// Sentinel for a Balancer V2 swap via the Vault. One sentinel covers both
/// variants: data = (vault, poolId, tokenIn, tokenOut, amountIn, deadline) where
/// amountIn == 0 means dynamic (swap the full current balanceOf(tokenIn)).
pub(crate) fn swap_balancer_sentinel() -> Address {
    let mut b = [0u8; 20];
    b[19] = 6;
    Address::new(b)
}

/// Encode a Balancer V2 swap leg as a SWAP_BALANCER `Call3`. `amount_in = None`
/// → dynamic (contract reads balanceOf at exec time); `Some(a)` → fixed `a`.
/// Returns None if the pool carries no (vault, poolId).
pub(crate) fn encode_balancer_swap_call(
    balancer: Option<(Address, alloy::primitives::B256)>,
    token_in: Address,
    token_out: Address,
    amount_in: Option<U256>,
    block_deadline: u64,
) -> Option<IArbitrageRouter::Call3> {
    let (vault, pool_id) = balancer?;
    let amount = amount_in.unwrap_or(U256::ZERO);
    let data: Vec<u8> = (
        vault,
        pool_id,
        token_in,
        token_out,
        amount,
        U256::from(block_deadline),
    ).abi_encode_params();
    Some(IArbitrageRouter::Call3 {
        target: swap_balancer_sentinel(),
        data: data.into(),
    })
}

pub(crate) fn swap_v3_deadline_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 10; Address::new(b) }
pub(crate) fn swap_curve_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 7; Address::new(b) }
pub(crate) fn swap_curve_crypto_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 14; Address::new(b) }
pub(crate) fn swap_erc4626_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 8; Address::new(b) }
pub(crate) fn swap_wrap_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 9; Address::new(b) }
pub(crate) fn swap_litepsm_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 11; Address::new(b) }
pub(crate) fn swap_daiusds_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 12; Address::new(b) }
pub(crate) fn swap_balancer_v3_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 13; Address::new(b) }
pub(crate) fn swap_slipstream_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 17; Address::new(b) }
pub(crate) fn swap_slipstream_fixed_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 18; Address::new(b) }

/// Encode a Slipstream CL swap leg — keyed by `tickSpacing` (not fee),
/// routed via the SwapRouter of THIS pool's CLFactory (per-pool; a chain
/// can run several factory generations). Mirrors `executor::enc_slipstream`
/// / the router's `_execSlipstreamSwap` decode. `amount_in = None` → dynamic.
pub(crate) fn encode_slipstream_call(router: Address, token_in: Address, token_out: Address, tick_spacing: i32, amount_in: Option<U256>, block_deadline: u64) -> IArbitrageRouter::Call3 {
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
/// Aave V3 supply/withdraw (updated ArbitrageRouter required; see executor.rs).
pub(crate) fn swap_aave_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 22; Address::new(b) }
/// Rocket Pool rETH mint/burn via native-ETH value legs.
pub(crate) fn swap_rocket_reth_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 23; Address::new(b) }
pub(crate) fn swap_velo_v2_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 15; Address::new(b) }
pub(crate) fn swap_velo_v2_fixed_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 16; Address::new(b) }
/// Original Solidly / Ramses-lineage (Route without factory), sentinel 24.
pub(crate) fn swap_solidly_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 24; Address::new(b) }
/// Camelot-style V2 (HyperSwap): (router, tokenIn, tokenOut, amountIn, deadline), 0 = dynamic.
pub(crate) fn swap_camelot_v2_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 25; Address::new(b) }
/// Algebra CL swap, sentinel 26 (see arlanda::executor::enc_algebra).
pub(crate) fn swap_algebra_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 26; Address::new(b) }
/// Spark PSM3 swapExactIn, sentinel 27 (see arlanda::executor::enc_psm3).
pub(crate) fn swap_psm3_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 27; Address::new(b) }
/// Compound III Comet supply/withdraw, sentinel 28.
pub(crate) fn swap_comet_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 28; Address::new(b) }
/// LST primary mint (stETH/frxETH submit), sentinel 29.
pub(crate) fn swap_lst_mint_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 29; Address::new(b) }
/// Metric propAMM swap, sentinel 30 (see arlanda::executor::enc_metric).
pub(crate) fn swap_metric_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 30; Address::new(b) }
pub(crate) fn swap_wrapped_native_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 31; Address::new(b) }
pub(crate) fn swap_lst_stake_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 32; Address::new(b) }

/// Solidly leg encoder (mirrors executor.rs): Velodrome-style Route when
/// `route_with_factory`, else original Solidly sentinel 24. Returns None
/// when the router (or Velodrome factory) is unknown — fail closed.
pub(crate) fn encode_solidly_call(
    solidly: Option<(Option<Address>, Option<Address>, bool)>,
    token_in: Address,
    token_out: Address,
    stable: bool,
    amount_in: Option<U256>,
    block_deadline: u64,
) -> Option<IArbitrageRouter::Call3> {
    let (router, factory, route_with_factory) = solidly?;
    let router = router?;
    if route_with_factory {
        let factory = factory?;
        let (target, data) = match amount_in {
            Some(amt) => (swap_velo_v2_fixed_sentinel(),
                (router, token_in, token_out, stable, factory, amt, U256::from(block_deadline)).abi_encode_params()),
            None => (swap_velo_v2_sentinel(),
                (router, token_in, token_out, stable, factory, U256::from(block_deadline)).abi_encode_params()),
        };
        Some(IArbitrageRouter::Call3 { target, data: data.into() })
    } else {
        let data: Vec<u8> = (router, token_in, token_out, stable, amount_in.unwrap_or(U256::ZERO), U256::from(block_deadline)).abi_encode_params();
        Some(IArbitrageRouter::Call3 { target: swap_solidly_sentinel(), data: data.into() })
    }
}

/// Encode a Balancer V3 swap leg (Router-based, Permit2-funded). `amount_in =
/// None` → dynamic. Returns None if the pool carries no (router, pool).
pub(crate) fn encode_balancer_v3_call(rp: Option<(Address, Address)>, token_in: Address, token_out: Address, amount_in: Option<U256>, block_deadline: u64) -> Option<IArbitrageRouter::Call3> {
    let (router, pool) = rp?;
    let data: Vec<u8> = (
        router, pool, token_in, token_out, amount_in.unwrap_or(U256::ZERO), U256::from(block_deadline),
    ).abi_encode_params();
    Some(IArbitrageRouter::Call3 { target: swap_balancer_v3_sentinel(), data: data.into() })
}

/// How a Sky-family synthetic leg is executed (all Sky pools share id 0x0, so the
/// encoder resolves the leg by token pair, not pool id).
#[derive(Clone, Copy)]
pub(crate) enum SkyExec {
    /// ERC-4626 deposit (asset→shares) / redeem (shares→asset).
    Erc4626 { vault: Address, asset: Address, atomic: [bool; 2] },
    /// wstETH/weETH-style wrap (underlying→wrapper) / unwrap.
    Wrap { wrapper: Address, underlying: Address, atomic: [bool; 2] },
    /// Maker/Sky LitePSM 1:1 DAI↔gem (sellGem/buyGem).
    LitePsm { psm: Address, dai: Address, gem: Address },
    /// Sky DaiUsds 1:1 converter.
    DaiUsds { converter: Address, dai: Address, usds: Address },
    /// Aave V3 supply (underlying→aToken) / withdraw (aToken→underlying).
    Aave { pool: Address, atoken: Address, underlying: Address, atomic: [bool; 2] },
    /// Rocket Pool rETH mint (WETH→rETH) / burn (rETH→WETH).
    RocketReth { reth: Address, weth: Address, deposit_pool: Address, atomic: [bool; 2] },
    /// Spark PSM3 pair swap.
    Psm3 { psm: Address, token0: Address, token1: Address, atomic: [bool; 2] },
    /// Compound III Comet supply (base→comet) / withdraw (comet→base).
    Comet { comet: Address, base: Address, atomic: [bool; 2] },
    /// LST primary mint (WETH→lst only).
    LstMint { lst: Address, weth: Address, minter: Address, atomic: [bool; 2] },
    /// Wrapped-native wrap (native→wrapped) / unwrap.
    WrappedNative { wrapped: Address, atomic: [bool; 2] },
    /// LST/LRT primary stake (WETH→lst only, non-par rate).
    LstStake { lst: Address, weth: Address, staking: Address, mode: u8, atomic: [bool; 2] },
    /// Detection-only (cbETH RateOnly / unhandled PSM): never encoded.
    Psm,
}

pub(crate) fn encode_litepsm_call(psm: Address, dai: Address, gem: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (psm, dai, gem, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_litepsm_sentinel(), data: data.into() }
}

pub(crate) fn encode_daiusds_call(converter: Address, dai: Address, usds: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (converter, dai, usds, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_daiusds_sentinel(), data: data.into() }
}

/// Encode a Curve exchange leg. `tok0`/`idx` give the pool's token0 address and
/// the pair's real coin indices [idx0, idx1] (Tricrypto pairs aren't [0,1]).
/// `is_crypto` selects the uint256-index exchange. `amount_in = None` → dynamic.
pub(crate) fn encode_curve_swap_call(pool: Address, tok0: Address, idx: [u8; 2], is_crypto: bool, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    // uint256(0..2) is byte-identical to int128(0..2) in the ABI slot, so the
    // same data serves both the int128 (stable) and uint256 (crypto) exchange.
    let (i, j): (u64, u64) = if token_in == tok0 { (idx[0] as u64, idx[1] as u64) } else { (idx[1] as u64, idx[0] as u64) };
    let amount = amount_in.unwrap_or(U256::ZERO);
    let data: Vec<u8> = (pool, token_in, U256::from(i), U256::from(j), amount).abi_encode_params();
    let target = if is_crypto { swap_curve_crypto_sentinel() } else { swap_curve_sentinel() };
    IArbitrageRouter::Call3 { target, data: data.into() }
}

/// Encode an ERC-4626 deposit/redeem leg (direction inferred by the contract
/// from `token_in`). `amount_in = None` → dynamic.
pub(crate) fn encode_erc4626_call(vault: Address, asset: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (vault, asset, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_erc4626_sentinel(), data: data.into() }
}

/// Encode a wrap/unwrap leg (direction inferred from `token_in`). None → dynamic.
pub(crate) fn encode_wrap_call(wrapper: Address, underlying: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (wrapper, underlying, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_wrap_sentinel(), data: data.into() }
}

/// Encode an Aave V3 supply/withdraw leg: (pool, aToken, underlying, tokenIn,
/// amountIn). None → dynamic (withdraw = type(uint256).max on-chain; fixed
/// withdraw capped to aToken balance for scaled-rounding dust).
pub(crate) fn encode_aave_call(pool: Address, atoken: Address, underlying: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (pool, atoken, underlying, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_aave_sentinel(), data: data.into() }
}

/// Encode a Rocket Pool rETH mint/burn leg: (rETH, WETH, depositPool, tokenIn,
/// amountIn). None → dynamic.
pub(crate) fn encode_rocket_reth_call(reth: Address, weth: Address, deposit_pool: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (reth, weth, deposit_pool, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_rocket_reth_sentinel(), data: data.into() }
}

/// Encode a Spark PSM3 swap leg: (psm, tokenIn, tokenOut, amountIn).
pub(crate) fn encode_psm3_call(psm: Address, token_in: Address, token_out: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (psm, token_in, token_out, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_psm3_sentinel(), data: data.into() }
}

/// Encode a Compound III Comet supply/withdraw leg: (comet, baseToken,
/// tokenIn, amountIn). None → dynamic.
pub(crate) fn encode_comet_call(comet: Address, base: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (comet, base, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_comet_sentinel(), data: data.into() }
}

/// Encode an LST primary mint leg: (lst, weth, minter, tokenIn, amountIn).
pub(crate) fn encode_lst_mint_call(lst: Address, weth: Address, minter: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (lst, weth, minter, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_lst_mint_sentinel(), data: data.into() }
}

/// Encode a wrapped-native leg: (wrapped, tokenIn, amountIn);
/// tokenIn == address(0) -> wrap. None → dynamic.
pub(crate) fn encode_wrapped_native_call(wrapped: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (wrapped, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_wrapped_native_sentinel(), data: data.into() }
}

/// Encode an LST/LRT primary stake leg: (lst, weth, staking, mode,
/// tokenIn, amountIn). None → dynamic.
pub(crate) fn encode_lst_stake_call(lst: Address, weth: Address, staking: Address, mode: u8, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (lst, weth, staking, U256::from(mode), token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_lst_stake_sentinel(), data: data.into() }
}

// ---------------------------------------------------------------------------
// Uniswap V4 swap encoding
// ---------------------------------------------------------------------------
// A V4 leg is dispatched by the contract via `target == poolManager`, which
// routes to `_execV4Swap(callData)`. callData ABI-encodes (PoolKey, SwapParams,
// hookData). The swap runs on V4 flash-accounting credit: the contract `take()`s
// the positive delta (output token, physically) and `_recordSettle()`s the
// negative delta (input token, paid at end-of-unlock). So a V4 leg needs NO
// TAKE seed and NO ERC20 approval — unlike V2/V3 router swaps.
// ---------------------------------------------------------------------------

sol! {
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

/// The V4 PoolKey components needed to encode a swap, keyed in a lookup by the
/// pool's synthetic Address id (`UniswapV4Pool::id`, also `TradeInstruction::pool_id`).
#[derive(Clone)]
pub(crate) struct V4Key {
    pub(crate) currency0: Address,
    pub(crate) currency1: Address,
    pub(crate) fee: u32,
    pub(crate) tick_spacing: i32,
    pub(crate) hooks: Address,
}

/// Build a `pool_id → V4Key` lookup from the route's pool snapshots. Only
/// UniswapV4 pools are included; all other pools encode via their V2/V3 path.
pub(crate) fn build_v4_keys(pools: &[arlanda::pool::AnyPool]) -> HashMap<Address, V4Key> {
    let mut m = HashMap::new();
    for p in pools {
        if let arlanda::pool::AnyPool::UniswapV4(v4) = p {
            m.insert(
                v4.id,
                V4Key {
                    currency0: v4.tokens[0],
                    currency1: v4.tokens[1],
                    // PoolKey.fee must be the key fee (0x800000 for dynamic-fee
                    // pools), NOT the displayed fee_ppm — else the PoolManager
                    // derives a phantom poolId and reverts PoolNotInitialized.
                    fee: v4.pool_key_fee,
                    tick_spacing: v4.tick_spacing,
                    hooks: v4.hooks,
                },
            );
        }
    }
    m
}

/// Per-pool execution metadata not captured by `pool_info`/`v4_keys`: the V2/V3
/// fork swap router (SushiSwap etc. — `None` = the chain's default Uniswap
/// router) and, for Balancer pools, the (Vault, poolId) the swap leg targets.
#[derive(Clone, Copy, Default)]
pub(crate) struct PoolExec {
    pub(crate) router: Option<Address>,
    pub(crate) balancer: Option<(Address, alloy::primitives::B256)>,
    /// Balancer V3 (router, pool address) — quotes/swaps via the V3 Router.
    pub(crate) balancer_v3: Option<(Address, Address)>,
    /// Curve exchange info: (token0 addr, [coin idx0, idx1], is_crypto).
    pub(crate) curve: Option<(Address, [u8; 2], bool)>,
    /// Slipstream CL info: (tickSpacing, SwapRouter of the pool's factory).
    /// Router `None` inside = unverified factory, leg skipped (fail closed).
    pub(crate) slipstream: Option<(i32, Option<Address>)>,
    /// Fluid DEX T1 leg metadata (sentinel 20).
    pub(crate) fluid: Option<arlanda::executor::FluidExec>,
    /// PancakeSwap Infinity CL leg metadata (sentinel 21).
    pub(crate) infinity: Option<arlanda::executor::InfinityExec>,
    /// Solidly execution: (router, factory, route_with_factory) per pool.
    pub(crate) solidly: Option<(Option<Address>, Option<Address>, bool)>,
    /// Algebra CL leg metadata (sentinel 26).
    pub(crate) algebra: Option<arlanda::executor::AlgebraExec>,
    /// Metric propAMM leg metadata (sentinel 30).
    pub(crate) metric: Option<arlanda::executor::MetricExec>,
}

/// Build a `pool_id → PoolExec` lookup from the route's pool snapshots.
pub(crate) fn build_pool_exec(pools: &[arlanda::pool::AnyPool]) -> HashMap<Address, PoolExec> {
    use arlanda::pool::AnyPool;
    let mut m = HashMap::new();
    for p in pools {
        match p {
            AnyPool::UniswapV2(u) => { m.insert(u.id, PoolExec { router: u.router, ..Default::default() }); }
            // Ink/Soneium Slipstream CL pools are UniswapV3-typed with
            // slipstream_slot0 set: quote_key = tickSpacing, router = CL
            // SwapRouter — encode via the Slipstream sentinel (int24
            // tickSpacing ABI), not the V3 fee sentinel.
            AnyPool::UniswapV3(u) if u.slipstream_slot0 || u.quote_by_tick_spacing => {
                m.insert(u.id, PoolExec { router: u.router, slipstream: Some((u.quote_key as i32, u.router)), ..Default::default() });
            }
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
            AnyPool::VelodromeSlipstream(sl) => { m.insert(sl.id, PoolExec { slipstream: Some((sl.tick_spacing, sl.router)), ..Default::default() }); }
            AnyPool::Fluid(f) => {
                m.insert(f.id, PoolExec {
                    fluid: Some(arlanda::executor::FluidExec {
                        tokens: f.tokens,
                        raw_tokens: f.raw_tokens,
                        wrapped_native: constants::get_config(f.chain).weth,
                    }),
                    ..Default::default()
                });
            }
            AnyPool::PancakeInfinity(p) => {
                if let Some(vault) = constants::pancake_infinity_vault(p.chain) {
                    m.insert(p.id, PoolExec {
                        infinity: Some(arlanda::executor::InfinityExec {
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
                if let Some(router) = p.router() {
                    m.insert(p.id(), PoolExec {
                        router: Some(router),
                        algebra: Some(arlanda::executor::AlgebraExec { router, deployer: p.deployer }),
                        ..Default::default()
                    });
                }
            }
            AnyPool::Metric(p) => {
                m.insert(p.id, PoolExec {
                    router: Some(p.router),
                    metric: Some(arlanda::executor::MetricExec { router: p.router, tokens: p.tokens }),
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

/// Per-pool execution overrides for the current route, populated once in `main()`
/// after the route is solved (and before any calldata is encoded). The encoders
/// read it by pool id rather than threading it through every signature.
pub(crate) static POOL_EXEC: std::sync::OnceLock<HashMap<Address, PoolExec>> = std::sync::OnceLock::new();

pub(crate) fn pool_exec_lookup(pool_id: Address) -> PoolExec {
    POOL_EXEC.get().and_then(|m| m.get(&pool_id).copied()).unwrap_or_default()
}

/// Sky-family legs all carry id 0x0, so they're keyed by their (sorted) token
/// pair instead. Populated in `main()` alongside `POOL_EXEC`.
pub(crate) static SKY_EXEC: std::sync::OnceLock<HashMap<(Address, Address), SkyExec>> = std::sync::OnceLock::new();

pub(crate) fn sky_pair_key(a: Address, b: Address) -> (Address, Address) {
    if a <= b { (a, b) } else { (b, a) }
}

pub(crate) fn sky_exec_lookup(token_in: Address, token_out: Address) -> Option<SkyExec> {
    SKY_EXEC.get().and_then(|m| m.get(&sky_pair_key(token_in, token_out)).copied())
}

pub(crate) fn build_sky_exec(pools: &[arlanda::pool::AnyPool]) -> HashMap<(Address, Address), SkyExec> {
    use arlanda::pool::AnyPool;
    use arlanda::pools::sky::RateKind;
    let mut m = HashMap::new();
    for p in pools {
        if let AnyPool::Sky(s) = p {
            let pair = sky_pair_key(s.tokens[0], s.tokens[1]);
            let ex = if s.rate.is_none() {
                // 1:1 PSM legs, mapped to their specific contract by token pair.
                if pair == sky_pair_key(constants::DAI_ADDRESS, constants::USDC_ADDRESS) {
                    SkyExec::LitePsm { psm: constants::LITEPSM_USDC, dai: constants::DAI_ADDRESS, gem: constants::USDC_ADDRESS }
                } else if pair == sky_pair_key(constants::USDS_ADDRESS, constants::DAI_ADDRESS) {
                    SkyExec::DaiUsds { converter: constants::DAIUSDS_CONVERTER, dai: constants::DAI_ADDRESS, usds: constants::USDS_ADDRESS }
                } else {
                    SkyExec::Psm
                }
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
            use arlanda::pools::linear::LinearKind;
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

/// Encode a single V4 swap as a poolManager-target `Call3`. Exact-input is
/// signalled by a negative `amountSpecified`; the price limit is set just inside
/// the tick bounds in the swap direction so the whole `amount_in` executes.
pub(crate) fn encode_v4_swap_call(key: &V4Key, token_in: Address, amount_in: U256) -> IArbitrageRouter::Call3 {
    use alloy::primitives::aliases::{I24, U24, U160};
    use alloy::primitives::I256;

    let zero_for_one = token_in == key.currency0;
    // V4 swap: amountSpecified < 0 means exact input.
    let amount_specified = I256::try_from(amount_in).map(|v| -v).unwrap_or(I256::ZERO);
    // MIN_SQRT_PRICE + 1 (zeroForOne, price falls) / MAX_SQRT_PRICE - 1 (else).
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
    let params = V4SwapParams {
        zeroForOne: zero_for_one,
        amountSpecified: amount_specified,
        sqrtPriceLimitX96: sqrt_limit,
    };
    let data: Vec<u8> = (pool_key, params, Bytes::new()).abi_encode_params();
    IArbitrageRouter::Call3 {
        target: v4_pool_manager(),
        data: data.into(),
    }
}

/// Whether a cycle's entry leg is a V4 swap. A V4 entry self-bootstraps the
/// profit_token debt via `_recordSettle`, so it must NOT also be TAKE-seeded
/// (that would double-count the debt and over-borrow).
pub(crate) fn cycle_starts_with_v4(
    cycle: &[TradeInstruction],
    pool_info: &HashMap<Address, (DexType, u32)>,
) -> bool {
    cycle
        .first()
        .and_then(|leg| pool_info.get(&leg.pool_id))
        .map(|(dex, _)| *dex == DexType::UniswapV4)
        .unwrap_or(false)
}


/// Resolve the arbitrage router address from the `ARBITRAGE_ROUTER` env var.
pub(crate) fn resolve_arbitrage_router() -> Option<Address> {
    std::env::var("ARBITRAGE_ROUTER").ok().and_then(|s| s.parse::<Address>().ok())
}

pub(crate) async fn contract_code_len(provider: &impl Provider, address: Address) -> Result<usize, ArlandaError> {
    let code = provider
        .get_code_at(address)
        .await
        .map_err(|e| ArlandaError::RpcError(format!("get_code_at failed for {:?}: {}", address, e)))?;
    Ok(code.len())
}

/// Encode a single arbitrage cycle into `multicall` calldata.
///
/// The first leg's token_in is taken from V4 via take().
/// Each swap leg then sends approve + swap calldata.
pub(crate) fn encode_cycle_calldata(
    cycle: &[TradeInstruction],
    pool_info: &HashMap<Address, (DexType, u32)>,
    v4_keys: &HashMap<Address, V4Key>,
    block_deadline: u64,
    profit_token: TokenId,
    min_profit: U256,
) -> Vec<u8> {
    // EVM-only calldata path: recover the raw profit-token address; fail closed
    // (empty no-op multicall) on a non-EVM token — never on the EVM money path.
    let profit_token = match profit_token.as_evm() {
        Ok(a) => a,
        Err(e) => { eprintln!("WARN: non-EVM profit token on calldata path: {e}"); return Vec::new(); }
    };
    let mut calls: Vec<IArbitrageRouter::Call3> = Vec::new();

    // A V4 leg swaps on flash-accounting credit: it records an input-token debt
    // (recordSettle) without physically consuming that token. The dynamic
    // (balanceOf) V2/V3 swaps then over-consume the very token reserved for the
    // V4 settle, breaking the cycle. So when ANY leg is V4, encode EVERY leg with
    // fixed amounts — consistent with the V4 leg's own fixed amount — so each
    // swap takes exactly its share and the V4 debt's reserve survives to settle.
    // EXCEPTION: a leg with amount_in == 0 (the loop solver seeds only leg 0)
    // must encode DYNAMIC, not fixed-0 — the router's fixed branches skip
    // amountIn == 0, breaking the chain and reverting empty at settle.
    // See the matching note in executor.rs::encode_cycle_calldata.
    let has_v4 = cycle.iter().any(|leg| {
        matches!(pool_info.get(&leg.pool_id), Some((DexType::UniswapV4, _)))
    });

    // First leg: TAKE tokenIn from V4 — but ONLY when the entry leg is a
    // V2/V3 swap (the router physically pulls the seed). A V4 entry leg swaps
    // on flash-accounting credit and records its own input debt, so seeding it
    // would double-borrow the profit token.
    if !cycle.is_empty() && !cycle_starts_with_v4(cycle, pool_info) {
        let first_leg = &cycle[0];
        let Ok(first_token_in) = first_leg.token_in.as_evm() else {
            eprintln!("WARN: non-EVM entry token on calldata path — empty calldata");
            return Vec::new();
        };
        let take_data = (first_token_in, first_leg.amount_in).abi_encode_params();
        calls.push(IArbitrageRouter::Call3 {
            target: take_sentinel(),
            data: take_data.into(),
        });
    }

    for leg in cycle.iter() {
        // EVM-only consumer: recover raw token addresses, skip a non-EVM leg
        // (consistent with the pool-missing skip arms — never on the EVM path).
        let (Ok(token_in), Ok(token_out)) = (leg.token_in.as_evm(), leg.token_out.as_evm()) else {
            eprintln!("WARN: non-EVM leg token — skipping leg");
            continue;
        };
        let (dex_type, fee_bps) = match pool_info.get(&leg.pool_id) {
            Some(&v) => v,
            None => {
                eprintln!("WARN: pool {:?} not in pool_info — defaulting to V2", leg.pool_id);
                (DexType::UniswapV2, 0)
            }
        };
        // Per-pool execution overrides: fork swap router (Sushi) / Balancer ids.
        let exec = pool_exec_lookup(leg.pool_id);
        let v2_router = exec.router.unwrap_or(constants::UNISWAP_V2_ROUTER);
        let v3_swap_router = exec.router.unwrap_or_else(v3_router);

        match dex_type {
            DexType::UniswapV4 => {
                match v4_keys.get(&leg.pool_id) {
                    Some(key) => calls.push(encode_v4_swap_call(key, token_in, leg.amount_in)),
                    None => eprintln!("WARN: V4 pool {:?} missing PoolKey — skipping leg", leg.pool_id),
                }
            }

            DexType::UniswapV2 if constants::is_camelot_v2_router(v2_router) => {
                let amt = if has_v4 && !leg.amount_in.is_zero() { leg.amount_in } else { U256::ZERO };
                let data: Vec<u8> = (v2_router, token_in, token_out, amt, U256::from(block_deadline)).abi_encode_params();
                calls.push(IArbitrageRouter::Call3 { target: swap_camelot_v2_sentinel(), data: data.into() });
            }
            DexType::UniswapV2 if has_v4 && !leg.amount_in.is_zero() => {
                // Fixed-amount: consume exactly leg.amount_in so the V4 settle
                // reserve is preserved (see has_v4 note above).
                let data: Vec<u8> = (
                    v2_router,
                    token_in,
                    token_out,
                    leg.amount_in,
                    U256::from(block_deadline),
                ).abi_encode_params();
                calls.push(IArbitrageRouter::Call3 {
                    target: swap_v2_fixed_sentinel(),
                    data: data.into(),
                });
            }

            DexType::UniswapV2 => {
                // Dynamic-amount swap: contract reads balanceOf(tokenIn) at execution
                // time and approves the router internally. Eliminates the slippage
                // mismatch between pre-encoded amount_in and the actual amount
                // available from the previous hop's swap output.
                let data: Vec<u8> = (
                    v2_router,
                    token_in,
                    token_out,
                    U256::from(block_deadline),
                ).abi_encode_params();
                calls.push(IArbitrageRouter::Call3 {
                    target: swap_v2_sentinel(),
                    data: data.into(),
                });
            }

            DexType::UniswapV3 if exec.slipstream.is_some() => {
                match exec.slipstream {
                    Some((ts, Some(router))) => {
                        let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                        calls.push(encode_slipstream_call(router, token_in, token_out, ts, amt, block_deadline));
                    }
                    _ => eprintln!("WARN: Slipstream (V3-typed) pool {:?} has no verified router — skipping leg", leg.pool_id),
                }
            }

            DexType::UniswapV3 => {
                let fee = alloy::primitives::Uint::<24, 1>::from(fee_bps);
                if exec.router.is_some_and(constants::is_deadline_v3_router) {
                    // Deadline-style V3 router (Pancake SmartRouter / Goo):
                    // exactInputSingle keeps a deadline. Unified
                    // (router, tokenIn, tokenOut, fee, amountIn, deadline) where
                    // amountIn == 0 means dynamic (balanceOf at exec time).
                    let amt = if has_v4 { leg.amount_in } else { U256::ZERO };
                    let data: Vec<u8> = (
                        v3_swap_router, token_in, token_out, fee, amt, U256::from(block_deadline),
                    ).abi_encode_params();
                    calls.push(IArbitrageRouter::Call3 { target: swap_v3_deadline_sentinel(), data: data.into() });
                } else if has_v4 && !leg.amount_in.is_zero() {
                    let data: Vec<u8> = (
                        v3_swap_router, token_in, token_out, fee, leg.amount_in, U256::from(block_deadline),
                    ).abi_encode_params();
                    calls.push(IArbitrageRouter::Call3 { target: swap_v3_fixed_sentinel(), data: data.into() });
                } else {
                    let data: Vec<u8> = (
                        v3_swap_router, token_in, token_out, fee, U256::from(block_deadline),
                    ).abi_encode_params();
                    calls.push(IArbitrageRouter::Call3 { target: swap_v3_sentinel(), data: data.into() });
                }
            }

            DexType::Balancer => {
                // Fixed amount when the cycle has a V4 leg (preserve the V4 settle
                // reserve, like the V2/V3 arms); dynamic balanceOf otherwise.
                let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                if exec.balancer_v3.is_some() {
                    match encode_balancer_v3_call(exec.balancer_v3, token_in, token_out, amt, block_deadline) {
                        Some(call) => calls.push(call),
                        None => eprintln!("WARN: Balancer V3 pool {:?} missing router/pool — skipping leg", leg.pool_id),
                    }
                } else {
                    match encode_balancer_swap_call(exec.balancer, token_in, token_out, amt, block_deadline) {
                        Some(call) => calls.push(call),
                        None => eprintln!("WARN: Balancer pool {:?} missing vault/poolId — skipping leg", leg.pool_id),
                    }
                }
            }

            DexType::Curve => {
                let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                match exec.curve {
                    Some((tok0, idx, crypto)) => calls.push(encode_curve_swap_call(leg.pool_id, tok0, idx, crypto, token_in, amt)),
                    None => eprintln!("WARN: Curve pool {:?} missing exec info — skipping leg", leg.pool_id),
                }
            }

            DexType::Sky | DexType::Linear => {
                let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                match sky_exec_lookup(token_in, token_out) {
                    Some(SkyExec::Erc4626 { vault, asset, atomic }) if atomic[usize::from(token_in != vault)] => calls.push(encode_erc4626_call(vault, asset, token_in, amt)),
                    Some(SkyExec::Wrap { wrapper, underlying, atomic }) if atomic[usize::from(token_in != wrapper)] => calls.push(encode_wrap_call(wrapper, underlying, token_in, amt)),
                    Some(SkyExec::LitePsm { psm, dai, gem }) => calls.push(encode_litepsm_call(psm, dai, gem, token_in, amt)),
                    Some(SkyExec::DaiUsds { converter, dai, usds }) => calls.push(encode_daiusds_call(converter, dai, usds, token_in, amt)),
                    Some(SkyExec::Aave { pool, atoken, underlying, atomic }) if atomic[usize::from(token_in != atoken)] => calls.push(encode_aave_call(pool, atoken, underlying, token_in, amt)),
                    Some(SkyExec::RocketReth { reth, weth, deposit_pool, atomic }) if atomic[usize::from(token_in != reth)] => calls.push(encode_rocket_reth_call(reth, weth, deposit_pool, token_in, amt)),
                    Some(SkyExec::Psm3 { psm, token0, atomic, .. }) if atomic[usize::from(token_in != token0)] => calls.push(encode_psm3_call(psm, token_in, token_out, amt)),
                    Some(SkyExec::Comet { comet, base, atomic }) if atomic[usize::from(token_in != comet)] => calls.push(encode_comet_call(comet, base, token_in, amt)),
                    Some(SkyExec::LstMint { lst, weth, minter, atomic }) if atomic[usize::from(token_in != lst)] => calls.push(encode_lst_mint_call(lst, weth, minter, token_in, amt)),
                    Some(SkyExec::WrappedNative { wrapped, atomic }) if atomic[usize::from(token_in != wrapped)] => calls.push(encode_wrapped_native_call(wrapped, token_in, amt)),
                    Some(SkyExec::LstStake { lst, weth, staking, mode, atomic }) if atomic[usize::from(token_in != lst)] => calls.push(encode_lst_stake_call(lst, weth, staking, mode, token_in, amt)),
                    _ => eprintln!("WARN: Sky/Linear leg {:?}→{:?} not executable (non-atomic/PSM/unknown) — skipping", token_in, token_out),
                }
            }

            DexType::VelodromeSlipstream => {
                match exec.slipstream {
                    Some((ts, Some(router))) => {
                        let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                        calls.push(encode_slipstream_call(router, token_in, token_out, ts, amt, block_deadline));
                    }
                    _ => eprintln!("WARN: Slipstream pool {:?} has no verified router — skipping leg", leg.pool_id),
                }
            }
            DexType::Fluid => {
                let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                match exec.fluid {
                    Some(f) => {
                        let c = arlanda::executor::enc_fluid(leg.pool_id, &f, token_in, token_out, amt);
                        calls.push(IArbitrageRouter::Call3 { target: c.target, data: c.data });
                    }
                    None => eprintln!("WARN: Fluid pool {:?} missing exec info — skipping leg", leg.pool_id),
                }
            }

            DexType::PancakeInfinity => {
                let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                match exec.infinity {
                    Some(p) => {
                        let c = arlanda::executor::enc_infinity(&p, token_in, amt);
                        calls.push(IArbitrageRouter::Call3 { target: c.target, data: c.data });
                    }
                    None => eprintln!("WARN: Infinity pool {:?} missing exec info — skipping leg", leg.pool_id),
                }
            }

            DexType::Algebra => {
                let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                match exec.algebra {
                    Some(a) => {
                        let c = arlanda::executor::enc_algebra(&a, token_in, token_out, amt, block_deadline);
                        debug_assert_eq!(c.target, swap_algebra_sentinel());
                        calls.push(IArbitrageRouter::Call3 { target: c.target, data: c.data });
                    }
                    None => eprintln!("WARN: Algebra pool {:?} missing exec info — skipping leg", leg.pool_id),
                }
            }

            DexType::Metric => {
                let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                match exec.metric {
                    Some(m) => {
                        let c = arlanda::executor::enc_metric(&m, leg.pool_id, token_in, token_out, amt, block_deadline);
                        debug_assert_eq!(c.target, swap_metric_sentinel());
                        calls.push(IArbitrageRouter::Call3 { target: c.target, data: c.data });
                    }
                    None => eprintln!("WARN: Metric pool {:?} missing exec info — skipping leg", leg.pool_id),
                }
            }

            DexType::VelodromeV2Volatile | DexType::VelodromeV2Stable => {
                let stable = matches!(dex_type, DexType::VelodromeV2Stable);
                let amt = if has_v4 && !leg.amount_in.is_zero() { Some(leg.amount_in) } else { None };
                match encode_solidly_call(exec.solidly, token_in, token_out, stable, amt, block_deadline) {
                    Some(c) => calls.push(c),
                    None => eprintln!("WARN: Solidly pool {:?} missing router/factory — skipping leg", leg.pool_id),
                }
            }
            _ => {
                let swap_data: Vec<u8> = (
                    token_in,
                    token_out,
                    leg.amount_in,
                    leg.amount_out,
                ).abi_encode_params();
                calls.push(IArbitrageRouter::Call3 {
                    target: leg.pool_id,
                    data: swap_data.into(),
                });
            }
        }
    }

        let call = IArbitrageRouter::multicallCall {
        calls,
        profitToken: profit_token,
        minProfit: min_profit,
    };

    call.abi_encode()
}

/// Encode MPO output as a single multicall: TAKE deficits per token, then all swaps
/// in topological order using **fixed-amount** sentinels (SWAP_V2_FIXED / SWAP_V3_FIXED).
///
/// This replaces cycle-by-cycle execution with one atomic unlock() session, recovering
/// "orphan" instructions that the cycle decomposer drops (trades not on any
/// profit_token loop). The contract's auto-settle iterates _settleKeys at end of
/// unlock and pays back exactly what was TAKEn.
///
/// Returns `None` if the instructions can't be scheduled (some token would need
/// supply that no swap or TAKE can provide — should not happen for valid MPO output).
pub(crate) fn encode_mpo_dag(
    instructions: &[TradeInstruction],
    pool_info: &HashMap<Address, (DexType, u32)>,
    v4_keys: &HashMap<Address, V4Key>,
    block_deadline: u64,
    profit_token: TokenId,
    min_profit: U256,
) -> Option<Vec<u8>> {
    use std::collections::HashMap as Map;

    // EVM-only calldata path: recover the raw profit-token address up-front, fail
    // closed. The balance/topo-sort below stays in TokenId space; only the emitted
    // calldata needs the raw address.
    let profit_token_addr = profit_token.as_evm().ok()?;

    // Filter:
    // 1. Zero-amount instructions (defensive).
    // 2. Dust-level swaps. Empirically, V3 router fails with "STF"
    //    (safeTransferFrom failed) on tiny amounts — many tokens have
    //    fees-on-transfer or rounding behavior that rejects dust. The
    //    threshold (1e6 wei ≈ 1e-12 of an 18-decimals token) excludes
    //    these without sacrificing real profit.
    const DUST_AMOUNT_WEI: u128 = 1_000_000;
    let valid: Vec<&TradeInstruction> = instructions
        .iter()
        .filter(|i| {
            i.amount_in > U256::from(DUST_AMOUNT_WEI)
                && i.amount_out > U256::from(DUST_AMOUNT_WEI)
        })
        .collect();
    if valid.is_empty() {
        return None;
    }

    // Topological sort with running balance simulation.
    //
    // Key constraint discovered empirically: V4 PoolManager only has meaningful
    // balance of major tokens (WETH, USDC, DAI, USDT, ...). Trying to TAKE an
    // arbitrary altcoin causes the inner transfer to revert with
    // `ERC20InsufficientBalance` because V4 doesn't hold enough.
    //
    // Strategy: only TAKE the profit_token (with a one-shot pre-TAKE = sum of
    // its inputs across all instructions). Other tokens must self-balance via
    // the swap chain — consumed only after some earlier swap has produced enough.
    // Instructions that can't be scheduled this way are DROPPED, not TAKEN.

    let pre_take_pt: u128 = valid
        .iter()
        .filter(|i| i.token_in == profit_token)
        .map(|i| u256_to_u128_clamp(i.amount_in))
        .fold(0u128, |a, b| a.saturating_add(b));

    let mut balance: Map<TokenId, u128> = Map::new();
    balance.insert(profit_token, pre_take_pt);
    let mut takes: Map<TokenId, u128> = Map::new();
    if pre_take_pt > 0 {
        takes.insert(profit_token, pre_take_pt);
    }

    let mut ordered: Vec<&TradeInstruction> = Vec::with_capacity(valid.len());
    let mut remaining: Vec<&TradeInstruction> = valid;
    let mut dropped: usize = 0;

    loop {
        if remaining.is_empty() { break; }

        // Find a ready swap (balance[input] >= amount_in)
        let mut ready_idx: Option<usize> = None;
        for (i, inst) in remaining.iter().enumerate() {
            let amt_in = u256_to_u128_clamp(inst.amount_in);
            if balance.get(&inst.token_in).copied().unwrap_or(0) >= amt_in {
                ready_idx = Some(i);
                break;
            }
        }

        match ready_idx {
            Some(idx) => {
                let inst = remaining.swap_remove(idx);
                let amt_in = u256_to_u128_clamp(inst.amount_in);
                let amt_out = u256_to_u128_clamp(inst.amount_out);
                let bal = balance.entry(inst.token_in).or_insert(0);
                *bal = bal.saturating_sub(amt_in);
                *balance.entry(inst.token_out).or_insert(0) += amt_out;
                ordered.push(inst);
            }
            None => {
                // No swap is schedulable: every remaining swap needs more of
                // some token than we currently hold, and we refuse to TAKE
                // non-profit-tokens from V4. Drop the swap with the largest
                // deficit (it's least likely to ever become schedulable).
                let drop_idx = remaining
                    .iter()
                    .enumerate()
                    .map(|(i, inst)| {
                        let need = u256_to_u128_clamp(inst.amount_in);
                        let have = balance.get(&inst.token_in).copied().unwrap_or(0);
                        (i, need.saturating_sub(have))
                    })
                    .max_by_key(|&(_, d)| d)
                    .map(|(i, _)| i);
                match drop_idx {
                    Some(i) => {
                        remaining.swap_remove(i);
                        dropped += 1;
                    }
                    None => break,
                }
            }
        }
    }

    if dropped > 0 {
        tracing::info!(
            "encode_mpo_dag: scheduled {} swaps, dropped {} unschedulable (would need V4 TAKE of non-profit tokens)",
            ordered.len(), dropped
        );
    }
    let _ = takes; // takes contains only profit_token (or is empty); use below directly

    // Build Call3[]: single profit_token TAKE first, then swaps in topo order.
    // Settle auto-happens at end of unlock() based on _settleAmounts.
    let mut calls: Vec<IArbitrageRouter::Call3> = Vec::new();

    if pre_take_pt > 0 {
        let take_data = (profit_token_addr, U256::from(pre_take_pt)).abi_encode_params();
        calls.push(IArbitrageRouter::Call3 {
            target: take_sentinel(),
            data: take_data.into(),
        });
    }

    for inst in &ordered {
        // EVM-only consumer: recover raw token addresses, skip a non-EVM leg.
        let (Ok(token_in), Ok(token_out)) = (inst.token_in.as_evm(), inst.token_out.as_evm()) else {
            tracing::debug!("encode_mpo_dag: non-EVM leg token — skipping pool {:?}", inst.pool_id);
            continue;
        };
        let (dex_type, fee_bps) = pool_info
            .get(&inst.pool_id)
            .copied()
            .unwrap_or((DexType::UniswapV2, 0));
        match dex_type {
            DexType::UniswapV4 => {
                match v4_keys.get(&inst.pool_id) {
                    Some(key) => calls.push(encode_v4_swap_call(key, token_in, inst.amount_in)),
                    None => tracing::debug!("encode_mpo_dag: V4 pool {:?} missing PoolKey", inst.pool_id),
                }
            }
            DexType::UniswapV2 => {
                let data: Vec<u8> = (
                    constants::UNISWAP_V2_ROUTER,
                    token_in,
                    token_out,
                    inst.amount_in,
                    U256::from(block_deadline),
                ).abi_encode_params();
                calls.push(IArbitrageRouter::Call3 {
                    target: swap_v2_fixed_sentinel(),
                    data: data.into(),
                });
            }
            DexType::UniswapV3 => {
                let fee = alloy::primitives::Uint::<24, 1>::from(fee_bps);
                let data: Vec<u8> = (
                    v3_router(),
                    token_in,
                    token_out,
                    fee,
                    inst.amount_in,
                    U256::from(block_deadline),
                ).abi_encode_params();
                calls.push(IArbitrageRouter::Call3 {
                    target: swap_v3_fixed_sentinel(),
                    data: data.into(),
                });
            }
            _ => {
                // Unsupported DEX type for MPO direct — skip leg (its tokens won't flow)
                tracing::debug!("encode_mpo_dag: skipping pool {:?} with unsupported dex_type {:?}", inst.pool_id, dex_type);
            }
        }
    }

    let call = IArbitrageRouter::multicallCall {
        calls,
        profitToken: profit_token_addr,
        minProfit: min_profit,
    };
    Some(call.abi_encode())
}

/// Read ERC20 balance of `owner` at `token` via eth_call.
pub(crate) async fn read_erc20_balance(
    provider: &impl Provider,
    token: Address,
    owner: Address,
) -> Result<U256, ArlandaError> {
    let call = IERC20::balanceOfCall { account: owner };
    let data = call.abi_encode();
    let tx = TransactionRequest {
        to: Some(TxKind::Call(token)),
        input: TransactionInput::new(data.into()),
        ..Default::default()
    };
    let result: Bytes = provider
        .call(tx)
        .await
        .map_err(|e| ArlandaError::RpcError(format!("balanceOf eth_call: {}", e)))?;
    let bal: U256 = IERC20::balanceOfCall::abi_decode_returns(&result)
        .map_err(|e| ArlandaError::RpcError(format!("decode balanceOf: {}", e)))?;
    Ok(bal)
}

/// Saturating conversion of U256 → u128. Returns u128::MAX if the value overflows.
pub(crate) fn u256_to_u128_clamp(v: U256) -> u128 {
    if v > U256::from(u128::MAX) {
        u128::MAX
    } else {
        v.try_into().unwrap_or(u128::MAX)
    }
}

/// Partition cycles into connected components by shared **intermediate** tokens
/// (everything except profit_token, which is shared by definition).
///
/// Two cycles end up in the same component iff their intermediate-token sets
/// intersect. Independent components can run in **separate transactions** so
/// one component's revert doesn't take down the others — flashbots bundle
/// semantics give us same-block atomicity across the separate txs anyway.
///
/// Returns `Vec<Vec<usize>>` where each inner Vec is the indices of cycles in
/// one component, ordered ascending.
pub(crate) fn partition_cycles_by_component(
    cycles: &[Vec<TradeInstruction>],
    profit_token: TokenId,
) -> Vec<Vec<usize>> {
    // Union-Find over cycle indices, joined when intermediate sets overlap.
    let n = cycles.len();
    let mut parent: Vec<usize> = (0..n).collect();

    fn find(parent: &mut [usize], x: usize) -> usize {
        let mut root = x;
        while parent[root] != root {
            root = parent[root];
        }
        // path compression
        let mut cur = x;
        while parent[cur] != root {
            let next = parent[cur];
            parent[cur] = root;
            cur = next;
        }
        root
    }
    fn union(parent: &mut [usize], a: usize, b: usize) {
        let ra = find(parent, a);
        let rb = find(parent, b);
        if ra != rb {
            parent[ra] = rb;
        }
    }

    // Build set of intermediate tokens per cycle.
    let intermediates: Vec<std::collections::HashSet<TokenId>> = cycles
        .iter()
        .map(|c| {
            let mut s = std::collections::HashSet::new();
            for leg in c {
                if leg.token_in != profit_token { s.insert(leg.token_in); }
                if leg.token_out != profit_token { s.insert(leg.token_out); }
            }
            s
        })
        .collect();

    // Quadratic scan: cheap for the cycle counts we see (<100). For larger
    // cases, use a token → cycle-index inverted index.
    for i in 0..n {
        for j in (i + 1)..n {
            if !intermediates[i].is_disjoint(&intermediates[j]) {
                union(&mut parent, i, j);
            }
        }
    }

    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..n {
        let r = find(&mut parent, i);
        groups.entry(r).or_default().push(i);
    }
    let mut out: Vec<Vec<usize>> = groups.into_values().collect();
    for g in out.iter_mut() { g.sort(); }
    out.sort_by_key(|g| g[0]);
    out
}

/// Encode multiple cycles as ONE multicall: a single TAKE for the summed
/// profit_token inputs, all cycles' legs as fixed-amount swaps (in cycle
/// order), then auto-settle at end of unlock(). Atomically executes everything;
/// gas savings come from one TAKE/SETTLE pair instead of N pairs and reused
/// router allowances.
///
/// Uses FIXED-amount sentinels (SWAP_V2_FIXED/SWAP_V3_FIXED) because the
/// dynamic balance pattern (consume `balanceOf`) over-consumes when multiple
/// cycles share profit_token: a later cycle's WETH-input swap would pull in
/// the previous cycle's leftover WETH. The amounts come from the engine's
/// on-chain-quote simulation, so they reflect realistic execution outputs.
pub(crate) fn encode_merged_cycles(
    cycles: &[Vec<TradeInstruction>],
    pool_info: &HashMap<Address, (DexType, u32)>,
    v4_keys: &HashMap<Address, V4Key>,
    block_deadline: u64,
    profit_token: TokenId,
    min_profit: U256,
) -> Option<Vec<u8>> {
    // EVM-only calldata path: recover the raw profit-token address, fail closed.
    let profit_token_addr = profit_token.as_evm().ok()?;
    let cycles: Vec<&Vec<TradeInstruction>> = cycles
        .iter()
        .filter(|c| !c.is_empty() && c[0].token_in == profit_token)
        .collect();
    if cycles.is_empty() {
        return None;
    }

    // Total profit_token to TAKE = sum of entry-leg amount_in over cycles whose
    // entry is a V2/V3 swap (those need a physical seed). V4-entry cycles
    // self-bootstrap their input debt via the swap's recordSettle, so they are
    // excluded from the TAKE sum.
    let total_take: U256 = cycles
        .iter()
        .filter(|c| !cycle_starts_with_v4(c, pool_info))
        .map(|c| c[0].amount_in)
        .fold(U256::ZERO, |a, b| a.saturating_add(b));

    let mut calls: Vec<IArbitrageRouter::Call3> = Vec::new();
    if total_take > U256::ZERO {
        let take_data = (profit_token_addr, total_take).abi_encode_params();
        calls.push(IArbitrageRouter::Call3 {
            target: take_sentinel(),
            data: take_data.into(),
        });
    }

    for cycle in &cycles {
        for leg in cycle.iter() {
            // EVM-only consumer: recover raw token addresses, skip a non-EVM leg.
            let (Ok(token_in), Ok(token_out)) = (leg.token_in.as_evm(), leg.token_out.as_evm()) else {
                tracing::debug!("encode_merged_cycles: non-EVM leg token — skipping leg");
                continue;
            };
            let (dex_type, fee_bps) = pool_info
                .get(&leg.pool_id)
                .copied()
                .unwrap_or((DexType::UniswapV2, 0));
            let exec = pool_exec_lookup(leg.pool_id);
            match dex_type {
                DexType::UniswapV4 => {
                    match v4_keys.get(&leg.pool_id) {
                        Some(key) => calls.push(encode_v4_swap_call(key, token_in, leg.amount_in)),
                        None => tracing::debug!("encode_merged_cycles: V4 pool {:?} missing PoolKey", leg.pool_id),
                    }
                }
                DexType::UniswapV2 => {
                    let router = exec.router.unwrap_or(constants::UNISWAP_V2_ROUTER);
                    let data: Vec<u8> = (
                        router,
                        token_in,
                        token_out,
                        leg.amount_in,
                        U256::from(block_deadline),
                    ).abi_encode_params();
                    let target = if constants::is_camelot_v2_router(router) { swap_camelot_v2_sentinel() } else { swap_v2_fixed_sentinel() };
                    calls.push(IArbitrageRouter::Call3 {
                        target,
                        data: data.into(),
                    });
                }
                DexType::UniswapV3 if exec.slipstream.is_some() => {
                    match exec.slipstream {
                        Some((ts, Some(router))) => {
                            calls.push(encode_slipstream_call(router, token_in, token_out, ts, Some(leg.amount_in), block_deadline));
                        }
                        _ => tracing::debug!("encode_merged_cycles: Slipstream (V3-typed) pool {:?} has no verified router", leg.pool_id),
                    }
                }
                DexType::UniswapV3 => {
                    let fee = alloy::primitives::Uint::<24, 1>::from(fee_bps);
                    let data: Vec<u8> = (
                        exec.router.unwrap_or_else(v3_router),
                        token_in,
                        token_out,
                        fee,
                        leg.amount_in,
                        U256::from(block_deadline),
                    ).abi_encode_params();
                    calls.push(IArbitrageRouter::Call3 {
                        target: swap_v3_fixed_sentinel(),
                        data: data.into(),
                    });
                }
                DexType::Balancer => {
                    let call = if exec.balancer_v3.is_some() {
                        encode_balancer_v3_call(exec.balancer_v3, token_in, token_out, Some(leg.amount_in), block_deadline)
                    } else {
                        encode_balancer_swap_call(exec.balancer, token_in, token_out, Some(leg.amount_in), block_deadline)
                    };
                    match call {
                        Some(c) => calls.push(c),
                        None => tracing::debug!("encode_merged_cycles: Balancer pool {:?} missing exec info", leg.pool_id),
                    }
                }
                DexType::Curve => {
                    if let Some((tok0, idx, crypto)) = exec.curve {
                        calls.push(encode_curve_swap_call(leg.pool_id, tok0, idx, crypto, token_in, Some(leg.amount_in)));
                    }
                }
                DexType::Sky | DexType::Linear => match sky_exec_lookup(token_in, token_out) {
                    Some(SkyExec::Erc4626 { vault, asset, atomic }) if atomic[usize::from(token_in != vault)] => calls.push(encode_erc4626_call(vault, asset, token_in, Some(leg.amount_in))),
                    Some(SkyExec::Wrap { wrapper, underlying, atomic }) if atomic[usize::from(token_in != wrapper)] => calls.push(encode_wrap_call(wrapper, underlying, token_in, Some(leg.amount_in))),
                    Some(SkyExec::LitePsm { psm, dai, gem }) => calls.push(encode_litepsm_call(psm, dai, gem, token_in, Some(leg.amount_in))),
                    Some(SkyExec::DaiUsds { converter, dai, usds }) => calls.push(encode_daiusds_call(converter, dai, usds, token_in, Some(leg.amount_in))),
                    Some(SkyExec::Aave { pool, atoken, underlying, atomic }) if atomic[usize::from(token_in != atoken)] => calls.push(encode_aave_call(pool, atoken, underlying, token_in, Some(leg.amount_in))),
                    Some(SkyExec::RocketReth { reth, weth, deposit_pool, atomic }) if atomic[usize::from(token_in != reth)] => calls.push(encode_rocket_reth_call(reth, weth, deposit_pool, token_in, Some(leg.amount_in))),
                    Some(SkyExec::Psm3 { psm, token0, atomic, .. }) if atomic[usize::from(token_in != token0)] => calls.push(encode_psm3_call(psm, token_in, token_out, Some(leg.amount_in))),
                    Some(SkyExec::Comet { comet, base, atomic }) if atomic[usize::from(token_in != comet)] => calls.push(encode_comet_call(comet, base, token_in, Some(leg.amount_in))),
                    Some(SkyExec::LstMint { lst, weth, minter, atomic }) if atomic[usize::from(token_in != lst)] => calls.push(encode_lst_mint_call(lst, weth, minter, token_in, Some(leg.amount_in))),
                    Some(SkyExec::WrappedNative { wrapped, atomic }) if atomic[usize::from(token_in != wrapped)] => calls.push(encode_wrapped_native_call(wrapped, token_in, Some(leg.amount_in))),
                    Some(SkyExec::LstStake { lst, weth, staking, mode, atomic }) if atomic[usize::from(token_in != lst)] => calls.push(encode_lst_stake_call(lst, weth, staking, mode, token_in, Some(leg.amount_in))),
                    _ => tracing::debug!("encode_merged_cycles: Sky leg not executable"),
                },
                DexType::VelodromeSlipstream => {
                    match exec.slipstream {
                        Some((ts, Some(router))) => {
                            calls.push(encode_slipstream_call(router, token_in, token_out, ts, Some(leg.amount_in), block_deadline));
                        }
                        _ => tracing::debug!("encode_merged_cycles: Slipstream pool {:?} has no verified router", leg.pool_id),
                    }
                }
                DexType::Fluid => match exec.fluid {
                    Some(f) => {
                        let c = arlanda::executor::enc_fluid(leg.pool_id, &f, token_in, token_out, Some(leg.amount_in));
                        calls.push(IArbitrageRouter::Call3 { target: c.target, data: c.data });
                    }
                    None => tracing::debug!("encode_merged_cycles: Fluid missing exec info"),
                },
                DexType::PancakeInfinity => match exec.infinity {
                    Some(p) => {
                        let c = arlanda::executor::enc_infinity(&p, token_in, Some(leg.amount_in));
                        calls.push(IArbitrageRouter::Call3 { target: c.target, data: c.data });
                    }
                    None => tracing::debug!("encode_merged_cycles: Infinity missing exec info"),
                },
                DexType::Algebra => match exec.algebra {
                    Some(a) => {
                        let c = arlanda::executor::enc_algebra(&a, token_in, token_out, Some(leg.amount_in), block_deadline);
                        calls.push(IArbitrageRouter::Call3 { target: c.target, data: c.data });
                    }
                    None => tracing::debug!("encode_merged_cycles: Algebra missing exec info"),
                },
                DexType::Metric => match exec.metric {
                    Some(m) => {
                        let c = arlanda::executor::enc_metric(&m, leg.pool_id, token_in, token_out, Some(leg.amount_in), block_deadline);
                        calls.push(IArbitrageRouter::Call3 { target: c.target, data: c.data });
                    }
                    None => tracing::debug!("encode_merged_cycles: Metric missing exec info"),
                },
                _ => {
                    tracing::debug!("encode_merged_cycles: skipping unsupported dex_type for pool {:?}", leg.pool_id);
                }
            }
        }
    }

    let call = IArbitrageRouter::multicallCall {
        calls,
        profitToken: profit_token_addr,
        minProfit: min_profit,
    };
    Some(call.abi_encode())
}
