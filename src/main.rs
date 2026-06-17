use arlanda::{ArlandaError, Chain, Engine, TradeInstruction, constants};
use arlanda::pool::DexType;
use arlanda::token_id::TokenId;
use alloy::primitives::{Address, U256, Bytes, TxKind};
use alloy::rpc::types::{TransactionRequest, TransactionInput, BlockId};
use alloy::sol;
use alloy::sol_types::{SolCall, SolValue};
use alloy::providers::Provider;
use reqwest::Url;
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
            uint8 kind;       // 0 = V2, 1 = V3
            address router;
            address tokenIn;
            address tokenOut;
            uint24 fee;       // V3 only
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
static V3_ROUTER: std::sync::OnceLock<Address> = std::sync::OnceLock::new();
fn v3_router() -> Address {
    V3_ROUTER.get().copied().unwrap_or_else(|| constants::uniswap_v3_router(Chain::Ethereum))
}

/// Chain-aware Uniswap V4 PoolManager, set once at startup from CHAIN. The V4
/// swap-leg target must equal the deployed router's poolManager.
static V4_PM: std::sync::OnceLock<Address> = std::sync::OnceLock::new();
fn v4_pool_manager() -> Address {
    V4_PM.get().copied().unwrap_or_else(|| constants::uniswap_v4_pool_manager(Chain::Ethereum))
}

fn take_sentinel() -> Address {
    let mut b = [0u8; 20];
    b[19] = 1;
    Address::new(b)
}

/// Sentinel for dynamic-amount V2-style swap: the contract reads
/// `balanceOf(this, tokenIn)` at execution time and swaps the full balance.
/// data layout: abi.encode(router, tokenIn, tokenOut, deadline).
fn swap_v2_sentinel() -> Address {
    let mut b = [0u8; 20];
    b[19] = 2;
    Address::new(b)
}

/// Sentinel for dynamic-amount V3-style swap. Same dynamic balanceOf semantics.
/// data layout: abi.encode(router, tokenIn, tokenOut, fee, deadline).
fn swap_v3_sentinel() -> Address {
    let mut b = [0u8; 20];
    b[19] = 3;
    Address::new(b)
}

/// Sentinel for fixed-amount V2 swap. data = (router, tokenIn, tokenOut, amountIn, deadline).
fn swap_v2_fixed_sentinel() -> Address {
    let mut b = [0u8; 20];
    b[19] = 4;
    Address::new(b)
}

/// Sentinel for fixed-amount V3 swap. data = (router, tokenIn, tokenOut, fee, amountIn, deadline).
fn swap_v3_fixed_sentinel() -> Address {
    let mut b = [0u8; 20];
    b[19] = 5;
    Address::new(b)
}

/// Sentinel for a Balancer V2 swap via the Vault. One sentinel covers both
/// variants: data = (vault, poolId, tokenIn, tokenOut, amountIn, deadline) where
/// amountIn == 0 means dynamic (swap the full current balanceOf(tokenIn)).
fn swap_balancer_sentinel() -> Address {
    let mut b = [0u8; 20];
    b[19] = 6;
    Address::new(b)
}

/// Encode a Balancer V2 swap leg as a SWAP_BALANCER `Call3`. `amount_in = None`
/// → dynamic (contract reads balanceOf at exec time); `Some(a)` → fixed `a`.
/// Returns None if the pool carries no (vault, poolId).
fn encode_balancer_swap_call(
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

fn swap_v3_deadline_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 10; Address::new(b) }
fn swap_curve_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 7; Address::new(b) }
fn swap_curve_crypto_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 14; Address::new(b) }
fn swap_erc4626_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 8; Address::new(b) }
fn swap_wrap_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 9; Address::new(b) }
fn swap_litepsm_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 11; Address::new(b) }
fn swap_daiusds_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 12; Address::new(b) }
fn swap_balancer_v3_sentinel() -> Address { let mut b = [0u8; 20]; b[19] = 13; Address::new(b) }

/// Encode a Balancer V3 swap leg (Router-based, Permit2-funded). `amount_in =
/// None` → dynamic. Returns None if the pool carries no (router, pool).
fn encode_balancer_v3_call(rp: Option<(Address, Address)>, token_in: Address, token_out: Address, amount_in: Option<U256>, block_deadline: u64) -> Option<IArbitrageRouter::Call3> {
    let (router, pool) = rp?;
    let data: Vec<u8> = (
        router, pool, token_in, token_out, amount_in.unwrap_or(U256::ZERO), U256::from(block_deadline),
    ).abi_encode_params();
    Some(IArbitrageRouter::Call3 { target: swap_balancer_v3_sentinel(), data: data.into() })
}

/// How a Sky-family synthetic leg is executed (all Sky pools share id 0x0, so the
/// encoder resolves the leg by token pair, not pool id).
#[derive(Clone, Copy)]
enum SkyExec {
    /// ERC-4626 deposit (asset→shares) / redeem (shares→asset).
    Erc4626 { vault: Address, asset: Address },
    /// wstETH/weETH-style wrap (underlying→wrapper) / unwrap.
    Wrap { wrapper: Address, underlying: Address },
    /// Maker/Sky LitePSM 1:1 DAI↔gem (sellGem/buyGem).
    LitePsm { psm: Address, dai: Address, gem: Address },
    /// Sky DaiUsds 1:1 converter.
    DaiUsds { converter: Address, dai: Address, usds: Address },
    /// Unhandled 1:1 PSM — detection only.
    Psm,
}

fn encode_litepsm_call(psm: Address, dai: Address, gem: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (psm, dai, gem, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_litepsm_sentinel(), data: data.into() }
}

fn encode_daiusds_call(converter: Address, dai: Address, usds: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (converter, dai, usds, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_daiusds_sentinel(), data: data.into() }
}

/// Encode a Curve exchange leg. `tok0`/`idx` give the pool's token0 address and
/// the pair's real coin indices [idx0, idx1] (Tricrypto pairs aren't [0,1]).
/// `is_crypto` selects the uint256-index exchange. `amount_in = None` → dynamic.
fn encode_curve_swap_call(pool: Address, tok0: Address, idx: [u8; 2], is_crypto: bool, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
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
fn encode_erc4626_call(vault: Address, asset: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (vault, asset, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_erc4626_sentinel(), data: data.into() }
}

/// Encode a wrap/unwrap leg (direction inferred from `token_in`). None → dynamic.
fn encode_wrap_call(wrapper: Address, underlying: Address, token_in: Address, amount_in: Option<U256>) -> IArbitrageRouter::Call3 {
    let data: Vec<u8> = (wrapper, underlying, token_in, amount_in.unwrap_or(U256::ZERO)).abi_encode_params();
    IArbitrageRouter::Call3 { target: swap_wrap_sentinel(), data: data.into() }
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
struct V4Key {
    currency0: Address,
    currency1: Address,
    fee: u32,
    tick_spacing: i32,
    hooks: Address,
}

/// Build a `pool_id → V4Key` lookup from the route's pool snapshots. Only
/// UniswapV4 pools are included; all other pools encode via their V2/V3 path.
fn build_v4_keys(pools: &[arlanda::pool::AnyPool]) -> HashMap<Address, V4Key> {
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
struct PoolExec {
    router: Option<Address>,
    balancer: Option<(Address, alloy::primitives::B256)>,
    /// Balancer V3 (router, pool address) — quotes/swaps via the V3 Router.
    balancer_v3: Option<(Address, Address)>,
    /// Curve exchange info: (token0 addr, [coin idx0, idx1], is_crypto).
    curve: Option<(Address, [u8; 2], bool)>,
}

/// Build a `pool_id → PoolExec` lookup from the route's pool snapshots.
fn build_pool_exec(pools: &[arlanda::pool::AnyPool]) -> HashMap<Address, PoolExec> {
    use arlanda::pool::AnyPool;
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

/// Per-pool execution overrides for the current route, populated once in `main()`
/// after the route is solved (and before any calldata is encoded). The encoders
/// read it by pool id rather than threading it through every signature.
static POOL_EXEC: std::sync::OnceLock<HashMap<Address, PoolExec>> = std::sync::OnceLock::new();

fn pool_exec_lookup(pool_id: Address) -> PoolExec {
    POOL_EXEC.get().and_then(|m| m.get(&pool_id).copied()).unwrap_or_default()
}

/// Sky-family legs all carry id 0x0, so they're keyed by their (sorted) token
/// pair instead. Populated in `main()` alongside `POOL_EXEC`.
static SKY_EXEC: std::sync::OnceLock<HashMap<(Address, Address), SkyExec>> = std::sync::OnceLock::new();

fn sky_pair_key(a: Address, b: Address) -> (Address, Address) {
    if a <= b { (a, b) } else { (b, a) }
}

fn sky_exec_lookup(token_in: Address, token_out: Address) -> Option<SkyExec> {
    SKY_EXEC.get().and_then(|m| m.get(&sky_pair_key(token_in, token_out)).copied())
}

fn build_sky_exec(pools: &[arlanda::pool::AnyPool]) -> HashMap<(Address, Address), SkyExec> {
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
                    RateKind::ConvertToAssets => SkyExec::Erc4626 { vault: s.tokens[0], asset: s.tokens[1] },
                    RateKind::OneArg(_) | RateKind::NoArg(_) => SkyExec::Wrap { wrapper: s.tokens[0], underlying: s.tokens[1] },
                }
            };
            m.insert(pair, ex);
        }
    }
    m
}

/// Encode a single V4 swap as a poolManager-target `Call3`. Exact-input is
/// signalled by a negative `amountSpecified`; the price limit is set just inside
/// the tick bounds in the swap direction so the whole `amount_in` executes.
fn encode_v4_swap_call(key: &V4Key, token_in: Address, amount_in: U256) -> IArbitrageRouter::Call3 {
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
fn cycle_starts_with_v4(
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
fn resolve_arbitrage_router() -> Option<Address> {
    std::env::var("ARBITRAGE_ROUTER").ok().and_then(|s| s.parse::<Address>().ok())
}

async fn contract_code_len(provider: &impl Provider, address: Address) -> Result<usize, ArlandaError> {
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
fn encode_cycle_calldata(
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

            DexType::UniswapV2 if has_v4 => {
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

            DexType::UniswapV3 => {
                let fee = alloy::primitives::Uint::<24, 1>::from(fee_bps);
                if exec.router == Some(constants::PANCAKESWAP_V3_ROUTER) {
                    // PancakeV3 fork: exactInputSingle keeps a deadline. Unified
                    // (router, tokenIn, tokenOut, fee, amountIn, deadline) where
                    // amountIn == 0 means dynamic (balanceOf at exec time).
                    let amt = if has_v4 { leg.amount_in } else { U256::ZERO };
                    let data: Vec<u8> = (
                        v3_swap_router, token_in, token_out, fee, amt, U256::from(block_deadline),
                    ).abi_encode_params();
                    calls.push(IArbitrageRouter::Call3 { target: swap_v3_deadline_sentinel(), data: data.into() });
                } else if has_v4 {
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
                let amt = if has_v4 { Some(leg.amount_in) } else { None };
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
                let amt = if has_v4 { Some(leg.amount_in) } else { None };
                match exec.curve {
                    Some((tok0, idx, crypto)) => calls.push(encode_curve_swap_call(leg.pool_id, tok0, idx, crypto, token_in, amt)),
                    None => eprintln!("WARN: Curve pool {:?} missing exec info — skipping leg", leg.pool_id),
                }
            }

            DexType::Sky => {
                let amt = if has_v4 { Some(leg.amount_in) } else { None };
                match sky_exec_lookup(token_in, token_out) {
                    Some(SkyExec::Erc4626 { vault, asset }) => calls.push(encode_erc4626_call(vault, asset, token_in, amt)),
                    Some(SkyExec::Wrap { wrapper, underlying }) => calls.push(encode_wrap_call(wrapper, underlying, token_in, amt)),
                    Some(SkyExec::LitePsm { psm, dai, gem }) => calls.push(encode_litepsm_call(psm, dai, gem, token_in, amt)),
                    Some(SkyExec::DaiUsds { converter, dai, usds }) => calls.push(encode_daiusds_call(converter, dai, usds, token_in, amt)),
                    Some(SkyExec::Psm) | None => eprintln!("WARN: Sky leg {:?}→{:?} not executable (PSM/unknown) — skipping", token_in, token_out),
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
fn encode_mpo_dag(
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
async fn read_erc20_balance(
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
fn u256_to_u128_clamp(v: U256) -> u128 {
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
fn partition_cycles_by_component(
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
fn encode_merged_cycles(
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
                    let data: Vec<u8> = (
                        exec.router.unwrap_or(constants::UNISWAP_V2_ROUTER),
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
                DexType::Sky => match sky_exec_lookup(token_in, token_out) {
                    Some(SkyExec::Erc4626 { vault, asset }) => calls.push(encode_erc4626_call(vault, asset, token_in, Some(leg.amount_in))),
                    Some(SkyExec::Wrap { wrapper, underlying }) => calls.push(encode_wrap_call(wrapper, underlying, token_in, Some(leg.amount_in))),
                    Some(SkyExec::LitePsm { psm, dai, gem }) => calls.push(encode_litepsm_call(psm, dai, gem, token_in, Some(leg.amount_in))),
                    Some(SkyExec::DaiUsds { converter, dai, usds }) => calls.push(encode_daiusds_call(converter, dai, usds, token_in, Some(leg.amount_in))),
                    _ => tracing::debug!("encode_merged_cycles: Sky leg not executable"),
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

/// Submit a merged-cycle tx for actual execution on the connected chain
/// (typically an anvil fork during testing). Uses `eth_sendTransaction` with
/// `from` set — anvil signs with its unlocked dev account; on a non-anvil RPC
/// you'd need a real wallet attached to the provider instead.
///
/// Returns the tx hash and the actual profit (decoded from receipt logs or
/// from a balance-of check the caller can do separately).
/// POST a Flashbots JSON-RPC request to the relay with the `X-Flashbots-Signature`
/// header (EIP-191 signature of keccak256(body) by the identity key).
async fn flashbots_post(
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
    let resp = client
        .post(relay)
        .header("content-type", "application/json")
        .header("X-Flashbots-Signature", header)
        .body(body.to_string())
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let txt = resp.text().await.map_err(|e| e.to_string())?;
    serde_json::from_str(&txt).map_err(|e| format!("parse error ({}): {}", e, txt))
}

/// Flashbots execution path — uses a SEPARATE provider/endpoint (the relay) from
/// the read/discovery provider. Each cycle's tx is built + signed locally (never
/// hits the public mempool), pre-simulated via `eth_callBundle` against the next
/// block (reverting cycles are filtered here and never sent — no gas, no mempool
/// exposure), then `eth_sendBundle`'d if the simulation succeeds.
/// Gated by the caller on FLASHBOTS_RELAY being set.
async fn broadcast_cycles_flashbots(
    report: &arlanda::RouteReport,
    router: Address,
    private_key: &str,
    read_rpc_url: &str,
    relay_url: &str,
) {
    use alloy::signers::local::PrivateKeySigner;
    use alloy::network::{EthereumWallet, NetworkTransactionBuilder};
    use alloy::providers::ProviderBuilder;
    use alloy::eips::eip2718::Encodable2718;

    let signer: PrivateKeySigner = match private_key.parse() {
        Ok(s) => s,
        Err(e) => { eprintln!("PRIVATE_KEY parse failed: {}", e); return; }
    };
    let from = signer.address();
    let wallet = EthereumWallet::from(signer.clone());

    // Read provider (separate from the relay): nonce / fees / block / chainid.
    let read_url = match Url::parse(read_rpc_url) {
        Ok(u) => u, Err(e) => { eprintln!("invalid RPC_URL: {}", e); return; }
    };
    let read_provider = ProviderBuilder::new().connect_http(read_url);

    let chain_id = match read_provider.get_chain_id().await {
        Ok(c) => c, Err(e) => { eprintln!("get_chain_id: {}", e); return; }
    };
    let base_nonce = match read_provider.get_transaction_count(from).await {
        Ok(n) => n, Err(e) => { eprintln!("get_transaction_count: {}", e); return; }
    };
    let latest = match read_provider.get_block_by_number(alloy::eips::BlockNumberOrTag::Latest).await {
        Ok(Some(b)) => b, _ => { eprintln!("no latest block"); return; }
    };
    let base_fee = latest.header.base_fee_per_gas.unwrap_or(2_000_000_000) as u128;
    let prio: u128 = 1_500_000_000;
    let max_fee = base_fee * 2 + prio;
    let target_block = latest.header.number + 1;
    let deadline = latest.header.timestamp + 86_400;

    let client = reqwest::Client::new();
    let v4_keys = build_v4_keys(&report.pools);
    let pool_info = &report.pool_info;

    println!(
        "\n--- Flashbots ({}): {} cycles, target block {} (signer {:?}) ---",
        relay_url, report.instructions.len(), target_block, from
    );

    for (i, cycle) in report.instructions.iter().enumerate() {
        let data = encode_cycle_calldata(cycle, pool_info, &v4_keys, deadline, report.profit_token, U256::ZERO);
        // Same (current) nonce for every candidate: these are competing
        // alternatives for one opportunity — only the best valid one can land,
        // the rest are mutually excluded (no gas, never executed).
        let nonce = base_nonce;
        let tx = TransactionRequest {
            from: Some(from),
            to: Some(TxKind::Call(router)),
            input: TransactionInput::new(data.into()),
            gas: Some(12_000_000),
            nonce: Some(nonce),
            chain_id: Some(chain_id),
            max_fee_per_gas: Some(max_fee),
            max_priority_fee_per_gas: Some(prio),
            ..Default::default()
        };
        let envelope = match tx.build(&wallet).await {
            Ok(e) => e,
            Err(e) => { println!("  cycle {}: build/sign failed: {}", i, e); continue; }
        };
        let raw = format!("0x{}", alloy::hex::encode(envelope.encoded_2718()));
        let block_hex = format!("0x{:x}", target_block);

        // 1) eth_callBundle — Flashbots simulation against the target block.
        let sim_body = serde_json::json!({
            "jsonrpc":"2.0","id":1,"method":"eth_callBundle",
            "params":[{"txs":[raw],"blockNumber":block_hex,"stateBlockNumber":"latest"}]
        }).to_string();
        let sim_ok = match flashbots_post(&client, relay_url, &signer, &sim_body).await {
            Ok(v) => {
                let res0 = v.get("result").and_then(|r| r.get("results")).and_then(|a| a.get(0)).cloned();
                match res0 {
                    Some(r) if r.get("error").is_some() || r.get("revert").is_some() => {
                        println!("  cycle {}: sim REVERT -> filtered ({})", i,
                            r.get("revert").or_else(|| r.get("error")).map(|x| x.to_string()).unwrap_or_default());
                        false
                    }
                    Some(_) => { println!("  cycle {}: sim OK", i); true }
                    None => { println!("  cycle {}: sim returned no result ({})", i, v); false }
                }
            }
            Err(e) => { println!("  cycle {}: eth_callBundle failed: {}", i, e); false }
        };
        if !sim_ok { continue; }

        // 2) eth_sendBundle — only the cycles that simulated OK. Sepolia has few
        // Flashbots-connected builders, so a single target block rarely lands;
        // submit the bundle for each of the next FB_BLOCKS blocks to raise the
        // odds one of them is built by a relay-connected builder.
        let fb_blocks: u64 = std::env::var("FLASHBOTS_BLOCKS").ok()
            .and_then(|s| s.parse().ok()).unwrap_or(6);
        let mut last = String::new();
        for b in target_block..target_block + fb_blocks {
            let send_body = serde_json::json!({
                "jsonrpc":"2.0","id":1,"method":"eth_sendBundle",
                "params":[{"txs":[raw],"blockNumber":format!("0x{:x}", b)}]
            }).to_string();
            match flashbots_post(&client, relay_url, &signer, &send_body).await {
                Ok(v) => last = v.get("result").map(|r| r.to_string()).unwrap_or_else(|| v.to_string()),
                Err(e) => { println!("  cycle {}: eth_sendBundle(block {}) failed: {}", i, b, e); }
            }
        }
        println!("  cycle {}: sent bundle (nonce {}, blocks {}..{}) -> {}",
            i, nonce, target_block, target_block + fb_blocks - 1, last);
    }
}

/// Execute validated cycles as Flashbots Protect private transactions: each is
/// signed locally and submitted via plain `eth_sendRawTransaction` to the
/// Protect RPC (`FLASHBOTS_PROTECT`), off the public mempool. Protect builders
/// apply revert protection — a cycle that would revert is simply not included
/// (no gas) — so we fire all of them and only profitable ones can land. This is
/// the single-tx analogue of the relay bundle path; there is no self
/// pre-simulation (Protect does it at inclusion). Read RPC is kept separate for
/// nonce/fee/chainid lookups.
async fn broadcast_cycles_protect(
    report: &arlanda::RouteReport,
    router: Address,
    private_key: &str,
    read_rpc_url: &str,
    protect_url: &str,
) {
    use alloy::signers::local::PrivateKeySigner;
    use alloy::network::{EthereumWallet, NetworkTransactionBuilder};
    use alloy::providers::ProviderBuilder;
    use alloy::eips::eip2718::Encodable2718;

    let signer: PrivateKeySigner = match private_key.parse() {
        Ok(s) => s,
        Err(e) => { eprintln!("PRIVATE_KEY parse failed: {}", e); return; }
    };
    let from = signer.address();
    let wallet = EthereumWallet::from(signer);

    let read_url = match Url::parse(read_rpc_url) {
        Ok(u) => u, Err(e) => { eprintln!("invalid RPC_URL: {}", e); return; }
    };
    let read_provider = ProviderBuilder::new().connect_http(read_url);
    let protect = match Url::parse(protect_url) {
        Ok(u) => u, Err(e) => { eprintln!("invalid FLASHBOTS_PROTECT url: {}", e); return; }
    };
    // Plain provider on the Protect endpoint — used only for eth_sendRawTransaction.
    let protect_provider = ProviderBuilder::new().connect_http(protect);

    let chain_id = match read_provider.get_chain_id().await {
        Ok(c) => c, Err(e) => { eprintln!("get_chain_id: {}", e); return; }
    };
    let base_nonce = match read_provider.get_transaction_count(from).await {
        Ok(n) => n, Err(e) => { eprintln!("get_transaction_count: {}", e); return; }
    };
    let latest = match read_provider.get_block_by_number(alloy::eips::BlockNumberOrTag::Latest).await {
        Ok(Some(b)) => b, _ => { eprintln!("no latest block"); return; }
    };
    let base_fee = latest.header.base_fee_per_gas.unwrap_or(2_000_000_000) as u128;
    let prio: u128 = 1_500_000_000;
    let max_fee = base_fee * 2 + prio;
    let deadline = latest.header.timestamp + 86_400;

    let v4_keys = build_v4_keys(&report.pools);
    let pool_info = &report.pool_info;

    println!(
        "\n--- Flashbots Protect ({}): firing {} cycles from {:?} (base nonce {}) ---",
        protect_url, report.instructions.len(), from, base_nonce
    );
    for (i, cycle) in report.instructions.iter().enumerate() {
        let data = encode_cycle_calldata(cycle, pool_info, &v4_keys, deadline, report.profit_token, U256::ZERO);
        let nonce = base_nonce + i as u64;
        let tx = TransactionRequest {
            from: Some(from),
            to: Some(TxKind::Call(router)),
            input: TransactionInput::new(data.into()),
            gas: Some(2_000_000),
            nonce: Some(nonce),
            chain_id: Some(chain_id),
            max_fee_per_gas: Some(max_fee),
            max_priority_fee_per_gas: Some(prio),
            ..Default::default()
        };
        let envelope = match tx.build(&wallet).await {
            Ok(e) => e,
            Err(e) => { println!("  cycle {}: build/sign failed: {}", i, e); continue; }
        };
        let raw = envelope.encoded_2718();
        match protect_provider.send_raw_transaction(&raw).await {
            Ok(pending) => println!("  cycle {} (nonce {}): submitted to Protect, tx {:?}", i, nonce, *pending.tx_hash()),
            Err(e) => println!("  cycle {} (nonce {}): Protect send failed: {}", i, nonce, e),
        }
    }
    println!("Protect: submitted. Reverting cycles are dropped by builders (no gas); only profitable ones land.");
}

/// Fire each validated cycle as its own arbitrage tx, concurrently, from one
/// signer using sequential nonces (so the parallel sends don't collide on
/// nonce). Some txs will revert — once the first profitable one moves the
/// price, overlapping cycles are no longer profitable — which is the point:
/// we don't know up front which will land, so we fire them all and keep the
/// winners. Gated by the caller on ARBITRAGE_ROUTER + PRIVATE_KEY being set.
async fn broadcast_cycles_parallel(
    report: &arlanda::RouteReport,
    router: Address,
    private_key: &str,
    rpc_url: &str,
) {
    use alloy::signers::local::PrivateKeySigner;
    use alloy::network::EthereumWallet;
    use alloy::providers::ProviderBuilder;

    let signer: PrivateKeySigner = match private_key.parse() {
        Ok(s) => s,
        Err(e) => { eprintln!("PRIVATE_KEY parse failed: {}", e); return; }
    };
    let from = signer.address();
    let url = match Url::parse(rpc_url) {
        Ok(u) => u,
        Err(e) => { eprintln!("invalid RPC_URL for broadcast: {}", e); return; }
    };
    let wprovider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(url);

    // Sequential nonces so the concurrent sends don't collide on nonce.
    let base_nonce = match wprovider.get_transaction_count(from).await {
        Ok(n) => n,
        Err(e) => { eprintln!("get_transaction_count failed: {}", e); return; }
    };
    let latest = wprovider
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
        .await
        .ok()
        .flatten();
    let deadline = latest.as_ref()
        .map(|b| b.header.timestamp + 86_400)
        .unwrap_or(u64::MAX / 2);
    // Explicit EIP-1559 fees from the live base fee. We must set these (and a
    // realistic gas limit) ourselves: the RPC admits a tx only if
    // balance >= gas_limit * max_fee_per_gas + value, and alloy's default filler
    // pairs an aggressive max_fee with our 12M ceiling, which overshoots a
    // modestly-funded testnet wallet. Default 8M gas: a thin-liquidity V4 arb can
    // cross many ticks per hop — a 2-hop Sepolia cycle measured ~4.6M gas (221
    // swap logs) and reverted at a 5M cap (the inner settle `transfer` was gas-
    // starved by the 63/64 rule, surfacing as a WrappedError, not a clean OOG).
    // Leave headroom; override with GAS_LIMIT for tighter pools or low balances.
    let base_fee = latest.as_ref()
        .and_then(|b| b.header.base_fee_per_gas)
        .unwrap_or(2_000_000_000) as u128;
    let prio: u128 = 1_500_000_000;
    let max_fee = base_fee * 2 + prio;
    let gas_limit: u64 = std::env::var("GAS_LIMIT").ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8_000_000);

    let pool_info = &report.pool_info;
    let v4_keys = build_v4_keys(&report.pools);
    let min_profit = U256::ZERO; // router enforces profit; cycles are already validated

    println!(
        "\n--- Parallel broadcast: firing {} cycles from {:?} (base nonce {}) ---",
        report.instructions.len(), from, base_nonce
    );

    let wprovider = &wprovider;
    let futs = report.instructions.iter().enumerate().map(|(i, cycle)| {
        let data = encode_cycle_calldata(
            cycle, pool_info, &v4_keys, deadline, report.profit_token, min_profit,
        );
        let nonce = base_nonce + i as u64;
        async move {
            let tx = TransactionRequest {
                from: Some(from),
                to: Some(TxKind::Call(router)),
                input: TransactionInput::new(data.into()),
                gas: Some(gas_limit),
                nonce: Some(nonce),
                max_fee_per_gas: Some(max_fee),
                max_priority_fee_per_gas: Some(prio),
                ..Default::default()
            };
            match wprovider.send_transaction(tx).await {
                Ok(pending) => {
                    let hash = *pending.tx_hash();
                    match pending.get_receipt().await {
                        Ok(rcpt) => (i, nonce, Ok((hash, rcpt.status()))),
                        Err(e) => (i, nonce, Err(format!("receipt: {}", e))),
                    }
                }
                Err(e) => (i, nonce, Err(format!("send: {}", e))),
            }
        }
    });
    let results = futures::future::join_all(futs).await;
    let mut ok = 0usize;
    for (i, nonce, r) in results {
        match r {
            Ok((hash, true)) => { ok += 1; println!("  cycle {} (nonce {}): SUCCESS tx {:?}", i, nonce, hash); }
            Ok((hash, false)) => println!("  cycle {} (nonce {}): reverted tx {:?}", i, nonce, hash),
            Err(e) => println!("  cycle {} (nonce {}): {}", i, nonce, e),
        }
    }
    println!("Parallel broadcast: {}/{} cycles landed on-chain", ok, report.instructions.len());
}

/// Map a validated cycle to `DragonArbExecutor.Leg[]`. Each leg is tagged V2/V3
/// from `pool_info`, with the chain-appropriate DragonSwap router and (for V3)
/// the pool fee. Returns `None` if a leg isn't a V2/V3 pool (the executor only
/// handles those).
fn cycle_to_legs(
    cycle: &[TradeInstruction],
    pools: &[arlanda::pool::AnyPool],
    chain: Chain,
) -> Option<Vec<IDragonArbExecutor::Leg>> {
    use arlanda::pool::AnyPool;
    let v2_router = constants::uniswap_v2_router(chain);
    let v3_router = constants::uniswap_v3_router(chain);
    let by_id: HashMap<Address, &AnyPool> = pools.iter().map(|p| (p.metadata().id, p)).collect();

    let mut legs = Vec::with_capacity(cycle.len());
    for leg in cycle {
        let pool = by_id.get(&leg.pool_id)?;
        let meta = pool.metadata();
        // EVM-only executor calldata: recover raw token addresses, fail closed.
        let token_in = leg.token_in.as_evm().ok()?;
        let token_out = leg.token_out.as_evm().ok()?;
        let kaia_leg = match meta.dex_type {
            DexType::UniswapV2 => IDragonArbExecutor::Leg {
                kind: 0, router: v2_router, tokenIn: token_in, tokenOut: token_out,
                fee: alloy::primitives::Uint::<24, 1>::ZERO,
            },
            DexType::UniswapV3 => IDragonArbExecutor::Leg {
                kind: 1, router: v3_router, tokenIn: token_in, tokenOut: token_out,
                fee: alloy::primitives::Uint::<24, 1>::from(meta.fee_ppm),
            },
            DexType::KlaySwap => {
                // KLAYswap: router = the pool (exchange) itself; tokenIn/Out are
                // the pool's ON-CHAIN tokens (0x0 for the native-KAIA side) so the
                // executor can wrap/unwrap at that boundary.
                let AnyPool::KlaySwap(ks) = pool else { return None };
                IDragonArbExecutor::Leg {
                    kind: 2,
                    router: leg.pool_id,
                    tokenIn: ks.onchain_token(token_in)?,
                    tokenOut: ks.onchain_token(token_out)?,
                    fee: alloy::primitives::Uint::<24, 1>::ZERO,
                }
            }
            // Solidly/Velodrome-fork (Equilibre): kind 3, router = the chain's
            // Solidly router, `fee` field carries the stable flag (0=volatile,
            // 1=stable) since the leg has no V3 fee tier.
            DexType::VelodromeV2Volatile | DexType::VelodromeV2Stable => {
                let router = constants::solidly_router(chain)?;
                let stable = matches!(meta.dex_type, DexType::VelodromeV2Stable);
                IDragonArbExecutor::Leg {
                    kind: 3,
                    router,
                    tokenIn: token_in,
                    tokenOut: token_out,
                    fee: alloy::primitives::Uint::<24, 1>::from(if stable { 1u32 } else { 0u32 }),
                }
            }
            _ => return None, // executor handles V2/V3/KLAYswap/Solidly
        };
        legs.push(kaia_leg);
    }
    Some(legs)
}

/// Pick a DragonSwap pool to flash-borrow `need` of `profit_token` from: a pool
/// holding profit_token, NOT used in the cycle (it's reentrancy-locked during its
/// own flash callback), with >= 2x the borrow in reserve. Returns `(pool, is_v3)`
/// and PREFERS V3 (deeper liquidity — V2 pools are often too shallow to flash a
/// meaningful size). Falls back to V2 only if no V3 pool qualifies.
fn find_flash_pool(
    pools: &[arlanda::pool::AnyPool],
    profit_token: TokenId,
    cycle: &[TradeInstruction],
    need: U256,
) -> Option<(Address, bool)> {
    use arlanda::pool::AnyPool;
    let in_cycle: std::collections::HashSet<Address> = cycle.iter().map(|l| l.pool_id).collect();
    let need2 = need.saturating_mul(U256::from(2u64));
    let qualifies = |p: &AnyPool| -> bool {
        let m = p.metadata();
        if in_cycle.contains(&m.id) { return false; }
        let (r0, r1) = p.reserves();
        let side = if TokenId::evm(m.tokens[0]) == profit_token { Some(r0) }
            else if TokenId::evm(m.tokens[1]) == profit_token { Some(r1) } else { None };
        side.map(|r| r >= need2).unwrap_or(false)
    };
    // Prefer V3 (deeper), then V2.
    pools.iter().find(|p| matches!(p, AnyPool::UniswapV3(_)) && qualifies(p))
        .map(|p| (p.metadata().id, true))
        .or_else(|| pools.iter().find(|p| matches!(p, AnyPool::UniswapV2(_)) && qualifies(p))
            .map(|p| (p.metadata().id, false)))
}

/// Execute validated cycles on Kaia/DragonSwap via the V4-independent
/// `DragonArbExecutor`. Approves the profit token (cycle start token) to the
/// executor once, then sends one `executeCycle` per cycle sequentially. The
/// signer must already hold the start token (e.g. WKAIA). `minOut == startAmount`
/// is a no-loss floor; the executor returns the full output and reverts below it.
async fn broadcast_cycles_kaia(
    report: &arlanda::RouteReport,
    executor: Address,
    private_key: &str,
    rpc_url: &str,
    chain: Chain,
) {
    use alloy::signers::local::PrivateKeySigner;
    use alloy::network::EthereumWallet;
    use alloy::providers::ProviderBuilder;

    let signer: PrivateKeySigner = match private_key.parse() {
        Ok(s) => s,
        Err(e) => { eprintln!("PRIVATE_KEY parse failed: {}", e); return; }
    };
    let from = signer.address();
    let url = match Url::parse(rpc_url) {
        Ok(u) => u,
        Err(e) => { eprintln!("invalid RPC_URL for Kaia broadcast: {}", e); return; }
    };
    let wprovider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(url);

    let profit_token = report.profit_token;
    // EVM-only execution path: recover the raw profit-token address for calldata
    // targets and executor args; fail closed (abort this broadcast) on a non-EVM token.
    let profit_token_addr = match profit_token.as_evm() {
        Ok(a) => a,
        Err(e) => { eprintln!("Kaia broadcast: non-EVM profit token: {e}; aborting"); return; }
    };
    let simulate_only = std::env::var("KAIA_SIMULATE_ONLY").is_ok();
    let flash = std::env::var("KAIA_FLASH").is_ok();
    let latest = wprovider.get_block_by_number(alloy::eips::BlockNumberOrTag::Latest).await.ok().flatten();
    let deadline = latest.as_ref().map(|b| b.header.timestamp + 86_400).unwrap_or(u64::MAX / 2);
    let base_fee = latest.as_ref().and_then(|b| b.header.base_fee_per_gas).unwrap_or(50_000_000_000) as u128;
    let prio: u128 = 1_000_000_000;
    let max_fee = base_fee * 2 + prio;
    const GAS_LIMIT: u64 = 1_500_000;

    // Total start amount we need approved = sum of each cycle's leg0 input.
    let total_start: U256 = report.instructions.iter()
        .filter_map(|c| c.first().map(|l| l.amount_in))
        .fold(U256::ZERO, |a, b| a.saturating_add(b));

    println!(
        "\n--- Kaia executeCycle broadcast: {} cycles from {:?} via executor {:?} ---",
        report.instructions.len(), from, executor
    );

    // Verify the signer holds enough start token (caller-funded path only). Flash
    // mode pulls nothing from the caller, so balance/approval are not required.
    if !flash {
        match wprovider.call(TransactionRequest {
            to: Some(TxKind::Call(profit_token_addr)),
            input: TransactionInput::new(IERC20::balanceOfCall { account: from }.abi_encode().into()),
            ..Default::default()
        }).await {
            Ok(ret) => {
                let bal = U256::from_be_slice(&ret);
                println!("  start-token balance: {} (need >= {})", bal, total_start);
                if bal < total_start {
                    eprintln!("  insufficient start-token balance — wrap/fund {:?} first; aborting", profit_token);
                    return;
                }
            }
            Err(e) => { eprintln!("  balance check failed: {}; aborting", e); return; }
        }
    } else {
        println!("  flash mode: borrowing the cycle's start amount via DragonSwap flash (no upfront capital)");
    }

    let nonce = match wprovider.get_transaction_count(from).await {
        Ok(n) => n, Err(e) => { eprintln!("nonce fetch failed: {}", e); return; }
    };
    // Approve the executor for the start token. Skipped in simulate-only mode and
    // in flash mode (flash funds the cycle from the pool, pulling nothing from us).
    if !simulate_only && !flash {
        let approve_data = IERC20::approveCall { spender: executor, amount: U256::MAX }.abi_encode();
        let approve_tx = TransactionRequest {
            from: Some(from), to: Some(TxKind::Call(profit_token_addr)),
            input: TransactionInput::new(approve_data.into()),
            gas: Some(120_000), nonce: Some(nonce),
            max_fee_per_gas: Some(max_fee), max_priority_fee_per_gas: Some(prio),
            ..Default::default()
        };
        match wprovider.send_transaction(approve_tx).await {
            Ok(p) => { let _ = p.get_receipt().await; println!("  approved executor for start token"); }
            Err(e) => { eprintln!("  approve failed: {}; aborting", e); return; }
        }
    }

    // Flash mode sends no approve tx, so the first cycle tx uses `nonce` itself.
    // Caller-funded mode consumed `nonce` on the approve, so it starts at nonce+1.
    let mut next_nonce = if flash { nonce } else { nonce + 1 };
    let mut ok = 0usize;
    for (i, cycle) in report.instructions.iter().enumerate() {
        let Some(legs) = cycle_to_legs(cycle, &report.pools, chain) else {
            println!("  cycle {}: skipped (unsupported leg type)", i);
            continue;
        };
        let start_amount = cycle.first().map(|l| l.amount_in).unwrap_or(U256::ZERO);
        if start_amount.is_zero() { println!("  cycle {}: skipped (zero start)", i); continue; }
        let data = if flash {
            let Some((pool, is_v3)) = find_flash_pool(&report.pools, profit_token, cycle, start_amount) else {
                println!("  cycle {}: skipped (no flash pool holding {:?} outside the cycle)", i, profit_token);
                continue;
            };
            println!("  cycle {}: flash {} pool {:?}, borrow {}", i, if is_v3 { "V3" } else { "V2" }, pool, start_amount);
            if is_v3 {
                IDragonArbExecutor::executeCycleFlashV3Call {
                    legs,
                    flashPool: pool,
                    borrowAmount: start_amount,
                    profitToken: profit_token_addr,
                    minProfit: U256::ZERO,
                    deadline: U256::from(deadline),
                }.abi_encode()
            } else {
                IDragonArbExecutor::executeCycleFlashCall {
                    legs,
                    flashPair: pool,
                    borrowAmount: start_amount,
                    profitToken: profit_token_addr,
                    minProfit: U256::ZERO, // executor still reverts if it can't repay + profit
                    deadline: U256::from(deadline),
                }.abi_encode()
            }
        } else {
            IDragonArbExecutor::executeCycleCall {
                legs,
                startAmount: start_amount,
                profitToken: profit_token_addr,
                minOut: start_amount, // no-loss floor; executor reverts below this
                deadline: U256::from(deadline),
            }.abi_encode()
        };

        // Pre-execution simulation. Kaia has no Flashbots / private mempool, so
        // there's no builder-side revert protection: a naive send burns gas if
        // the cycle reverts (e.g. another searcher moved the pool, or our size
        // is stale). eth_call runs the EXACT executeCycle (transferFrom + every
        // swap leg + the minOut check) against current state without committing,
        // returning the realized `out` or the revert. We send the real tx only
        // when the sim succeeds. (A front-run between sim and send still just
        // trips the executor's minOut floor → revert, losing gas but no principal.)
        let sim_tx = TransactionRequest {
            from: Some(from), to: Some(TxKind::Call(executor)),
            input: TransactionInput::new(data.clone().into()),
            ..Default::default()
        };
        match wprovider.call(sim_tx).await {
            Ok(ret) => {
                if flash {
                    // executeCycleFlash has no return value; a non-reverting
                    // eth_call means the cycle repays the flash + clears minProfit.
                    println!("  cycle {}: eth_call OK (flash) — repays borrow + profit, no revert", i);
                } else {
                    let out = U256::from_be_slice(ret.as_ref());
                    println!(
                        "  cycle {}: eth_call OK — simulated out={} (start={}, net +{})",
                        i, out, start_amount, out.saturating_sub(start_amount)
                    );
                }
            }
            Err(e) => { println!("  cycle {}: eth_call reverted — skipping (no gas spent): {}", i, e); continue; }
        }
        if simulate_only {
            println!("  cycle {}: KAIA_SIMULATE_ONLY set — not broadcasting", i);
            continue;
        }

        let tx = TransactionRequest {
            from: Some(from), to: Some(TxKind::Call(executor)),
            input: TransactionInput::new(data.into()),
            gas: Some(GAS_LIMIT), nonce: Some(next_nonce),
            max_fee_per_gas: Some(max_fee), max_priority_fee_per_gas: Some(prio),
            ..Default::default()
        };
        next_nonce += 1;
        match wprovider.send_transaction(tx).await {
            Ok(pending) => {
                let hash = *pending.tx_hash();
                match pending.get_receipt().await {
                    Ok(rcpt) if rcpt.status() => { ok += 1; println!("  cycle {}: SUCCESS tx {:?}", i, hash); }
                    Ok(_) => println!("  cycle {}: reverted tx {:?}", i, hash),
                    Err(e) => println!("  cycle {}: receipt error: {}", i, e),
                }
            }
            Err(e) => println!("  cycle {}: send failed: {}", i, e),
        }
    }
    println!("Kaia executeCycle broadcast: {}/{} cycles landed", ok, report.instructions.len());
}

#[allow(clippy::too_many_arguments)] // transaction submission naturally requires all routing + signing parameters
async fn submit_merged_cycles_tx(
    provider: &impl Provider,
    router: Address,
    from: Address,
    cycles: &[Vec<TradeInstruction>],
    pool_info: &HashMap<Address, (DexType, u32)>,
    v4_keys: &HashMap<Address, V4Key>,
    profit_token: TokenId,
    min_profit: U256,
) -> Result<alloy::primitives::TxHash, ArlandaError> {
    let block = provider
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
        .await
        .map_err(|e| ArlandaError::RpcError(format!("get_block failed: {}", e)))?
        .ok_or_else(|| ArlandaError::RpcError("block not found".into()))?;
    // Generous deadline: 24 hours from current block. V3 router checks
    // `block.timestamp <= deadline`, and on anvil the wall-clock and block-time
    // can drift apart between eth_call simulation and real tx execution.
    let deadline = block.header.timestamp + 86400;

    let data = encode_merged_cycles(cycles, pool_info, v4_keys, deadline, profit_token, min_profit)
        .ok_or_else(|| ArlandaError::InvalidState("encode_merged_cycles: no usable cycles".to_string()))?;

    let tx = TransactionRequest {
        from: Some(from),
        to: Some(TxKind::Call(router)),
        input: TransactionInput::new(data.into()),
        gas: Some(20_000_000),
        ..Default::default()
    };

    let pending = provider
        .send_transaction(tx)
        .await
        .map_err(|e| ArlandaError::RpcError(format!("send_transaction failed: {}", e)))?;
    let hash = *pending.tx_hash();
    let _receipt = pending
        .get_receipt()
        .await
        .map_err(|e| ArlandaError::RpcError(format!("get_receipt failed: {}", e)))?;
    Ok(hash)
}

/// Simulate ALL profit_token cycles merged into one multicall via `eth_call`.
async fn simulate_merged_cycles_onchain(
    provider: &impl Provider,
    router: Address,
    cycles: &[Vec<TradeInstruction>],
    pool_info: &HashMap<Address, (DexType, u32)>,
    v4_keys: &HashMap<Address, V4Key>,
    profit_token: TokenId,
    min_profit: U256,
) -> Result<U256, ArlandaError> {
    let router_code_len = contract_code_len(provider, router).await?;
    if router_code_len == 0 {
        return Err(ArlandaError::InvalidState(format!(
            "router {:?} has no code at the current RPC endpoint",
            router
        )));
    }

    let block = provider
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
        .await
        .map_err(|e| ArlandaError::RpcError(format!("get_block failed: {}", e)))?
        .ok_or_else(|| ArlandaError::RpcError("block not found".into()))?;
    // Generous deadline: 24 hours from current block. V3 router checks
    // `block.timestamp <= deadline`, and on anvil the wall-clock and block-time
    // can drift apart between eth_call simulation and real tx execution.
    let deadline = block.header.timestamp + 86400;

    let data = encode_merged_cycles(cycles, pool_info, v4_keys, deadline, profit_token, min_profit)
        .ok_or_else(|| ArlandaError::InvalidState("encode_merged_cycles: no usable cycles".to_string()))?;

    let tx = TransactionRequest {
        to: Some(TxKind::Call(router)),
        input: TransactionInput::new(data.into()),
        gas: Some(20_000_000),
        ..Default::default()
    };

    let result: Bytes = provider
        .call(tx).block(BlockId::latest())
        .await
        .map_err(|e| ArlandaError::RpcError(format!("eth_call failed: {}", e)))?;

    let profit: U256 = IArbitrageRouter::multicallCall::abi_decode_returns(&result)
        .map_err(|e| ArlandaError::RpcError(format!("decode returns failed: {}", e)))?;
    Ok(profit)
}

/// Send an **eth_call** to simulate the arbitrage cycle on-chain.
/// The router contract uses Uniswap V4 flash accounting (take/settle),
/// so no ETH value is needed.
async fn simulate_cycle_onchain(
    provider: &impl Provider,
    router: Address,
    cycle: &[TradeInstruction],
    pool_info: &HashMap<Address, (DexType, u32)>,
    v4_keys: &HashMap<Address, V4Key>,
    profit_token: TokenId,
    min_profit: U256,
) -> Result<U256, ArlandaError> {
    let router_code_len = contract_code_len(provider, router).await?;
    if router_code_len == 0 {
        return Err(ArlandaError::InvalidState(format!(
            "router {:?} has no code at the current RPC endpoint; use a forked or seeded chain",
            router
        )));
    }

    let block = provider
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
        .await
        .map_err(|e| ArlandaError::RpcError(format!("get_block failed: {}", e)))?
        .ok_or_else(|| ArlandaError::RpcError("block not found".into()))?;
    let block_ts: u64 = block.header.timestamp;
    let deadline = block_ts + 86400; // +1 hour
    let data = encode_cycle_calldata(cycle, pool_info, v4_keys, deadline, profit_token, min_profit);

    let tx = TransactionRequest {
        to: Some(TxKind::Call(router)),
        input: TransactionInput::new(data.into()),
        gas: Some(10_000_000),
        ..Default::default()
    };

    let result: Bytes = provider
        .call(tx).block(BlockId::latest())
        .await
        .map_err(|e| ArlandaError::RpcError(format!("eth_call failed: {}", e)))?;

    let profit: U256 = IArbitrageRouter::multicallCall::abi_decode_returns(&result)
        .map_err(|e| ArlandaError::RpcError(format!("decode returns failed: {}", e)))?;

    Ok(profit)
}

/// Refine raw MPO instructions by replacing each `amount_out` with the actual
/// on-chain quote from V3 QuoterV2 (or V2 router's `getAmountsOut`). Without
/// this, the in-memory MPO outputs are over-optimistic and the running balance
/// simulation in `encode_mpo_dag` cascades errors into mid-chain STF reverts.
///
/// Parallelised with `futures::stream::buffer_unordered` so all N quotes run
/// concurrently on the provider's connection pool — turns a 100-instruction
/// refinement from ~100s (serial) into ~3-5s on a local fork.
async fn refine_mpo_amounts<P: Provider + Clone + 'static>(
    raw: &[TradeInstruction],
    pools: &[arlanda::pool::AnyPool],
    provider: &P,
) -> Vec<TradeInstruction> {
    use futures::stream::{self, StreamExt};

    let pool_idx: HashMap<Address, &arlanda::pool::AnyPool> = pools
        .iter()
        .map(|p| (p.metadata().id, p))
        .collect();

    let futures = raw.iter().map(|inst| {
        let provider = provider.clone();
        let pool = pool_idx.get(&inst.pool_id).copied();
        let inst = inst.clone();
        async move {
            let mut new_inst = inst.clone();
            // EVM-only consumer: recover raw token addresses; skip refinement on a
            // non-EVM leg (keeps the original amount — fail closed, no bad quote).
            if let (Some(pool), Ok(token_in), Ok(token_out)) =
                (pool, inst.token_in.as_evm(), inst.token_out.as_evm())
            {
                match pool.eth_call_quote(&provider, token_in, token_out, inst.amount_in).await {
                    Ok(q) if q.amount_out > U256::ZERO => {
                        new_inst.amount_out = q.amount_out;
                    }
                    _ => {}
                }
            }
            new_inst
        }
    });

    // 8 concurrent in-flight RPC calls. Anvil forks fetch state from the
    // upstream RPC on-demand, and the upstream (Alchemy free tier here) rate-
    // limits at ~5-10 concurrent. Higher concurrency causes HTTP 429.
    stream::iter(futures).buffer_unordered(8).collect::<Vec<_>>().await
}

/// Simulate the full MPO DAG (all raw per-pool δ instructions in one unlock())
/// via `eth_call`. Returns the profit reported by the router. Errors include
/// the router's `CycleUnprofitable`, `V2SwapFailed`, `V3SwapFailed`, or
/// `InsufficientProfit` revert data — those are the most useful diagnostics.
async fn simulate_mpo_dag_onchain<P: Provider + Clone + 'static>(
    provider: &P,
    router: Address,
    raw_instructions: &[TradeInstruction],
    pools: &[arlanda::pool::AnyPool],
    pool_info: &HashMap<Address, (DexType, u32)>,
    profit_token: TokenId,
    min_profit: U256,
) -> Result<U256, ArlandaError> {
    let router_code_len = contract_code_len(provider, router).await?;
    if router_code_len == 0 {
        return Err(ArlandaError::InvalidState(format!(
            "router {:?} has no code at the current RPC endpoint",
            router
        )));
    }

    let block = provider
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
        .await
        .map_err(|e| ArlandaError::RpcError(format!("get_block failed: {}", e)))?
        .ok_or_else(|| ArlandaError::RpcError("block not found".into()))?;
    let block_ts: u64 = block.header.timestamp;
    let deadline = block_ts + 86400;

    // Refine amounts via on-chain quotes so the running-balance scheduler in
    // encode_mpo_dag uses realistic numbers (not the in-memory optimistic ones).
    let refined = refine_mpo_amounts(raw_instructions, pools, provider).await;
    tracing::info!("refine_mpo_amounts: refined {} instructions via on-chain quotes", refined.len());

    let v4_keys = build_v4_keys(pools);
    let data = encode_mpo_dag(&refined, pool_info, &v4_keys, deadline, profit_token, min_profit)
        .ok_or_else(|| ArlandaError::InvalidState("encode_mpo_dag failed (empty/unschedulable instructions)".to_string()))?;

    let tx = TransactionRequest {
        to: Some(TxKind::Call(router)),
        input: TransactionInput::new(data.into()),
        gas: Some(30_000_000), // larger budget — DAG may have many legs
        ..Default::default()
    };

    let result: Bytes = provider
        .call(tx).block(BlockId::latest())
        .await
        .map_err(|e| ArlandaError::RpcError(format!("eth_call failed: {}", e)))?;

    let profit: U256 = IArbitrageRouter::multicallCall::abi_decode_returns(&result)
        .map_err(|e| ArlandaError::RpcError(format!("decode returns failed: {}", e)))?;

    Ok(profit)
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

/// Resolve the target chain from the `CHAIN` env var (default Ethereum).
fn parse_chain() -> Chain {
    std::env::var("CHAIN")
        .ok()
        .map(|s| match s.to_lowercase().as_str() {
            "arbitrum" => Chain::Arbitrum,
            "optimism" => Chain::Optimism,
            "base" => Chain::Base,
            "polygon" => Chain::Polygon,
            "monad" => Chain::Monad,
            "unichain" => Chain::Unichain,
            "zksync" | "era" | "zksync-era" => Chain::Zksync,
            "sepolia" => Chain::Sepolia,
            "kaia" | "klaytn" | "cypress" => Chain::Kaia,
            "kairos" | "baobab" => Chain::KaiaKairos,
            "kava" => Chain::Kava,
            "kava-testnet" | "kavatestnet" => Chain::KavaTestnet,
            "tempo" => Chain::Tempo,
            "tempo-testnet" | "moderato" => Chain::TempoTestnet,
            "arc" | "5042002" => Chain::Arc,
            "osmosis" | "osmosis-1" => Chain::Osmosis,
            _ => Chain::Ethereum,
        })
        .unwrap_or(Chain::Ethereum)
}

/// Register the chain's DEX discoveries from the config-driven registry.
fn wire_discovery<P: Provider + Clone + 'static>(
    engine: &mut Engine<P>,
    config: &constants::ChainConfig,
    chain: Chain,
) {
    // Operator knob: `DEX_ONLY=name1,name2` restricts discovery to those DEX
    // entries (by `DexEntry.name`). Useful for fork tests where refreshing the
    // full venue set against a lazily-fetched fork is prohibitively slow.
    let filtered: Vec<arlanda::registry::DexEntry>;
    let dexes: &[arlanda::registry::DexEntry] = match std::env::var("DEX_ONLY") {
        Ok(list) if !list.trim().is_empty() => {
            let want: std::collections::HashSet<&str> = list.split(',').map(|s| s.trim()).collect();
            filtered = config.dexes.iter().filter(|d| want.contains(d.name)).copied().collect();
            tracing::info!("DEX_ONLY set: {} of {} entries active", filtered.len(), config.dexes.len());
            &filtered
        }
        _ => config.dexes,
    };
    let discoveries = arlanda::registry::build_discoveries(dexes, "1002e50af6d7c36e73dd4025908b89b7", chain);
    let n_disc = discoveries.len();
    for disc in discoveries {
        engine.add_discovery(disc);
    }
    tracing::info!("registry: {} discovery target(s) enabled for {:?}", n_disc, chain);
}

/// `WS_SUB=1` mode: spawn a real-time Sync/Swap subscription that keeps the
/// engine's cached topology fresh via push, then solve on the live topology for
/// a few ticks without per-call refresh.
async fn run_ws_mode<P: Provider + Clone + Send + core::marker::Sync + 'static>(
    engine: Engine<P>,
    chain: Chain,
    profit_token: TokenId,
) {
    use std::sync::Arc;
    use std::time::Duration;
    use alloy::providers::{ProviderBuilder, WsConnect};

    let ws_url = std::env::var("WS_RPC_URL").unwrap_or_else(|_| "ws://localhost:8545".to_string());
    let ticks: u64 = std::env::var("WS_TICKS").ok().and_then(|s| s.parse().ok()).unwrap_or(5);
    let tick_secs: u64 = std::env::var("WS_TICK_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(3);

    println!("\n=== WebSocket log-subscription mode: {} ===", ws_url);

    let ws = match ProviderBuilder::new().connect_ws(WsConnect::new(ws_url.clone())).await {
        Ok(p) => p,
        Err(e) => { eprintln!("failed to connect WS provider at {}: {}", ws_url, e); return; }
    };

    let engine = Arc::new(engine);
    let _sub = match engine.clone().spawn_log_subscription(ws, chain, profit_token).await {
        Ok(handle) => handle,
        Err(e) => { eprintln!("spawn_log_subscription failed: {}", e); return; }
    };
    println!("WS subscription spawned; topology now push-updated. Solving on live topology...");

    // Per-tick mode:
    //  - default: ANALYTIC fast-tick (~40 ms) — loop-solver + closed-form analytic
    //    on the live (push-updated) topology, NO on-chain validation. On ZKsync the
    //    Quoter validation is ~110 s/tick of serial eth_calls; the analytic is the
    //    detection signal (MEMPOOL_BACKRUN pattern). Monitor-only.
    //  - WS_FULL_VALIDATE=1: old behavior (full validated route per tick).
    //  - WS_CONFIRM_USD=<n>: in fast mode, run ONE full validation to confirm a tick
    //    whose analytic best clears $n (so you pay the ~110 s only on a real hit).
    let full_validate = std::env::var("WS_FULL_VALIDATE").map(|v| v == "1" || v == "true").unwrap_or(false);
    let confirm_usd: f64 = std::env::var("WS_CONFIRM_USD").ok().and_then(|s| s.parse().ok()).unwrap_or(f64::INFINITY);
    println!(
        "tick mode: {} (WS_FULL_VALIDATE={}, WS_CONFIRM_USD={})",
        if full_validate { "FULL-VALIDATE" } else { "ANALYTIC fast-tick" },
        full_validate, if confirm_usd.is_finite() { format!("${:.0}", confirm_usd) } else { "off".into() }
    );

    // EraVM sidecar for exact on-hit confirmation — spawned lazily on the first
    // analytic hit that clears WS_CONFIRM_USD, then reused (warm fork) across ticks.
    let eravm_bin = arlanda::eravm_client::EravmClient::default_bin();
    let mut eravm: Option<arlanda::eravm_client::EravmClient> = None;

    for i in 1..=ticks {
        let started = std::time::Instant::now();
        if full_validate {
            match engine.find_best_route_async(chain, profit_token).await {
                Ok(report) => println!(
                    "Tick {}: validated in {:?} (no refresh — WS-driven), cycles={}, est_profit={}",
                    i, started.elapsed(), report.instructions.len(), report.estimated_net_profit
                ),
                Err(e) => println!("Tick {}: {} (in {:?})", i, e, started.elapsed()),
            }
        } else {
            let t = engine.analytic_tick(chain, profit_token).await;
            // Chain-correct USD: scale by the profit token's real decimals (18 WETH,
            // 6 USDC) and a price (PROFIT_TOKEN_USD env, else $1 for ≤8-dec stable
            // bases / $3000 for 18-dec ETH-like). Without this, a USDC-base chain
            // (Arc) shows $0.00 and the confirm never fires.
            let price = std::env::var("PROFIT_TOKEN_USD").ok().and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(if t.profit_token_decimals <= 8 { 1.0 } else { 3000.0 });
            let usd = t.best_profit_wei / 10f64.powi(t.profit_token_decimals as i32) * price;
            println!(
                "Tick {}: ANALYTIC best=${:.2} ({:.0} base-units @ {}dec, {}-leg) | {} cycles, {} profitable | {:?}",
                i, usd, t.best_profit_wei, t.profit_token_decimals, t.best_cycle_len, t.n_cycles, t.n_profitable, started.elapsed()
            );
            if usd >= confirm_usd && !t.best_cycle.is_empty() {
                let c0 = std::time::Instant::now();
                if engine.has_revm_validator() {
                    // EVM chain (Ethereum/Arc/Base/…): confirm in-process via revm — the
                    // full revm-validated route (exact contract math, no per-leg RPC, no
                    // sidecar). This is what makes the WS fast-tick usable on Ethereum.
                    match engine.find_best_route_async(chain, profit_token).await {
                        Ok(r) => println!(
                            "   ↳ CONFIRM (revm in-process, ${:.0}+ analytic): validated cycles={} est_profit={} in {:?}",
                            confirm_usd, r.instructions.len(), r.estimated_net_profit, c0.elapsed()
                        ),
                        Err(e) => println!("   ↳ CONFIRM (revm): {} in {:?}", e, c0.elapsed()),
                    }
                } else {
                    // ZKsync (zkEVM, no revm): confirm via the out-of-process EraVM sidecar.
                    if eravm.is_none() {
                        match arlanda::eravm_client::EravmClient::spawn(&eravm_bin).await {
                            Ok(cl) => eravm = Some(cl),
                            Err(e) => eprintln!(
                                "   ↳ CONFIRM: eravm sidecar spawn failed ({}); set ERAVM_VALIDATOR_BIN to the built binary",
                                e
                            ),
                        }
                    }
                    if let Some(cl) = eravm.as_mut() {
                        let block = engine.current_block().await;
                        match engine.confirm_cycle_via_sidecar(&t.best_cycle, cl, block, &[]).await {
                            Some((inp, out)) => {
                                let profit = out.saturating_sub(inp);
                                let pusd = arlanda::pool::u256_to_f64(profit)
                                    / 10f64.powi(t.profit_token_decimals as i32) * price;
                                println!(
                                    "   ↳ CONFIRM (EraVM sidecar, ${:.0}+ analytic): in={} out={} REAL profit={} base-units (~${:.2}) in {:?}",
                                    confirm_usd, inp, out, profit, pusd, c0.elapsed()
                                );
                            }
                            None => println!(
                                "   ↳ CONFIRM (EraVM sidecar): cycle reverted / unquotable in {:?}",
                                c0.elapsed()
                            ),
                        }
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(tick_secs)).await;
    }
    println!("WS demo finished (subscription aborted on drop).");
}

/// `BG_ROUTE_LOOP=1` mode: run the periodic background refresh loop and sample
/// the cached snapshot for a few ticks (the hot-loop read pattern).
async fn run_background_mode<P: Provider + Clone + Send + core::marker::Sync + 'static>(
    engine: Engine<P>,
    chain: Chain,
    profit_token: TokenId,
) {
    use std::time::Duration;
    let interval_secs: u64 = std::env::var("BG_ROUTE_INTERVAL_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
    let ticks: u64 = std::env::var("BG_ROUTE_TICKS").ok().and_then(|s| s.parse().ok()).unwrap_or(3);

    println!("\n=== Background route updater: interval={}s, observe {} ticks ===", interval_secs, ticks);

    let finder = arlanda::BackgroundRouteFinder::new(engine, chain, profit_token, Duration::from_secs(interval_secs));

    let t0 = std::time::Instant::now();
    match finder.wait_for_first(Duration::from_secs(600)).await {
        Some(snap) => println!(
            "First snapshot #{}: cycles={}, est_profit={}, arrived after {:?}",
            snap.generation, snap.report.instructions.len(), snap.report.estimated_net_profit, t0.elapsed()
        ),
        None => { println!("WARN: first snapshot didn't arrive in 300s"); return; }
    }

    for i in 1..=ticks {
        tokio::time::sleep(Duration::from_secs(interval_secs)).await;
        match finder.latest().await {
            Some(snap) => println!(
                "Tick {}: latest snapshot #{} (computed {:?} ago), cycles={}, est_profit={}",
                i, snap.generation, snap.computed_at.elapsed(), snap.report.instructions.len(), snap.report.estimated_net_profit
            ),
            None => println!("Tick {}: no snapshot available", i),
        }
    }
    println!("Background updater demo finished (cache dropped, task aborted).");
}

/// Demo/inspection-only on-chain simulations (gated on `ARBITRAGE_ROUTER`):
/// per-cycle eth_call profit, component-split vs all-merged comparison, optional
/// real submission (`SUBMIT_TX=1`), and the experimental MPO-DAG path. This is a
/// harness for the V4 router on Ethereum-family chains; it does not run the
/// active chain's real execution (that happens before this is called).
async fn run_onchain_diagnostics<P: Provider + Clone + 'static>(
    provider_for_tx: &P,
    report: &arlanda::RouteReport,
) {
            // --- Debug: print pool_info for all cycles ---
            println!("\n--- Pool Info Diagnostic ---");
            for (i, cycle) in report.instructions.iter().enumerate() {
                println!("Cycle {}: {} steps", i, cycle.len());
                for (j, step) in cycle.iter().enumerate() {
                    let (dex_type, fee_bps) = report.pool_info
                        .get(&step.pool_id).copied()
                        .unwrap_or_else(|| {
                            eprintln!("WARN: cycle {} step {} pool {:?} not in pool_info", i, j, step.pool_id);
                            (DexType::UniswapV2, 0)
                        });
                    println!("  Step {}: pool={:?} dex_type={:?} fee_bps={} tokens={}→{}", j, step.pool_id, dex_type, fee_bps, step.token_in, step.token_out);
                }
            }

            // --- On-chain simulation via eth_call ---
            if let Some(router_addr) = resolve_arbitrage_router() {
                println!("\n--- On-chain simulation (eth_call) ---");
                println!("Router contract: {:?}", router_addr);

                match contract_code_len(&provider_for_tx, router_addr).await {
                    Ok(0) => {
                        println!("WARN: router has no deployed code on the current RPC endpoint");
                        println!("WARN: if this is a blank local anvil node, fork or seed mainnet state before running eth_call");
                    }
                    Ok(len) => {
                        println!("Router code size: {} bytes", len);
                    }
                    Err(e) => {
                        println!("WARN: could not inspect router code: {}", e);
                    }
                }

                let min_profit = U256::from(1_000_000_000_000_000u128); // 0.001 ETH floor

                let pool_info = &report.pool_info;
                let v4_keys = build_v4_keys(&report.pools);
                for (i, cycle) in report.instructions.iter().enumerate() {
                    match simulate_cycle_onchain(
                        &provider_for_tx,
                        router_addr,
                        cycle,
                        pool_info,
                        &v4_keys,
                        report.profit_token,
                        min_profit,
                    )
                    .await
                    {
                        Ok(profit) => {
                            println!(
                                "Cycle {}: on-chain profit = {} (estimated = {})",
                                i, profit, report.estimated_net_profit
                            );
                            if profit > U256::ZERO {
                                println!("  => PROFITABLE! Ready for submission.");
                                // TODO: Replace eth_call with eth_sendRawTransaction:
                                //   1. Sign the tx with a local wallet
                                //   2. provider.send_transaction(tx).await?;
                                //   3. monitor receipt
                            } else {
                                println!("  => Not profitable on-chain.");
                            }
                        }
                        Err(e) => {
                            println!("Cycle {}: eth_call failed: {}", i, e);
                        }
                    }
                }

                // --- Component-split execution: ---
                // Group cycles by shared intermediate tokens; each component
                // becomes ONE tx (merged inside), but components run in
                // SEPARATE txs (independent atomicity, partial profit OK).
                // Recommended by MEV best practice: submit as flashbots bundle
                // for same-block atomicity across the independent txs.
                let components = partition_cycles_by_component(&report.instructions, report.profit_token);
                println!(
                    "\n--- Component-split simulation: {} cycles → {} component tx(s) ---",
                    report.instructions.len(),
                    components.len()
                );
                let mut total_split_profit = U256::ZERO;
                let mut successful = 0usize;
                for (i, comp) in components.iter().enumerate() {
                    let comp_cycles: Vec<Vec<TradeInstruction>> = comp
                        .iter()
                        .map(|&idx| report.instructions[idx].clone())
                        .collect();
                    match simulate_merged_cycles_onchain(
                        &provider_for_tx,
                        router_addr,
                        &comp_cycles,
                        pool_info,
                        &v4_keys,
                        report.profit_token,
                        U256::ZERO,
                    )
                    .await
                    {
                        Ok(profit) if profit > U256::ZERO => {
                            println!(
                                "  Component {} ({} cycles, indices {:?}): profit = {} ✓",
                                i, comp.len(), comp, profit
                            );
                            total_split_profit = total_split_profit.saturating_add(profit);
                            successful += 1;
                        }
                        Ok(_) => {
                            println!("  Component {} ({} cycles): not profitable", i, comp.len());
                        }
                        Err(e) => {
                            println!("  Component {} ({} cycles): revert: {}", i, comp.len(), e);
                        }
                    }
                }
                println!(
                    "Component-split total profit: {} ({}/{} components succeeded)",
                    total_split_profit, successful, components.len()
                );

                // --- All-merged execution (for comparison): one tx covers everything ---
                // High gas-efficiency when all cycles succeed, but ONE failure
                // reverts the whole thing — losing every cycle's profit.
                println!("\n--- All-merged simulation (single unlock for all cycles) ---");
                match simulate_merged_cycles_onchain(
                    &provider_for_tx,
                    router_addr,
                    &report.instructions,
                    pool_info,
                    &v4_keys,
                    report.profit_token,
                    U256::ZERO,
                )
                .await
                {
                    Ok(profit) => {
                        println!(
                            "All-merged: on-chain profit = {} (cycles merged = {})",
                            profit,
                            report.instructions.len()
                        );
                    }
                    Err(e) => {
                        println!("All-merged: eth_call failed: {}", e);
                    }
                }

                // --- Raw submission (component-split) ---
                // Set SUBMIT_TX=1 to actually send transactions (not just eth_call).
                // SUBMIT_FROM (default = anvil dev account 0xf39Fd6...) is the sender.
                // On anvil with `--auto-impersonate` or unlocked accounts, no signing
                // wallet is needed; on production RPC, attach a signer to provider.
                if std::env::var("SUBMIT_TX").is_ok() {
                    let from: Address = std::env::var("SUBMIT_FROM")
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or_else(|| {
                            "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266".parse().unwrap()
                        });

                    println!("\n--- Raw submission: component-split → {} txs from {} ---",
                        components.len(), from);

                    // EVM-only balance read: recover the raw profit-token address.
                    let profit_token_addr = match report.profit_token.as_evm() {
                        Ok(a) => a,
                        Err(e) => { eprintln!("Raw submission: non-EVM profit token: {e}; aborting"); return; }
                    };

                    // Read pre-submission profit_token balance to measure profit precisely.
                    let pre_balance = match read_erc20_balance(&provider_for_tx, profit_token_addr, from).await {
                        Ok(b) => b,
                        Err(e) => {
                            println!("pre-submission balance read failed: {}", e);
                            U256::ZERO
                        }
                    };
                    println!("Pre-submission balance({}) = {}", report.profit_token, pre_balance);

                    let mut total_submitted = 0usize;
                    let mut total_succeeded = 0usize;
                    for (i, comp) in components.iter().enumerate() {
                        let comp_cycles: Vec<Vec<TradeInstruction>> = comp
                            .iter()
                            .map(|&idx| report.instructions[idx].clone())
                            .collect();
                        total_submitted += 1;
                        match submit_merged_cycles_tx(
                            &provider_for_tx,
                            router_addr,
                            from,
                            &comp_cycles,
                            pool_info,
                            &v4_keys,
                            report.profit_token,
                            U256::ZERO,
                        )
                        .await
                        {
                            Ok(hash) => {
                                println!("  Component {} ({} cycles): submitted tx {:?}", i, comp.len(), hash);
                                total_succeeded += 1;
                            }
                            Err(e) => {
                                println!("  Component {} ({} cycles): submission failed: {}", i, comp.len(), e);
                            }
                        }
                    }

                    // Post-submission balance — actual profit landed in `from`.
                    let post_balance = match read_erc20_balance(&provider_for_tx, profit_token_addr, from).await {
                        Ok(b) => b,
                        Err(_) => U256::ZERO,
                    };
                    let net = post_balance.saturating_sub(pre_balance);
                    println!(
                        "Post-submission balance({}) = {} (delta = +{})",
                        report.profit_token, post_balance, net
                    );
                    println!(
                        "Submission summary: {}/{} component txs succeeded, realized profit = {} wei",
                        total_succeeded, total_submitted, net
                    );
                } else {
                    println!("\n[skip] Set SUBMIT_TX=1 to actually submit (current mode is eth_call simulation only)");
                }

                // --- MPO direct execution (experimental) ---
                // Encode ALL raw per-pool δ instructions as one multicall.
                // STRUCTURAL LIMITATION on V4-only: V4 PoolManager doesn't hold
                // arbitrary altcoins, so non-WETH TAKEs would need other flash
                // sources (Balancer Vault / AAVE). Without them, dropping
                // unfilllable-input swaps breaks the WETH-producing chain and
                // CycleUnprofitable is the expected outcome. The component-split
                // path above is the practical V4-only equivalent.
                //
                // Set MPO_DAG_EXPERIMENT=1 to still simulate (mostly for
                // observing how many instructions can be scheduled).
                if std::env::var("MPO_DAG_EXPERIMENT").is_ok() {
                    println!(
                        "\n--- MPO direct simulation (experimental) — raw={} cycle-legs={} ---",
                        report.raw_mpo_instructions.len(),
                        report.instructions.iter().map(|c| c.len()).sum::<usize>()
                    );
                    match simulate_mpo_dag_onchain(
                        provider_for_tx,
                        router_addr,
                        &report.raw_mpo_instructions,
                        &report.pools,
                        pool_info,
                        report.profit_token,
                        U256::ZERO,
                    )
                    .await
                    {
                        Ok(profit) => println!("MPO DAG: profit = {}", profit),
                        Err(e) => println!(
                            "MPO DAG: eth_call failed (expected on V4-only — see component-split above): {}",
                            e
                        ),
                    }
                } else {
                    tracing::debug!(
                        "Skipping MPO DAG simulation (set MPO_DAG_EXPERIMENT=1 to enable)"
                    );
                }
            } else {
                println!("\nTip: Set ARBITRAGE_ROUTER=<contract_address> to simulate on-chain via eth_call");
            }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let chain = parse_chain();
    // Resolve the chain-aware V3 SwapRouter02 + V4 PoolManager once, before any
    // calldata is built.
    let _ = V3_ROUTER.set(constants::uniswap_v3_router(chain));
    let _ = V4_PM.set(constants::uniswap_v4_pool_manager(chain));
    let config = constants::get_config(chain);

    // Endpoint(s): RPC_URLS (csv) load-balances across providers; else RPC_URL;
    // else the chain's defaults (all of them). A retry/backoff layer rides each
    // transport and FallbackLayer routes around throttled endpoints, so a 429 on
    // discovery/refresh/get_logs doesn't stall the tick.
    let provider = {
        let urls = arlanda::resolve_rpc_urls(config.default_rpc_endpoints);
        let client = arlanda::build_rpc_client(&urls);
        alloy::providers::ProviderBuilder::new().connect_client(client)
    };
    // Clone provider before moving it into Engine — needed for eth_call later.
    let provider_for_tx = provider.clone();

    // Profit (base) token identity. EVM chains key on an `Address` literal
    // (`PROFIT_TOKEN`, default `config.weth`); Cosmos chains key on a denom
    // (`PROFIT_DENOM`, default `uosmo`) so the BFS/loop-solver — which lives in
    // shared `TokenId` space — has a seed token that actually appears on the
    // chain's pools.
    let profit_token: TokenId = match chain.kind() {
        arlanda::engine::ChainKind::Cosmos => TokenId::cosmos(
            &std::env::var("PROFIT_DENOM")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "uosmo".to_string()),
        ),
        arlanda::engine::ChainKind::Evm => TokenId::evm(
            std::env::var("PROFIT_TOKEN")
                .ok()
                .and_then(|s| s.parse::<Address>().ok())
                .unwrap_or(config.weth),
        ),
    };

    let mut engine = Engine::new(provider);
    wire_discovery(&mut engine, config, chain);

    // --- Lending liquidations (LIQUIDATIONS=1) ---------------------------------
    // No-principal flash-liquidation legs (`AnyPool::Liquidation`): the loop-solver
    // closes `flash(debt) -> liquidationCall -> DEX(collateral->debt) -> repay`.
    // Morpho uses its public GraphQL API and Comet reads on-chain (both work out of
    // the box); Aave/Spark need a borrower subgraph (`AAVE_LIQ_SUBGRAPH`). Tunables:
    // LIQ_MAX_USERS, LIQ_HF_MAX. NOTE: long-tail collateral legs may be dropped by the
    // discovery token allow-list — broaden it for full liquidation coverage.
    if std::env::var("LIQUIDATIONS").is_ok() {
        use arlanda::discovery::AnyDiscovery;
        use arlanda::discovery::morpho_liquidation::MorphoLiquidationDiscovery;
        use arlanda::discovery::comet_liquidation::CometLiquidationDiscovery;
        use arlanda::discovery::aave_liquidation::AaveLiquidationDiscovery;
        use arlanda::discovery::venus_liquidation::VenusLiquidationDiscovery;
        use arlanda::pools::LiquidationProtocol;
        engine.add_discovery(AnyDiscovery::MorphoLiquidation(MorphoLiquidationDiscovery::new()));
        engine.add_discovery(AnyDiscovery::CometLiquidation(CometLiquidationDiscovery::for_chain(chain)));
        // Venus — Compound-V2 fork; for_chain wires zkSync isolated pools (under-served).
        engine.add_discovery(AnyDiscovery::VenusLiquidation(VenusLiquidationDiscovery::for_chain(chain)));
        if let Ok(sub) = std::env::var("AAVE_LIQ_SUBGRAPH")
            && chain == Chain::Ethereum
                && let (Ok(pool), Ok(ap)) = (
                    "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2".parse::<Address>(),
                    "0x2f39d218133AFaB8F2B819B1066c7E434Ad94E9e".parse::<Address>(),
                ) {
                    engine.add_discovery(AnyDiscovery::AaveLiquidation(
                        AaveLiquidationDiscovery::from_addresses_provider(LiquidationProtocol::AaveV3, pool, ap, &sub)));
                }
        tracing::info!("LIQUIDATIONS=1: lending-liquidation discoveries registered (chain={:?})", chain);
    }
    // Validate candidates via one whole-cycle eth_call to a real deployed router
    // (fork/testnet). On mainnet there is no deployed router, so this is skipped
    // and revm injection (below) handles validation.
    if let Some(router) = resolve_arbitrage_router() {
        engine.set_validation_router(router);
    }
    // REVM_SIM=1: validate entirely in-process via local revm. The router is
    // DEPLOYED INSIDE revm from its artifact bytecode (no real on-chain router
    // needed), so this works against a raw RPC (e.g. dRPC) with no anvil fork.
    // Needs RPC_URL for the lazy forked-state backing.
    if std::env::var("REVM_SIM").is_ok() {
        match std::env::var("RPC_URL") {
            Ok(rpc) => {
                let artifact = std::env::var("ROUTER_ARTIFACT").unwrap_or_else(|_| {
                    "contracts/out/ArbitrageRouter.sol/ArbitrageRouter.json".to_string()
                });
                match arlanda::executor::router_init_code_from_artifact(&artifact, chain) {
                    Ok(init_code) => {
                        engine.set_revm_validation(rpc, init_code);
                        tracing::info!("REVM_SIM enabled: router injected in-revm from {artifact}");
                    }
                    Err(e) => tracing::warn!(
                        "REVM_SIM: cannot build router init_code ({e}) — using RPC validation"
                    ),
                }
            }
            Err(_) => tracing::warn!("REVM_SIM set but RPC_URL missing — using RPC validation"),
        }
    }

    // --- Ethereum mempool backrun detector (MEMPOOL_BACKRUN=1, monitor-only) ---
    // Reacts to pending swaps: revm-simulate the pending tx, read the touched pools'
    // post-tx reserves, solve the backrun on that perturbed snapshot. Needs a WS
    // endpoint that streams full pending tx bodies (WS_RPC_URL) + RPC_URL for the
    // revm lazy fork. Never submits.
    if std::env::var("MEMPOOL_BACKRUN").is_ok() {
        let ws_url = std::env::var("WS_RPC_URL").unwrap_or_else(|_| "ws://localhost:8545".to_string());
        let rpc_url = std::env::var("RPC_URL").unwrap_or_else(|_| config.default_rpc_endpoints[0].to_string());
        arlanda::mempool::run_mempool_backrun(engine, chain, profit_token, ws_url, rpc_url).await;
        return;
    }

    // --- WebSocket log-subscription mode (WS_SUB=1) ---
    if std::env::var("WS_SUB").is_ok() {
        run_ws_mode(engine, chain, profit_token).await;
        return;
    }

    // --- Background route updater mode (BG_ROUTE_LOOP=1) ---
    if std::env::var("BG_ROUTE_LOOP").is_ok() {
        run_background_mode(engine, chain, profit_token).await;
        return;
    }

    // --- Cosmos chains: off-chain analytic detection only -----------------------
    // The EVM routing/validation/execution path (`find_best_route` ->
    // `route_from_topology`) builds revm + executor calldata against EVM token
    // identities and asserts `chain.kind() == Evm`. Cosmos pools key on denoms
    // (`TokenId::Cosmos`) and have no executor, so we run the shared loop solver
    // analytically (closed-form GAMM) and report the candidate cycle count.
    if chain.kind() == arlanda::engine::ChainKind::Cosmos {
        let tick = engine.analytic_tick(chain, profit_token).await;
        tracing::info!(
            "loop solver produced {} candidate cycles ({} profitable, best analytic profit {} wei)",
            tick.n_cycles, tick.n_profitable, tick.best_profit_wei
        );
        println!(
            "Cosmos analytic tick: candidate_cycles={} profitable={} best_profit_wei={} best_input={}",
            tick.n_cycles, tick.n_profitable, tick.best_profit_wei, tick.best_input
        );
        return;
    }

    match engine.find_best_route(chain, profit_token).await {
        Ok(report) => {
            println!("Engine route found. cycles={} estimated_profit={}", report.instructions.len(), report.estimated_net_profit);
            // Per-pool execution overrides (Sushi router, Balancer vault/poolId,
            // Curve coin0) + Sky-family token-pair exec map, set before any
            // calldata is built.
            let _ = POOL_EXEC.set(build_pool_exec(&report.pools));
            let _ = SKY_EXEC.set(build_sky_exec(&report.pools));
            for (i, cycle) in report.instructions.iter().enumerate() {
                println!("Cycle {}: steps={}", i, cycle.len());
                for step in cycle {
                    println!("  - {:?} ({} -> {}) amount_in={} amount_out={}", step.pool_id, step.token_in, step.token_out, step.amount_in, step.amount_out);
                }
            }

            // --- Kaia/DragonSwap execution (V4-independent DragonArbExecutor) ---
            // Kaia has no Uniswap V4, so the V4 flash-accounting router path below
            // doesn't apply. If the chain has a deployed DragonArbExecutor and a
            // PRIVATE_KEY signer (holding the start token, e.g. WKAIA), execute
            // each validated cycle via executeCycle and skip the V4 path.
            let kaia_executor = constants::dragon_arb_executor(chain);
            if let (Some(exec), Some(pk)) = (kaia_executor, std::env::var("PRIVATE_KEY").ok().filter(|s| !s.trim().is_empty())) {
                let rpc = std::env::var("RPC_URL").unwrap_or_else(|_| config.default_rpc_endpoints[0].to_string());
                broadcast_cycles_kaia(&report, exec, pk.trim(), &rpc, chain).await;
                return;
            }

            // --- Parallel broadcast (gated: ARBITRAGE_ROUTER + PRIVATE_KEY) ---
            // Fires each validated cycle as its own tx concurrently. No-op (and
            // safe) unless BOTH ARBITRAGE_ROUTER (deployed on the target chain)
            // and PRIVATE_KEY (funded signer) are set.
            match (resolve_arbitrage_router(), std::env::var("PRIVATE_KEY").ok()) {
                (Some(router), Some(pk)) if !pk.trim().is_empty() => {
                    let rpc = std::env::var("RPC_URL")
                        .unwrap_or_else(|_| config.default_rpc_endpoints[0].to_string());
                    let protect = std::env::var("FLASHBOTS_PROTECT").ok().filter(|s| !s.trim().is_empty());
                    let relay = std::env::var("FLASHBOTS_RELAY").ok().filter(|s| !s.trim().is_empty());
                    if let Some(p) = protect {
                        // Private tx via Flashbots Protect (eth_sendRawTransaction).
                        broadcast_cycles_protect(&report, router, pk.trim(), &rpc, p.trim()).await;
                    } else if let Some(r) = relay {
                        // Execution via Flashbots relay bundle (separate endpoint).
                        broadcast_cycles_flashbots(&report, router, pk.trim(), &rpc, r.trim()).await;
                    } else {
                        // Public-mempool broadcast.
                        broadcast_cycles_parallel(&report, router, pk.trim(), &rpc).await;
                    }
                }
                _ => {
                    println!("\nparallel broadcast skipped (set ARBITRAGE_ROUTER + PRIVATE_KEY to enable)");
                }
            }

            // Diagnostic eth_call simulations + optional submission (gated on
            // ARBITRAGE_ROUTER). Demo/inspection only — the real execution path
            // for the active chain ran above (Kaia executor or V4 broadcast).
            run_onchain_diagnostics(&provider_for_tx, &report).await;
        }
        Err(e) => {
            eprintln!("Engine flow failed: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::aliases::{I24, U24, U160};
    use alloy::primitives::I256;

    fn key() -> V4Key {
        // currency0 < currency1 (V4 sorting).
        V4Key {
            currency0: "0x1111111111111111111111111111111111111111".parse().unwrap(),
            currency1: "0x2222222222222222222222222222222222222222".parse().unwrap(),
            fee: 3000,
            tick_spacing: 60,
            hooks: Address::ZERO,
        }
    }

    /// SushiSwap pools carry their own swap router (V2/V3 forks share Uniswap's
    /// DexType); Balancer pools carry the (Vault, poolId) the leg targets.
    #[test]
    fn build_pool_exec_tags_sushi_router_and_balancer_ids() {
        use arlanda::pool::AnyPool;
        use arlanda::engine::Chain;
        use alloy::primitives::B256;
        let pid_v3: Address = "0x00000000000000000000000000000000000000aa".parse().unwrap();
        let pid_v2: Address = "0x00000000000000000000000000000000000000cc".parse().unwrap();
        let pid_bal: Address = "0x00000000000000000000000000000000000000bb".parse().unwrap();
        let t0: Address = "0x1111111111111111111111111111111111111111".parse().unwrap();
        let t1: Address = "0x2222222222222222222222222222222222222222".parse().unwrap();
        let bal_pool_id = B256::repeat_byte(0x11);

        let v3 = arlanda::pools::UniswapV3Pool::new(Chain::Ethereum, pid_v3, t0, t1, 18, 18, U256::ZERO, 0, 0, 3000)
            .with_router(constants::SUSHISWAP_V3_ROUTER);
        let v2 = arlanda::pools::UniswapV2Pool::new(Chain::Ethereum, pid_v2, t0, t1, 18, 18, U256::ZERO, U256::ZERO)
            .with_router(constants::SUSHISWAP_V2_ROUTER);
        let uni = arlanda::pools::UniswapV2Pool::new(Chain::Ethereum, "0x00000000000000000000000000000000000000dd".parse().unwrap(), t0, t1, 18, 18, U256::ZERO, U256::ZERO);
        let bal = arlanda::pools::BalancerPool::new(Chain::Ethereum, constants::BALANCER_V2_VAULT, bal_pool_id, pid_bal, t0, t1, 18, 18, U256::from(1u64), U256::from(1u64), U256::from(5u64), U256::from(5u64), U256::from(3_000_000_000_000_000u128));

        let m = build_pool_exec(&[AnyPool::UniswapV3(v3), AnyPool::UniswapV2(v2), AnyPool::UniswapV2(uni.clone()), AnyPool::Balancer(bal)]);
        assert_eq!(m.get(&pid_v3).unwrap().router, Some(constants::SUSHISWAP_V3_ROUTER));
        assert_eq!(m.get(&pid_v2).unwrap().router, Some(constants::SUSHISWAP_V2_ROUTER));
        assert_eq!(m.get(&uni.id).unwrap().router, None, "plain Uniswap pool has no router override");
        let (vault, pid) = m.get(&pid_bal).unwrap().balancer.unwrap();
        assert_eq!(vault, constants::BALANCER_V2_VAULT);
        assert_eq!(pid, bal_pool_id);
    }

    /// A Balancer leg encodes the SWAP_BALANCER sentinel and the exact
    /// (vault, poolId, tokenIn, tokenOut, amountIn, deadline) tuple the contract
    /// decodes. `None` amount → dynamic (0); `Some(a)` → fixed.
    #[test]
    fn balancer_swap_call_encodes_sentinel_and_payload() {
        use alloy::primitives::B256;
        let vault = constants::BALANCER_V2_VAULT;
        let pool_id = B256::repeat_byte(0x22);
        let tin: Address = "0x1111111111111111111111111111111111111111".parse().unwrap();
        let tout: Address = "0x2222222222222222222222222222222222222222".parse().unwrap();

        let call = encode_balancer_swap_call(Some((vault, pool_id)), tin, tout, Some(U256::from(1234u64)), 99).unwrap();
        assert_eq!(call.target, swap_balancer_sentinel());
        let expected: Vec<u8> = (vault, pool_id, tin, tout, U256::from(1234u64), U256::from(99u64)).abi_encode_params();
        assert_eq!(call.data.as_ref(), expected.as_slice());

        // None => dynamic: amountIn encoded as 0.
        let dyn_call = encode_balancer_swap_call(Some((vault, pool_id)), tin, tout, None, 99).unwrap();
        let dyn_expected: Vec<u8> = (vault, pool_id, tin, tout, U256::ZERO, U256::from(99u64)).abi_encode_params();
        assert_eq!(dyn_call.data.as_ref(), dyn_expected.as_slice());

        // No (vault, poolId) → None (leg skipped, not a panic).
        assert!(encode_balancer_swap_call(None, tin, tout, None, 99).is_none());
    }

    /// Curve / ERC-4626 / wrap legs encode their sentinel + the exact tuple the
    /// contract decodes. Curve i/j are derived from coin0 and encoded as U256
    /// (byte-identical to int128 for 0/1).
    #[test]
    fn exec_legs_encode_sentinels_and_payloads() {
        let pool: Address = "0x00000000000000000000000000000000000000aa".parse().unwrap();
        let coin0: Address = "0x1111111111111111111111111111111111111111".parse().unwrap();
        let coin1: Address = "0x2222222222222222222222222222222222222222".parse().unwrap();

        // Stable Curve: idx [0,1], token_in == tok0 -> i=0, j=1.
        let c = encode_curve_swap_call(pool, coin0, [0, 1], false, coin0, Some(U256::from(7u64)));
        assert_eq!(c.target, swap_curve_sentinel());
        let exp_c: Vec<u8> = (pool, coin0, U256::ZERO, U256::from(1u64), U256::from(7u64)).abi_encode_params();
        assert_eq!(c.data.as_ref(), exp_c.as_slice());
        // Crypto Tricrypto pair idx [2,0], token_in == coin1(=tok0) -> i=2, j=0.
        let c2 = encode_curve_swap_call(pool, coin1, [2, 0], true, coin1, None);
        assert_eq!(c2.target, swap_curve_crypto_sentinel());
        let exp_c2: Vec<u8> = (pool, coin1, U256::from(2u64), U256::ZERO, U256::ZERO).abi_encode_params();
        assert_eq!(c2.data.as_ref(), exp_c2.as_slice());

        // ERC-4626: (vault, asset, tokenIn, amount).
        let e = encode_erc4626_call(coin0, coin1, coin1, Some(U256::from(5u64)));
        assert_eq!(e.target, swap_erc4626_sentinel());
        let exp_e: Vec<u8> = (coin0, coin1, coin1, U256::from(5u64)).abi_encode_params();
        assert_eq!(e.data.as_ref(), exp_e.as_slice());

        // Wrap: (wrapper, underlying, tokenIn, amount); None -> dynamic 0.
        let w = encode_wrap_call(coin0, coin1, coin0, None);
        assert_eq!(w.target, swap_wrap_sentinel());
        let exp_w: Vec<u8> = (coin0, coin1, coin0, U256::ZERO).abi_encode_params();
        assert_eq!(w.data.as_ref(), exp_w.as_slice());
    }

    /// The contract decodes `_execV4Swap` data as
    /// `abi.decode(callData, (PoolKey, SwapParams, bytes))`. Verify our encoding
    /// round-trips through that exact tuple layout and carries the right values.
    #[test]
    fn v4_swap_encoding_roundtrips_zero_for_one() {
        let k = key();
        let amount_in = U256::from(1_000_000_000_000_000_000u128); // 1e18

        let call = encode_v4_swap_call(&k, k.currency0, amount_in);
        // Dispatched via target == poolManager.
        assert_eq!(call.target, constants::UNISWAP_V4_POOL_MANAGER);

        let (pk, sp, hook): (V4PoolKey, V4SwapParams, Bytes) =
            <(V4PoolKey, V4SwapParams, Bytes)>::abi_decode_params(&call.data).unwrap();

        assert_eq!(pk.currency0, k.currency0);
        assert_eq!(pk.currency1, k.currency1);
        assert_eq!(pk.fee, U24::from(3000u32));
        assert_eq!(pk.tickSpacing, I24::try_from(60).unwrap());
        assert_eq!(pk.hooks, Address::ZERO);

        // token_in == currency0 → zeroForOne, price falls → limit = MIN + 1.
        assert!(sp.zeroForOne);
        assert_eq!(sp.sqrtPriceLimitX96, U160::from(4295128740u64));
        // Exact input is signalled by a negative amountSpecified.
        assert_eq!(sp.amountSpecified, -I256::try_from(amount_in).unwrap());
        assert!(hook.is_empty());
    }

    #[test]
    fn v4_swap_encoding_one_for_zero_sets_max_limit() {
        let k = key();
        let amount_in = U256::from(500u64);

        // token_in == currency1 → !zeroForOne, price rises → limit = MAX - 1.
        let call = encode_v4_swap_call(&k, k.currency1, amount_in);
        let (_pk, sp, _hook): (V4PoolKey, V4SwapParams, Bytes) =
            <(V4PoolKey, V4SwapParams, Bytes)>::abi_decode_params(&call.data).unwrap();

        assert!(!sp.zeroForOne);
        let max_minus_one: U160 =
            "1461446703485210103287273052203988822378723970341".parse().unwrap();
        assert_eq!(sp.sqrtPriceLimitX96, max_minus_one);
        assert_eq!(sp.amountSpecified, -I256::try_from(amount_in).unwrap());
    }

    /// A cycle whose entry leg is V4 must NOT be TAKE-seeded (the V4 swap
    /// records its own input debt). A V2/V3 entry must be.
    #[test]
    fn merged_take_excludes_v4_entry_cycles() {
        let weth: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2".parse().unwrap();
        let x: Address = "0x2222222222222222222222222222222222222222".parse().unwrap();
        let v4_pool: Address = "0xAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".parse().unwrap();
        let v3_pool: Address = "0xBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB".parse().unwrap();

        let mut pool_info: HashMap<Address, (DexType, u32)> = HashMap::new();
        pool_info.insert(v4_pool, (DexType::UniswapV4, 3000));
        pool_info.insert(v3_pool, (DexType::UniswapV3, 3000));

        let v4_entry = vec![TradeInstruction {
            pool_id: v4_pool, token_in: arlanda::token_id::TokenId::evm(weth), token_out: arlanda::token_id::TokenId::evm(x),
            amount_in: U256::from(1u64), amount_out: U256::from(2u64),
        }];
        let v3_entry = vec![TradeInstruction {
            pool_id: v3_pool, token_in: arlanda::token_id::TokenId::evm(weth), token_out: arlanda::token_id::TokenId::evm(x),
            amount_in: U256::from(1u64), amount_out: U256::from(2u64),
        }];

        assert!(cycle_starts_with_v4(&v4_entry, &pool_info));
        assert!(!cycle_starts_with_v4(&v3_entry, &pool_info));
    }

    /// A KLAYswap leg must encode as kind=2, router=the pool itself, with the
    /// native-KAIA side translated from graph WKAIA back to the 0x0 sentinel.
    #[test]
    fn klayswap_leg_maps_native_kaia_to_zero() {
        use arlanda::pool::AnyPool;
        use arlanda::pools::KlaySwapPool;
        use arlanda::Chain;

        let pool_id: Address = "0x00000000000000000000000000000000000000AA".parse().unwrap();
        let ksp: Address = "0x5c74070FDeA071359b86082bd9f9b3dEaafbe32b".parse().unwrap();
        // tokenA = 0x0 (native KAIA) -> graph token is WKAIA(Kairos); tokenB = KSP.
        let pool = KlaySwapPool::new(
            Chain::KaiaKairos, pool_id, Address::ZERO, ksp, 18, 18,
            U256::from(1000u64), U256::from(2000u64), 3000,
        );
        let wkaia = arlanda::constants::get_config(Chain::KaiaKairos).weth;
        let cycle = vec![TradeInstruction {
            pool_id, token_in: arlanda::token_id::TokenId::evm(wkaia), token_out: arlanda::token_id::TokenId::evm(ksp),
            amount_in: U256::from(1u64), amount_out: U256::ZERO,
        }];
        let pools = vec![AnyPool::KlaySwap(pool)];

        let legs = cycle_to_legs(&cycle, &pools, Chain::KaiaKairos).expect("legs");
        assert_eq!(legs.len(), 1);
        assert_eq!(legs[0].kind, 2, "KLAYswap kind");
        assert_eq!(legs[0].router, pool_id, "router = the KLAYswap pool itself");
        assert_eq!(legs[0].tokenIn, Address::ZERO, "WKAIA graph token -> 0x0 native sentinel");
        assert_eq!(legs[0].tokenOut, ksp);
    }
}
