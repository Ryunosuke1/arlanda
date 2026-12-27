pragma solidity ^0.8.26;

// PROPOSAL (2026-12-15, execution-leg integration): based on GitHub main
// contracts/src/ArbitrageRouter.sol as read that day, plus the Fluid DEX
// (SWAP_FLUID, sentinel 20), PancakeSwap Infinity CL (SWAP_INFINITY,
// sentinel 21), Aave V3 supply/withdraw (SWAP_AAVE, sentinel 22) and
// Rocket Pool rETH mint/burn (SWAP_ROCKET_RETH, sentinel 23) legs.
// Sentinel 19 is Liquidity Book (contracts/src/LiquidityBookLeg.sol,
// integrated 2026-12-15 for redeploy); 17/18 are Slipstream. Rust counterparts:
// src/executor.rs / src/bin_encoding.rs sentinel fns — renumber both
// sides together if this assignment ever changes.

import {IPoolManager} from "@uniswap/v4-core/src/interfaces/IPoolManager.sol";
import {IUnlockCallback} from "@uniswap/v4-core/src/interfaces/callback/IUnlockCallback.sol";
import {Currency} from "@uniswap/v4-core/src/types/Currency.sol";
import {BalanceDelta} from "@uniswap/v4-core/src/types/BalanceDelta.sol";
import {PoolKey} from "@uniswap/v4-core/src/types/PoolKey.sol";
// NOTE: the pinned v4-core submodule has no types/PoolOperation.sol;
// SwapParams lives inside IPoolManager there (identical ABI shape).
import {IERC20} from "@openzeppelin/contracts/interfaces/IERC20.sol";
import {SafeERC20} from "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import {Call3, IArbitrageRouter} from "./interfaces/IArbitrageRouter.sol";
import {LiquidityBookLeg} from "./LiquidityBookLeg.sol";

/// Uniswap V3 SwapRouter02 — `exactInputSingle` has NO `deadline` in the params
/// struct (unlike the original SwapRouter V1). SwapRouter02 is what is deployed
/// on Sepolia (and mainnet), so we target its ABI.
interface IV3SwapRouter02 {
    struct ExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        uint24 fee;
        address recipient;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 sqrtPriceLimitX96;
    }
    function exactInputSingle(ExactInputSingleParams calldata params) external payable returns (uint256 amountOut);
}

interface IUniswapV2Router {
    function swapExactTokensForTokens(
        uint256 amountIn,
        uint256 amountOutMin,
        address[] calldata path,
        address to,
        uint256 deadline
    ) external returns (uint256[] memory amounts);
}

/// Camelot-style V2 router (HyperSwap on HyperEVM): NO stock
/// swapExactTokensForTokens — only the SupportingFeeOnTransfer form with a
/// referrer argument (selector-verified in bytecode 2026-12-22).
interface ICamelotV2Router {
    function swapExactTokensForTokensSupportingFeeOnTransferTokens(
        uint256 amountIn,
        uint256 amountOutMin,
        address[] calldata path,
        address to,
        address referrer,
        uint256 deadline
    ) external;
}

/// Algebra SwapRouter, classic params (QuickSwap V3 / Camelot V3 / nest):
/// NO fee/tickSpacing pool key (one pool per pair, dynamic fee), deadline
/// included. Selector 0xbc651188, bytecode-verified 2026-12-23.
interface IAlgebraRouter {
    struct ExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        address recipient;
        uint256 deadline;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 limitSqrtPrice;
    }
    function exactInputSingle(ExactInputSingleParams calldata params) external payable returns (uint256 amountOut);
}

/// Algebra Integral SwapRouter with deployer in params (KittenSwap;
/// deployer = address(0) there). Selector 0x1679c792.
interface IAlgebraRouterIntegral {
    struct ExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        address deployer;
        address recipient;
        uint256 deadline;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 limitSqrtPrice;
    }
    function exactInputSingle(ExactInputSingleParams calldata params) external payable returns (uint256 amountOut);
}


/// Metric propAMM SimpleRouter (SDK v1 deployment, same address every
/// chain). `exactInputSingle` pulls tokenIn via the pool callback (approve
/// first), settles to `recipient`, and reverts when output <
/// amountOutMinimum — including partial fills at the price limit.
/// priceLimitX64 sentinel: 0 for zeroForOne, type(uint128).max otherwise.
/// Selector 0x865f5093 (official SDK ABI, verified 2026-12-27).
interface IMetricSimpleRouter {
    struct ExactInputSingleParams {
        address pool;
        address tokenIn;
        address tokenOut;
        bool zeroForOne;
        uint128 amountIn;
        uint128 amountOutMinimum;
        address recipient;
        uint256 deadline;
        uint128 priceLimitX64;
        bytes extensionData;
    }
    function exactInputSingle(ExactInputSingleParams calldata params) external payable returns (uint256 amountOut);
}

/// Balancer V2 Vault — single-pool swap entry point. `assetIn`/`assetOut` are
/// `IAsset` (an address wrapper) in Balancer's ABI; `address` is wire-compatible.
interface IBalancerVault {
    enum SwapKind { GIVEN_IN, GIVEN_OUT }
    struct SingleSwap {
        bytes32 poolId;
        SwapKind kind;
        address assetIn;
        address assetOut;
        uint256 amount;
        bytes userData;
    }
    struct FundManagement {
        address sender;
        bool fromInternalBalance;
        address payable recipient;
        bool toInternalBalance;
    }
    function swap(
        SingleSwap calldata singleSwap,
        FundManagement calldata funds,
        uint256 limit,
        uint256 deadline
    ) external payable returns (uint256 amountCalculated);
}

/// Curve StableSwap 2-coin exchange (NG and classic share this `int128` ABI).
interface ICurveExchange {
    function exchange(int128 i, int128 j, uint256 dx, uint256 min_dy) external returns (uint256);
}

/// Curve CryptoSwap/Tricrypto exchange — uint256 coin indices.
interface ICurveCryptoExchange {
    function exchange(uint256 i, uint256 j, uint256 dx, uint256 min_dy) external returns (uint256);
}

/// ERC-4626 tokenized vault (savings tokens: sfrxETH, scrvUSD, sUSDe, …).
interface IERC4626Vault {
    function deposit(uint256 assets, address receiver) external returns (uint256 shares);
    function redeem(uint256 shares, address receiver, address owner) external returns (uint256 assets);
}

/// Lido-style wrapper (wstETH `wrap`/`unwrap`; ether.fi weETH same selectors).
interface IWrapToken {
    function wrap(uint256 amount) external returns (uint256);
    function unwrap(uint256 amount) external returns (uint256);
}

/// Aave V3 Pool supply/withdraw (aToken mint/burn at 1:1 nominal).
interface IAaveV3Pool {
    function supply(address asset, uint256 amount, address onBehalfOf, uint16 referralCode) external;
    function withdraw(address asset, uint256 amount, address to) external returns (uint256);
}

/// Rocket Pool deposit pool: payable ETH in, rETH minted to msg.sender
/// (minus the DAO deposit fee; min/max enforced by the pool).
interface IRocketDepositPool {
    function deposit() external payable;
}

/// Rocket Pool rETH burn: burns msg.sender's rETH, sends ETH back via
/// `transfer` (2300-gas stipend — this contract's empty receive() is fine),
/// bounded by liquid collateral (getTotalCollateral).
interface IRocketTokenReth {
    function burn(uint256 rethAmount) external;
}

/// WETH9 wrap/unwrap of native ETH.
interface IWETH9 {
    function deposit() external payable;
    function withdraw(uint256 amount) external;
}

/// Uniswap-V3-fork SwapRouter whose `exactInputSingle` KEEPS a deadline
/// (PancakeSwap V3 / DragonSwap), unlike Uniswap's SwapRouter02.
interface IV3SwapRouterDeadline {
    struct ExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        uint24 fee;
        address recipient;
        uint256 deadline;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 sqrtPriceLimitX96;
    }
    function exactInputSingle(ExactInputSingleParams calldata params) external payable returns (uint256 amountOut);
}

/// Velodrome/Aerodrome V2 (Solidly) Router. Swaps via a `Route[]` (NOT a flat
/// address[] path like Uniswap V2): each hop carries its own `stable` flag and
/// `factory`. We use a single-hop route per leg.
interface IVelodromeRouter {
    struct Route { address from; address to; bool stable; address factory; }
    function swapExactTokensForTokens(
        uint256 amountIn,
        uint256 amountOutMin,
        Route[] calldata routes,
        address to,
        uint256 deadline
    ) external returns (uint256[] memory amounts);
}

/// Original Solidly / Ramses-lineage Router (Shadow, Etherex, Equalizer,
/// Equilibre). Route has NO factory field — different selector than the
/// Velodrome router above.
interface ISolidlyRouter {
    struct Route { address from; address to; bool stable; }
    function swapExactTokensForTokens(
        uint256 amountIn,
        uint256 amountOutMin,
        Route[] calldata routes,
        address to,
        uint256 deadline
    ) external returns (uint256[] memory amounts);
}

/// Velodrome/Aerodrome Slipstream (CL) SwapRouter — Uniswap-V3-SwapRouter-style,
/// but `exactInputSingle` keys by `int24 tickSpacing` instead of `uint24 fee`.
interface ISlipstreamRouter {
    struct ExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        int24 tickSpacing;
        address recipient;
        uint256 deadline;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 sqrtPriceLimitX96;
    }
    function exactInputSingle(ExactInputSingleParams calldata params) external payable returns (uint256 amountOut);
}

/// Maker/Sky LitePSM — 1:1 DAI↔gem (USDC). `sellGem` gives DAI for gem;
/// `buyGem(usr, gemAmt)` takes `gemAmt * to18ConversionFactor` DAI for gemAmt gem.
interface ILitePsm {
    function sellGem(address usr, uint256 gemAmt) external returns (uint256 daiOutWad);
    function buyGem(address usr, uint256 gemAmt) external returns (uint256 daiInWad);
    function to18ConversionFactor() external view returns (uint256);
}

/// Sky DaiUsds 1:1 converter (both 18-dec).
interface IDaiUsds {
    function daiToUsds(address usr, uint256 wad) external;
    function usdsToDai(address usr, uint256 wad) external;
}

/// Spark PSM3 (Base/Arbitrum): swap among USDS/sUSDS/USDC.
interface IPsm3 {
    function swapExactIn(
        address assetIn,
        address assetOut,
        uint256 amountIn,
        uint256 minAmountOut,
        address receiver,
        uint256 referralCode
    ) external returns (uint256 amountOut);
}

/// Compound III Comet base-asset supply/withdraw.
interface IComet {
    function supply(address asset, uint256 amount) external;
    function withdraw(address asset, uint256 amount) external;
}

/// Lido stETH primary mint.
interface IStEth {
    function submit(address referral) external payable returns (uint256 shares);
}

/// frxETHMinter primary mint (1:1, no mint fee).
interface IFrxEthMinter {
    function submit() external payable;
}

/// Mantle LSP staking: payable ETH in, mETH minted at the staking rate.
interface IMantleStaking {
    function stake(uint256 minMETHAmount) external payable;
}

/// Kelp LRTDepositPool: payable ETH in, rsETH minted at the oracle rate.
interface IKelpDepositPool {
    function depositETH(uint256 minRSETHAmountExpected, string calldata referralId)
        external
        payable;
}

/// Balancer V3 Router single-token exact-in swap (pulls token-in via Permit2).
interface IBalancerV3Router {
    function swapSingleTokenExactIn(
        address pool,
        address tokenIn,
        address tokenOut,
        uint256 exactAmountIn,
        uint256 minAmountOut,
        uint256 deadline,
        bool wethIsEth,
        bytes calldata userData
    ) external payable returns (uint256 amountOut);
}

/// Permit2 allowance approval (token -> spender).
interface IPermit2 {
    function approve(address token, address spender, uint160 amount, uint48 expiration) external;
}

/// Fluid DEX T1 pool (Instadapp). Each pool is its own contract; `swapIn`
/// pulls token-in from msg.sender straight to the Liquidity layer via the
/// pool's `liquidityCallback` (so the pool is the ERC20 spender to approve),
/// or takes native token-in as `msg.value == amountIn`. Native token-out is
/// sent to `to` as native currency. Selector 0x2668dfaa (IFluidDexT1).
interface IFluidDexT1 {
    function swapIn(bool swap0to1, uint256 amountIn, uint256 amountOutMin, address to)
        external payable returns (uint256 amountOut);
}

/// Wrapped native (WETH/WBNB/...): deposit wraps, withdraw unwraps.
interface IWrappedNative {
    function deposit() external payable;
    function withdraw(uint256 amount) external;
}

/// PancakeSwap Infinity Vault — custody + flash accounting. `lock` calls
/// `lockAcquired(data)` on msg.sender; every delta must be settled/taken
/// before it returns. Selectors: lock 0x81548319, take 0x0b0d9c09,
/// sync 0xa5841194, settle 0x11da60b4 (infinity-core IVault).
interface IInfinityVault {
    function lock(bytes calldata data) external returns (bytes memory);
    function take(address currency, address to, uint256 amount) external;
    function sync(address currency) external;
    function settle() external payable returns (uint256 paid);
}

/// PancakeSwap Infinity CLPoolManager. PoolKey field order is
/// (currency0, currency1, hooks, poolManager, fee, parameters) — hooks
/// third, tickSpacing packed in `parameters`. Swap selector 0xcd0cc1ce
/// (infinity-core ICLPoolManager); BalanceDelta packs int128 amount0 in the
/// high 128 bits, int128 amount1 in the low 128 bits (negative = owed).
interface IInfinityCLPoolManager {
    struct InfinityPoolKey {
        address currency0;
        address currency1;
        address hooks;
        address poolManager;
        uint24 fee;
        bytes32 parameters;
    }
    struct SwapParams {
        bool zeroForOne;
        int256 amountSpecified;
        uint160 sqrtPriceLimitX96;
    }
    function swap(InfinityPoolKey memory key, SwapParams memory params, bytes calldata hookData)
        external returns (int256 delta);
}

/// @title  ArbitrageRouter
/// @notice Multicall3-style arbitrage executor using Uniswap V4 flash accounting.
///
/// # Flash accounting flow
///
/// The contract enters a V4 `unlock()` session.  Inside the callback every
/// call in the array is forwarded to its target verbatim.
///
/// - **V4 pool swaps** (`target == address(poolManager)`): the `data`
///   field must ABI-encode `(PoolKey, SwapParams, hookData)`.  The
///   contract calls `poolManager.swap()`.  Negative deltas (tokens we
///   owe) are recorded for later settlement; positive deltas (tokens
///   the pool owes us) are taken immediately via `take()`.
///
/// - **External DEX calls** (Uniswap V2/V3, Curve, …): `data` is raw
///   calldata forwarded to `target` as-is.  These move real tokens and
///   ultimately provide the assets needed to settle the V4 negative
///   deltas recorded above.
///
/// After all calls the contract calls `poolManager.settle()` for every
/// currency with a recorded negative delta (paying what it owes to V4),
/// then transfers the remaining `profitToken` balance to `msg.sender`.
///
/// Because V4 deltas are netted at the end of `unlock()`, the contract
/// never needs to hold the full input amount – only enough to cover the
/// net difference, which is zero (or negative) for a profitable route.
contract ArbitrageRouter is IArbitrageRouter, IUnlockCallback, LiquidityBookLeg {
    using SafeERC20 for IERC20;

    // -----------------------------------------------------------------------
    // State
    // -----------------------------------------------------------------------

    IPoolManager public immutable poolManager;

    address public owner;

    /// Sentinel: if calls[i].target == TAKE, data is abi.encode(Currency, amount).
    address constant TAKE = address(0x0000000000000000000000000000000000000001);
    /// Sentinel: external Uniswap V2/V3 swaps executed inside the flash-accounting
    /// callback. `data` carries (router, tokenIn, tokenOut, [fee], [amountIn], deadline)
    /// — the *FIXED variants carry an explicit amountIn; the others swap the full
    /// current balance of tokenIn. The router address is supplied by the caller so
    /// it is chain-aware.
    address constant SWAP_V2 = address(0x0000000000000000000000000000000000000002);
    address constant SWAP_V3 = address(0x0000000000000000000000000000000000000003);
    address constant SWAP_V2_FIXED = address(0x0000000000000000000000000000000000000004);
    address constant SWAP_V3_FIXED = address(0x0000000000000000000000000000000000000005);
    /// Sentinel: Balancer V2 swap via the Vault. `data` carries
    /// (vault, poolId, tokenIn, tokenOut, amountIn, deadline) — amountIn == 0
    /// swaps the full current balance of tokenIn (dynamic), else the fixed amount.
    address constant SWAP_BALANCER = address(0x0000000000000000000000000000000000000006);
    /// Sentinel: Curve StableSwap exchange. `data` =
    /// (pool, tokenIn, int128 i, int128 j, amountIn) — amountIn == 0 → dynamic.
    address constant SWAP_CURVE = address(0x0000000000000000000000000000000000000007);
    /// Sentinel: Curve CryptoSwap/Tricrypto exchange (uint256 indices). Same data
    /// layout as SWAP_CURVE (i/j are 0..2, byte-identical to int128).
    address constant SWAP_CURVE_CRYPTO = address(uint160(14));
    /// Sentinel: ERC-4626 deposit/redeem. `data` = (vault, asset, tokenIn, amountIn).
    /// tokenIn == asset → deposit (asset→shares); tokenIn == vault → redeem.
    address constant SWAP_ERC4626 = address(0x0000000000000000000000000000000000000008);
    /// Sentinel: wstETH/weETH-style wrap/unwrap. `data` =
    /// (wrapper, underlying, tokenIn, amountIn). tokenIn == underlying → wrap.
    address constant SWAP_WRAP = address(0x0000000000000000000000000000000000000009);
    /// Sentinel: Uniswap-V3-fork swap whose `exactInputSingle` KEEPS a deadline
    /// param (PancakeSwap V3 / DragonSwap). `data` =
    /// (router, tokenIn, tokenOut, fee, amountIn, deadline); amountIn == 0 → dynamic.
    address constant SWAP_V3_DEADLINE = address(0x000000000000000000000000000000000000000A);
    /// Sentinel: Maker/Sky LitePSM DAI↔gem (USDC). `data` =
    /// (psm, dai, gem, tokenIn, amountIn). tokenIn == gem → sellGem; else buyGem.
    address constant SWAP_LITEPSM = address(uint160(11));
    /// Sentinel: Sky DaiUsds 1:1 converter. `data` =
    /// (converter, dai, usds, tokenIn, amountIn). tokenIn == dai → daiToUsds; else usdsToDai.
    address constant SWAP_DAIUSDS = address(uint160(12));
    /// Sentinel: Balancer V3 swap via the Router (Permit2-funded). `data` =
    /// (router, pool, tokenIn, tokenOut, amountIn, deadline); amountIn == 0 → dynamic.
    address constant SWAP_BALANCER_V3 = address(uint160(13));
    /// Sentinel: Velodrome/Aerodrome V2 (Solidly) swap. `data` (dynamic) =
    /// (router, tokenIn, tokenOut, bool stable, factory, deadline) → swap full
    /// balance; `_FIXED` adds an explicit `amountIn` before `deadline`.
    address constant SWAP_VELO_V2 = address(uint160(15));
    address constant SWAP_VELO_V2_FIXED = address(uint160(16));
    /// Sentinel: Velodrome Slipstream (CL) swap. `data` (dynamic) =
    /// (router, tokenIn, tokenOut, int24 tickSpacing, deadline) → swap full
    /// balance; `_FIXED` adds an explicit `amountIn` before `deadline`.
    address constant SWAP_SLIPSTREAM = address(uint160(17));
    address constant SWAP_SLIPSTREAM_FIXED = address(uint160(18));
    /// Sentinel: Fluid DEX T1 swap via the pool's `swapIn`. `data` =
    /// (pool, tokenIn, tokenOut, wrappedNative, bool swap0to1, bool inNative,
    /// bool outNative, amountIn); amountIn == 0 -> dynamic. tokenIn/tokenOut
    /// are graph tokens (a native side is the wrapped native); the native
    /// flags select unwrap+msg.value in / wrap native out.
    /// Sentinel: Liquidity Book swap (LFJ/Merchant Moe), see LiquidityBookLeg.
    address constant SWAP_LIQUIDITY_BOOK = address(uint160(19));
    address constant SWAP_FLUID = address(uint160(20));
    /// Sentinel: PancakeSwap Infinity CL swap via a direct Vault lock (no
    /// UniversalRouter/Permit2). `data` = (vault, wrappedNative, PoolKey,
    /// bool zeroForOne, amountIn); amountIn == 0 -> dynamic. PoolKey carries
    /// raw currencies (native = address(0)).
    address constant SWAP_INFINITY = address(uint160(21));
    /// Sentinel: Aave V3 supply/withdraw. `data` =
    /// (pool, aToken, underlying, tokenIn, amountIn); amountIn == 0 → dynamic.
    /// tokenIn == underlying → supply; tokenIn == aToken → withdraw.
    address constant SWAP_AAVE = address(uint160(22));
    /// Sentinel: Rocket Pool rETH mint/burn. `data` =
    /// (rETH, WETH, depositPool, tokenIn, amountIn); amountIn == 0 → dynamic.
    /// tokenIn == WETH → mint; tokenIn == rETH → burn.
    address constant SWAP_ROCKET_RETH = address(uint160(23));
    /// Sentinel: original Solidly / Ramses-lineage swap (Route without
    /// factory). `data` = (router, tokenIn, tokenOut, bool stable,
    /// amountIn, deadline); amountIn == 0 -> dynamic full balance.
    /// Added 2026-12-16 (Batch 3 L3 wiring: Shadow/Etherex/Equalizer).
    address constant SWAP_SOLIDLY = address(uint160(24));
    /// Sentinel: Camelot-style V2 swap (HyperSwap). `data` =
    /// (router, tokenIn, tokenOut, amountIn, deadline);
    /// amountIn == 0 -> dynamic full balance; referrer = address(0).
    address constant SWAP_CAMELOT_V2 = address(uint160(25));
    /// Sentinel: Algebra CL swap (QuickSwap V3 / Camelot V3 / KittenSwap /
    /// nest). `data` = (router, tokenIn, tokenOut, deployer, hasDeployer,
    /// amountIn, deadline); amountIn == 0 -> dynamic full balance.
    /// hasDeployer selects the Integral params shape. Added 2026-12-23.
    /// NOTE: deployed routers predating this branch fall through to
    /// _execExternal on address(26) and revert — whole-cycle validation
    /// filters such cycles, never a silent mis-execution. Redeploy
    /// required before live Algebra legs.
    address constant SWAP_ALGEBRA = address(uint160(26));
    /// Sentinel: Spark PSM3 swapExactIn (USDS/sUSDS/USDC pairs).
    /// `data` = (psm, tokenIn, tokenOut, amountIn); amountIn == 0 -> dynamic.
    /// Added 2026-12-27 (stablecoin legs). NOTE: deployed routers
    /// predating this branch fall through to _execExternal on
    /// address(27..29) and revert — whole-cycle validation filters such
    /// cycles, never a silent mis-execution. Redeploy required before
    /// live PSM3/Comet/LST-mint legs.
    address constant SWAP_PSM3 = address(uint160(27));
    /// Sentinel: Compound III Comet supply/withdraw. `data` =
    /// (comet, baseToken, tokenIn, amountIn); amountIn == 0 -> dynamic.
    /// tokenIn == baseToken -> supply; tokenIn == comet -> withdraw.
    address constant SWAP_COMET = address(uint160(28));
    /// Sentinel: LST primary mint (stETH submit / frxETHMinter submit),
    /// mint only. `data` = (lst, weth, minter, tokenIn, amountIn);
    /// amountIn == 0 -> dynamic. minter == address(0) -> lst.submit(0);
    /// else minter.submit().
    address constant SWAP_LST_MINT = address(uint160(29));
    /// Sentinel: Metric propAMM swap. `data` = (simpleRouter, pool,
    /// tokenIn, tokenOut, zeroForOne, amountIn, deadline); amountIn == 0
    /// -> dynamic full balance. Added 2026-12-27. NOTE: deployed routers
    /// predating this branch fall through to _execExternal on address(30)
    /// and revert — redeploy required before live Metric legs.
    address constant SWAP_METRIC = address(uint160(30));
    /// Wrapped-native wrap/unwrap (WETH9 deposit/withdraw). data:
    /// (wrapped, tokenIn, amountIn); tokenIn == address(0) -> wrap.
    /// amountIn == 0 -> dynamic. Deployed routers predating this branch
    /// fall through to _execExternal on address(31) and revert —
    /// whole-cycle validation filters such cycles; redeploy required
    /// before live wrapped-native legs.
    address constant SWAP_WRAPPED_NATIVE = address(uint160(31));
    /// LST/LRT primary stake (mETH stake / rsETH depositETH), mint
    /// only. data: (lst, weth, staking, mode, tokenIn, amountIn);
    /// mode 0 = Mantle, 1 = Kelp. amountIn == 0 -> dynamic.
    address constant SWAP_LST_STAKE = address(uint160(32));
    /// Transient-storage slot holding the Infinity Vault expected to call
    /// `lockAcquired` (set immediately before `vault.lock`, cleared in the
    /// callback). Authenticates the callback without a constructor arg.
    bytes32 constant INFINITY_VAULT_SLOT = keccak256("arlanda.infinity.expectedVault");
    /// Canonical Permit2 (Balancer V3 pulls token-in through it).
    address constant PERMIT2 = 0x000000000022D473030F116dDEE9F6B43aC78BA3;

    // ABI-compatible struct for decoding — matches Call3 layout.
    struct Call3Data {
        address target;
        bytes data;
    }

    /// Per-currency amounts we owe V4 (need to settle after external swaps).
    mapping(Currency => uint256) private _settleAmounts;
    Currency[] private _settleKeys;

    // -----------------------------------------------------------------------
    // Errors
    // -----------------------------------------------------------------------

    error CallFailed(uint256 index, address target, bytes reason);
    error InsufficientProfit(uint256 profit, uint256 min);
    error NotOwner(address caller);
    error Unauthorized(address caller);
    error SweepFailed(address token);

    // -----------------------------------------------------------------------
    // Modifiers
    // -----------------------------------------------------------------------

    modifier onlyOwner() {
        if (msg.sender != owner) revert NotOwner(msg.sender);
        _;
    }

    // -----------------------------------------------------------------------
    // Constructor
    // -----------------------------------------------------------------------

    constructor(IPoolManager _poolManager) {
        poolManager = _poolManager;
        owner = msg.sender;
    }

    // -----------------------------------------------------------------------
    // IArbitrageRouter
    // -----------------------------------------------------------------------

    function multicall(
        Call3[] calldata calls,
        address profitToken,
        uint256 minProfit
    ) external payable returns (uint256 profit) {
        bytes memory result =
            poolManager.unlock(abi.encode(msg.sender, calls, profitToken, minProfit));
        profit = abi.decode(result, (uint256));
        if (profit < minProfit) revert InsufficientProfit(profit, minProfit);
    }

    // -----------------------------------------------------------------------
    // V4 unlock callback
    // -----------------------------------------------------------------------

    function unlockCallback(bytes calldata data) external override returns (bytes memory) {
        if (msg.sender != address(poolManager)) revert Unauthorized(msg.sender);
        (
            address refundTo,
            Call3Data[] memory calls,
            address profitToken,
            uint256 _minProfit
        ) = abi.decode(data, (address, Call3Data[], address, uint256));

        // 1. Execute all calls ----------------------------------------------
        //     target == poolManager → V4 pool swap
        //     target == TAKE        → take() tokens from V4 (borrow, no swap)
        //     otherwise             → forward to external DEX

        for (uint256 i = 0; i < calls.length; i++) {
            if (calls[i].target == address(poolManager)) {
                _execV4Swap(calls[i].data);
            } else if (calls[i].target == TAKE) {
                (Currency currency, uint256 amount) =
                    abi.decode(calls[i].data, (Currency, uint256));
                poolManager.take(currency, address(this), amount);
                _recordSettle(currency, uint256(amount));
            } else if (calls[i].target == SWAP_V3) {
                _execV3Swap(calls[i].data, false);
            } else if (calls[i].target == SWAP_V3_FIXED) {
                _execV3Swap(calls[i].data, true);
            } else if (calls[i].target == SWAP_V2) {
                _execV2Swap(calls[i].data, false);
            } else if (calls[i].target == SWAP_V2_FIXED) {
                _execV2Swap(calls[i].data, true);
            } else if (calls[i].target == SWAP_BALANCER) {
                _execBalancerSwap(calls[i].data);
            } else if (calls[i].target == SWAP_CURVE) {
                _execCurveSwap(calls[i].data);
            } else if (calls[i].target == SWAP_CURVE_CRYPTO) {
                _execCurveCryptoSwap(calls[i].data);
            } else if (calls[i].target == SWAP_ERC4626) {
                _execErc4626(calls[i].data);
            } else if (calls[i].target == SWAP_WRAP) {
                _execWrap(calls[i].data);
            } else if (calls[i].target == SWAP_V3_DEADLINE) {
                _execV3SwapDeadline(calls[i].data);
            } else if (calls[i].target == SWAP_LITEPSM) {
                _execLitePsm(calls[i].data);
            } else if (calls[i].target == SWAP_DAIUSDS) {
                _execDaiUsds(calls[i].data);
            } else if (calls[i].target == SWAP_BALANCER_V3) {
                _execBalancerV3Swap(calls[i].data);
            } else if (calls[i].target == SWAP_VELO_V2) {
                _execVelodromeV2Swap(calls[i].data, false);
            } else if (calls[i].target == SWAP_VELO_V2_FIXED) {
                _execVelodromeV2Swap(calls[i].data, true);
            } else if (calls[i].target == SWAP_SLIPSTREAM) {
                _execSlipstreamSwap(calls[i].data, false);
            } else if (calls[i].target == SWAP_SLIPSTREAM_FIXED) {
                _execSlipstreamSwap(calls[i].data, true);
            } else if (calls[i].target == SWAP_FLUID) {
                _execFluidSwap(calls[i].data);
            } else if (calls[i].target == SWAP_INFINITY) {
                _execInfinitySwap(calls[i].data);
            } else if (calls[i].target == SWAP_AAVE) {
                _execAave(calls[i].data);
            } else if (calls[i].target == SWAP_ROCKET_RETH) {
                _execRocketReth(calls[i].data);
            } else if (calls[i].target == SWAP_SOLIDLY) {
                _execSolidlySwap(calls[i].data);
            } else if (calls[i].target == SWAP_CAMELOT_V2) {
                _execCamelotV2Swap(calls[i].data);
            } else if (calls[i].target == SWAP_ALGEBRA) {
                _execAlgebraSwap(calls[i].data);
            } else if (calls[i].target == SWAP_PSM3) {
                _execPsm3(calls[i].data);
            } else if (calls[i].target == SWAP_COMET) {
                _execComet(calls[i].data);
            } else if (calls[i].target == SWAP_LST_MINT) {
                _execLstMint(calls[i].data);
            } else if (calls[i].target == SWAP_METRIC) {
                _execMetricSwap(calls[i].data);
            } else if (calls[i].target == SWAP_WRAPPED_NATIVE) {
                _execWrappedNative(calls[i].data);
            } else if (calls[i].target == SWAP_LST_STAKE) {
                _execLstStake(calls[i].data);
            } else if (calls[i].target == SWAP_LIQUIDITY_BOOK) {
                _execLiquidityBookSwap(calls[i].data);
            } else {
                _execExternal(calls[i], i);
            }
        }

        // 2. Settle all recorded deltas (positive from V4 swap, or negative
        //    from take()).  We sync + transfer + settle for each currency.

        uint256 keysLen = _settleKeys.length;
        for (uint256 i = 0; i < keysLen; i++) {
            Currency c = _settleKeys[i];
            uint256 owed = _settleAmounts[c];
            if (owed > 0) {
                address token = Currency.unwrap(c);
                if (token == address(0)) {
                    // Native currency: settle pays via msg.value (no
                    // sync/transfer — IERC20(address(0)) would revert,
                    // which made every native-input V4 leg unsettleable).
                    poolManager.settle{value: owed}();
                } else {
                    poolManager.sync(c);
                    IERC20(token).safeTransfer(address(poolManager), owed);
                    poolManager.settle();
                }
            }
            delete _settleAmounts[c];
        }
        delete _settleKeys;

        // 3. Extract & return profit ----------------------------------------

        uint256 profitBalance;
        if (profitToken == address(0)) {
            profitBalance = address(this).balance;
            if (profitBalance > 0) {
                (bool ok,) = refundTo.call{value: profitBalance}("");
                if (!ok) revert SweepFailed(address(0));
            }
        } else {
            profitBalance = IERC20(profitToken).balanceOf(address(this));
            if (profitBalance > 0) {
                IERC20(profitToken).safeTransfer(refundTo, profitBalance);
            }
        }

        return abi.encode(profitBalance);
    }

    // -----------------------------------------------------------------------
    // Sweep — return tokens to the caller
    // -----------------------------------------------------------------------

    /// @notice Return the full contract balance of `token` to `msg.sender`.
    ///         Anyone can call this to reclaim tokens left in the contract
    ///         after a `multicall()` execution.
    function sweep(address token) external {
        uint256 amount = IERC20(token).balanceOf(address(this));
        if (amount > 0) {
            IERC20(token).safeTransfer(msg.sender, amount);
        }
    }

    /// @notice Return the full native ETH balance to `msg.sender`.
    function sweepETH() external {
        uint256 amount = address(this).balance;
        if (amount > 0) {
            (bool ok,) = msg.sender.call{value: amount}("");
            if (!ok) revert SweepFailed(address(0));
        }
    }

    // -----------------------------------------------------------------------
    // Rescue — owner-only emergency withdrawal
    // -----------------------------------------------------------------------

    /// @notice Owner-only: send `amount` of `token` to `to`.
    ///         Used to recover accidentally sent tokens.
    function rescue(address token, address to, uint256 amount) external onlyOwner {
        IERC20(token).safeTransfer(to, amount);
    }

    /// @notice Owner-only: send `amount` native ETH to `to`.
    function rescueETH(address to, uint256 amount) external onlyOwner {
        (bool ok,) = to.call{value: amount}("");
        if (!ok) revert SweepFailed(address(0));
    }

    // -----------------------------------------------------------------------
    // Ownership
    // -----------------------------------------------------------------------

    /// @notice Transfer contract ownership.
    function transferOwnership(address newOwner) external onlyOwner {
        owner = newOwner;
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    function _execV4Swap(bytes memory callData) internal {
        (
            PoolKey memory key,
            IPoolManager.SwapParams memory params,
            bytes memory hookData
        ) = abi.decode(callData, (PoolKey, IPoolManager.SwapParams, bytes));

        // Credit sentinel: amountSpecified == 0 means "swap the full current
        // balance of the input token" (the previous leg's output, take()'n to this
        // router as a real balance) — mirrors the _execV3Swap/_execV2Swap dynamic
        // path. Only the FIRST leg carries an explicit (negative, exact-input)
        // amount; intermediate legs chain via balance. Without this, a 0 reaches
        // PoolManager.swap and reverts SwapAmountCannotBeZero.
        if (params.amountSpecified == 0) {
            Currency inCur = params.zeroForOne ? key.currency0 : key.currency1;
            address inTok = Currency.unwrap(inCur);
            uint256 bal = inTok == address(0)
                ? address(this).balance
                : IERC20(inTok).balanceOf(address(this));
            if (bal == 0) return; // nothing to swap → skip leg
            params.amountSpecified = -int256(bal); // negative = exact input
        }

        BalanceDelta delta = poolManager.swap(key, params, hookData);

        int128 amt0 = delta.amount0();
        int128 amt1 = delta.amount1();

        // BalanceDelta convention:
        //   amount < 0  → we owe the pool → record for later settle()
        //   amount > 0  → pool owes us    → take() immediately
        if (amt0 < 0) {
            _recordSettle(key.currency0, uint128(-amt0));
        } else if (amt0 > 0) {
            poolManager.take(key.currency0, address(this), uint128(amt0));
        }

        if (amt1 < 0) {
            _recordSettle(key.currency1, uint128(-amt1));
        } else if (amt1 > 0) {
            poolManager.take(key.currency1, address(this), uint128(amt1));
        }
    }

    function _execExternal(Call3Data memory call, uint256 index) internal {
        (bool success, bytes memory ret) = call.target.call(call.data);
        if (!success) revert CallFailed(index, call.target, ret);
    }

    /// Execute a Uniswap V3 swap via SwapRouter02. `fixedAmount` selects whether
    /// the input amount is carried in `data` or read from the current balance.
    /// data (dynamic): (router, tokenIn, tokenOut, fee, deadline)
    /// data (fixed):   (router, tokenIn, tokenOut, fee, amountIn, deadline)
    function _execV3Swap(bytes memory data, bool fixedAmount) internal {
        address router;
        address tokenIn;
        address tokenOut;
        uint24 fee;
        uint256 amountIn;
        if (fixedAmount) {
            (router, tokenIn, tokenOut, fee, amountIn, ) =
                abi.decode(data, (address, address, address, uint24, uint256, uint256));
        } else {
            (router, tokenIn, tokenOut, fee, ) =
                abi.decode(data, (address, address, address, uint24, uint256));
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IERC20(tokenIn).forceApprove(router, amountIn);
        IV3SwapRouter02(router).exactInputSingle(
            IV3SwapRouter02.ExactInputSingleParams({
                tokenIn: tokenIn,
                tokenOut: tokenOut,
                fee: fee,
                recipient: address(this),
                amountIn: amountIn,
                amountOutMinimum: 0,
                sqrtPriceLimitX96: 0
            })
        );
    }

    /// Execute a Uniswap V2 swap via the V2 router.
    /// data (dynamic): (router, tokenIn, tokenOut, deadline)
    /// data (fixed):   (router, tokenIn, tokenOut, amountIn, deadline)
    function _execV2Swap(bytes memory data, bool fixedAmount) internal {
        address router;
        address tokenIn;
        address tokenOut;
        uint256 amountIn;
        uint256 deadline;
        if (fixedAmount) {
            (router, tokenIn, tokenOut, amountIn, deadline) =
                abi.decode(data, (address, address, address, uint256, uint256));
        } else {
            (router, tokenIn, tokenOut, deadline) =
                abi.decode(data, (address, address, address, uint256));
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IERC20(tokenIn).forceApprove(router, amountIn);
        address[] memory path = new address[](2);
        path[0] = tokenIn;
        path[1] = tokenOut;
        IUniswapV2Router(router).swapExactTokensForTokens(amountIn, 0, path, address(this), deadline);
    }

    /// Execute a Velodrome/Aerodrome V2 (Solidly) swap via its Router's
    /// `swapExactTokensForTokens` with a single-hop `Route{from,to,stable,factory}`.
    /// data (dynamic): (router, tokenIn, tokenOut, bool stable, factory, deadline)
    /// data (fixed):   (router, tokenIn, tokenOut, bool stable, factory, amountIn, deadline)
    function _execVelodromeV2Swap(bytes memory data, bool fixedAmount) internal {
        address router;
        address tokenIn;
        address tokenOut;
        bool stable;
        address factory;
        uint256 amountIn;
        uint256 deadline;
        if (fixedAmount) {
            (router, tokenIn, tokenOut, stable, factory, amountIn, deadline) =
                abi.decode(data, (address, address, address, bool, address, uint256, uint256));
        } else {
            (router, tokenIn, tokenOut, stable, factory, deadline) =
                abi.decode(data, (address, address, address, bool, address, uint256));
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IERC20(tokenIn).forceApprove(router, amountIn);
        IVelodromeRouter.Route[] memory routes = new IVelodromeRouter.Route[](1);
        routes[0] = IVelodromeRouter.Route({ from: tokenIn, to: tokenOut, stable: stable, factory: factory });
        IVelodromeRouter(router).swapExactTokensForTokens(amountIn, 0, routes, address(this), deadline);
    }

    /// Original Solidly / Ramses-lineage swap (sentinel 24). data:
    /// (router, tokenIn, tokenOut, stable, amountIn, deadline);
    /// amountIn == 0 -> dynamic full balance.
    function _execSolidlySwap(bytes memory data) internal {
        (address router, address tokenIn, address tokenOut, bool stable, uint256 amountIn, uint256 deadline) =
            abi.decode(data, (address, address, address, bool, uint256, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IERC20(tokenIn).forceApprove(router, amountIn);
        ISolidlyRouter.Route[] memory routes = new ISolidlyRouter.Route[](1);
        routes[0] = ISolidlyRouter.Route({ from: tokenIn, to: tokenOut, stable: stable });
        ISolidlyRouter(router).swapExactTokensForTokens(amountIn, 0, routes, address(this), deadline);
    }

    /// Camelot-style V2 swap (sentinel 25). data:
    /// (router, tokenIn, tokenOut, amountIn, deadline);
    /// amountIn == 0 -> dynamic full balance.
    function _execCamelotV2Swap(bytes memory data) internal {
        (address router, address tokenIn, address tokenOut, uint256 amountIn, uint256 deadline) =
            abi.decode(data, (address, address, address, uint256, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IERC20(tokenIn).forceApprove(router, amountIn);
        address[] memory path = new address[](2);
        path[0] = tokenIn;
        path[1] = tokenOut;
        ICamelotV2Router(router).swapExactTokensForTokensSupportingFeeOnTransferTokens(
            amountIn, 0, path, address(this), address(0), deadline);
    }

    /// Algebra CL swap (sentinel 26). data: (router, tokenIn, tokenOut,
    /// deployer, hasDeployer, amountIn, deadline); amountIn == 0 ->
    /// dynamic full balance. limitSqrtPrice 0 = no limit (Algebra
    /// convention, quoter-verified).
    function _execAlgebraSwap(bytes memory data) internal {
        (address router, address tokenIn, address tokenOut, address deployer,
            bool hasDeployer, uint256 amountIn, uint256 deadline) =
            abi.decode(data, (address, address, address, address, bool, uint256, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IERC20(tokenIn).forceApprove(router, amountIn);
        if (hasDeployer) {
            IAlgebraRouterIntegral(router).exactInputSingle(
                IAlgebraRouterIntegral.ExactInputSingleParams({
                    tokenIn: tokenIn,
                    tokenOut: tokenOut,
                    deployer: deployer,
                    recipient: address(this),
                    deadline: deadline,
                    amountIn: amountIn,
                    amountOutMinimum: 0,
                    limitSqrtPrice: 0
                })
            );
        } else {
            IAlgebraRouter(router).exactInputSingle(
                IAlgebraRouter.ExactInputSingleParams({
                    tokenIn: tokenIn,
                    tokenOut: tokenOut,
                    recipient: address(this),
                    deadline: deadline,
                    amountIn: amountIn,
                    amountOutMinimum: 0,
                    limitSqrtPrice: 0
                })
            );
        }
    }


    /// Metric propAMM swap (sentinel 30). data: (simpleRouter, pool,
    /// tokenIn, tokenOut, zeroForOne, amountIn, deadline); amountIn == 0
    /// -> dynamic full balance. amountOutMinimum 0: the whole-cycle
    /// profit guard is the protection (Fluid/Algebra precedent); the
    /// price-limit sentinel disables the limit so the swap either fills
    /// fully or reverts in the router (partial fill => output shortfall
    /// is caught by the cycle guard, never silently accepted as profit).
    function _execMetricSwap(bytes memory data) internal {
        (address router, address pool, address tokenIn, address tokenOut,
            bool zeroForOne, uint256 amountIn, uint256 deadline) =
            abi.decode(data, (address, address, address, address, bool, uint256, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        require(amountIn <= type(uint128).max, "Metric amountIn overflow");
        IERC20(tokenIn).forceApprove(router, amountIn);
        IMetricSimpleRouter(router).exactInputSingle(
            IMetricSimpleRouter.ExactInputSingleParams({
                pool: pool,
                tokenIn: tokenIn,
                tokenOut: tokenOut,
                zeroForOne: zeroForOne,
                amountIn: uint128(amountIn),
                amountOutMinimum: 0,
                recipient: address(this),
                deadline: deadline,
                priceLimitX64: zeroForOne ? 0 : type(uint128).max,
                extensionData: ""
            })
        );
    }

    /// Execute a Velodrome Slipstream (CL) swap via its SwapRouter's
    /// `exactInputSingle` (keyed by `tickSpacing`, not `fee`).
    /// data (dynamic): (router, tokenIn, tokenOut, int24 tickSpacing, deadline)
    /// data (fixed):   (router, tokenIn, tokenOut, int24 tickSpacing, amountIn, deadline)
    function _execSlipstreamSwap(bytes memory data, bool fixedAmount) internal {
        address router;
        address tokenIn;
        address tokenOut;
        int24 tickSpacing;
        uint256 amountIn;
        uint256 deadline;
        if (fixedAmount) {
            (router, tokenIn, tokenOut, tickSpacing, amountIn, deadline) =
                abi.decode(data, (address, address, address, int24, uint256, uint256));
        } else {
            (router, tokenIn, tokenOut, tickSpacing, deadline) =
                abi.decode(data, (address, address, address, int24, uint256));
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IERC20(tokenIn).forceApprove(router, amountIn);
        ISlipstreamRouter(router).exactInputSingle(
            ISlipstreamRouter.ExactInputSingleParams({
                tokenIn: tokenIn,
                tokenOut: tokenOut,
                tickSpacing: tickSpacing,
                recipient: address(this),
                deadline: deadline,
                amountIn: amountIn,
                amountOutMinimum: 0,
                sqrtPriceLimitX96: 0
            })
        );
    }

    /// Execute a Balancer V2 single-pool swap via the Vault.
    /// data: (vault, poolId, tokenIn, tokenOut, amountIn, deadline)
    ///   amountIn == 0 → swap the full current balanceOf(tokenIn) (dynamic).
    function _execBalancerSwap(bytes memory data) internal {
        (
            address vault,
            bytes32 poolId,
            address tokenIn,
            address tokenOut,
            uint256 amountIn,
            uint256 deadline
        ) = abi.decode(data, (address, bytes32, address, address, uint256, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IERC20(tokenIn).forceApprove(vault, amountIn);
        IBalancerVault(vault).swap(
            IBalancerVault.SingleSwap({
                poolId: poolId,
                kind: IBalancerVault.SwapKind.GIVEN_IN,
                assetIn: tokenIn,
                assetOut: tokenOut,
                amount: amountIn,
                userData: ""
            }),
            IBalancerVault.FundManagement({
                sender: address(this),
                fromInternalBalance: false,
                recipient: payable(address(this)),
                toInternalBalance: false
            }),
            0,        // limit (min out for GIVEN_IN); profit gated at unlock end
            deadline
        );
    }

    /// Curve 2-coin exchange. data: (pool, tokenIn, int128 i, int128 j, amountIn)
    ///   amountIn == 0 → swap the full current balanceOf(tokenIn) (dynamic).
    function _execCurveSwap(bytes memory data) internal {
        (address pool, address tokenIn, int128 i, int128 j, uint256 amountIn) =
            abi.decode(data, (address, address, int128, int128, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IERC20(tokenIn).forceApprove(pool, amountIn);
        ICurveExchange(pool).exchange(i, j, amountIn, 0);
    }

    /// Curve CryptoSwap/Tricrypto exchange (uint256 indices). data:
    /// (pool, tokenIn, uint256 i, uint256 j, amountIn). amountIn == 0 → dynamic.
    function _execCurveCryptoSwap(bytes memory data) internal {
        (address pool, address tokenIn, uint256 i, uint256 j, uint256 amountIn) =
            abi.decode(data, (address, address, uint256, uint256, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IERC20(tokenIn).forceApprove(pool, amountIn);
        ICurveCryptoExchange(pool).exchange(i, j, amountIn, 0);
    }

    /// ERC-4626 deposit (asset→shares) or redeem (shares→asset), keyed by tokenIn.
    /// data: (vault, asset, tokenIn, amountIn). amountIn == 0 → full balance.
    function _execErc4626(bytes memory data) internal {
        (address vault, address asset, address tokenIn, uint256 amountIn) =
            abi.decode(data, (address, address, address, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        if (tokenIn == asset) {
            IERC20(asset).forceApprove(vault, amountIn);
            IERC4626Vault(vault).deposit(amountIn, address(this));
        } else {
            // tokenIn == vault shares: redeem to the underlying (burns our shares).
            IERC4626Vault(vault).redeem(amountIn, address(this), address(this));
        }
    }

    /// wstETH/weETH-style wrap (underlying→wrapper) or unwrap, keyed by tokenIn.
    /// data: (wrapper, underlying, tokenIn, amountIn). amountIn == 0 → full balance.
    function _execWrap(bytes memory data) internal {
        (address wrapper, address underlying, address tokenIn, uint256 amountIn) =
            abi.decode(data, (address, address, address, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        if (tokenIn == underlying) {
            IERC20(underlying).forceApprove(wrapper, amountIn);
            IWrapToken(wrapper).wrap(amountIn);
        } else {
            IWrapToken(wrapper).unwrap(amountIn);
        }
    }

    /// V3-fork swap whose router keeps a deadline (PancakeSwap V3).
    /// data: (router, tokenIn, tokenOut, fee, amountIn, deadline). 0 → dynamic.
    function _execV3SwapDeadline(bytes memory data) internal {
        (address router, address tokenIn, address tokenOut, uint24 fee, uint256 amountIn, uint256 deadline) =
            abi.decode(data, (address, address, address, uint24, uint256, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IERC20(tokenIn).forceApprove(router, amountIn);
        IV3SwapRouterDeadline(router).exactInputSingle(
            IV3SwapRouterDeadline.ExactInputSingleParams({
                tokenIn: tokenIn,
                tokenOut: tokenOut,
                fee: fee,
                recipient: address(this),
                deadline: deadline,
                amountIn: amountIn,
                amountOutMinimum: 0,
                sqrtPriceLimitX96: 0
            })
        );
    }

    /// Maker/Sky LitePSM 1:1 DAI↔gem. data: (psm, dai, gem, tokenIn, amountIn).
    ///   tokenIn == gem → sellGem (gem→DAI); else buyGem (DAI→gem).
    function _execLitePsm(bytes memory data) internal {
        (address psm, address dai, address gem, address tokenIn, uint256 amountIn) =
            abi.decode(data, (address, address, address, address, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        if (tokenIn == gem) {
            IERC20(gem).forceApprove(psm, amountIn);
            ILitePsm(psm).sellGem(address(this), amountIn);
        } else {
            // DAI → gem: gemAmt = daiIn / to18ConversionFactor (fees assumed 0).
            uint256 gemAmt = amountIn / ILitePsm(psm).to18ConversionFactor();
            if (gemAmt == 0) return;
            IERC20(dai).forceApprove(psm, amountIn);
            ILitePsm(psm).buyGem(address(this), gemAmt);
        }
    }

    /// Sky DaiUsds 1:1 converter. data: (converter, dai, usds, tokenIn, amountIn).
    function _execDaiUsds(bytes memory data) internal {
        (address converter, address dai, address usds, address tokenIn, uint256 amountIn) =
            abi.decode(data, (address, address, address, address, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        if (tokenIn == dai) {
            IERC20(dai).forceApprove(converter, amountIn);
            IDaiUsds(converter).daiToUsds(address(this), amountIn);
        } else {
            IERC20(usds).forceApprove(converter, amountIn);
            IDaiUsds(converter).usdsToDai(address(this), amountIn);
        }
    }

    /// Balancer V3 swap via the Router (funded through Permit2). data:
    /// (router, pool, tokenIn, tokenOut, amountIn, deadline). amountIn == 0 → dynamic.
    function _execBalancerV3Swap(bytes memory data) internal {
        (address router, address pool, address tokenIn, address tokenOut, uint256 amountIn, uint256 deadline) =
            abi.decode(data, (address, address, address, address, uint256, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        // V3 pulls token-in via Permit2: approve token->Permit2, then Permit2->router.
        IERC20(tokenIn).forceApprove(PERMIT2, amountIn);
        IPermit2(PERMIT2).approve(tokenIn, router, uint160(amountIn), uint48(deadline));
        IBalancerV3Router(router).swapSingleTokenExactIn(
            pool, tokenIn, tokenOut, amountIn, 0, deadline, false, ""
        );
    }

    /// Fluid DEX T1 swap. data: (pool, tokenIn, tokenOut, wrappedNative,
    /// swap0to1, inNative, outNative, amountIn). amountIn == 0 -> dynamic
    /// (full balanceOf(tokenIn); tokenIn is the wrapped native on a native
    /// leg). amountOutMin is 0 — the cycle profit gate at unlock end is the
    /// slippage check, as with every other leg.
    function _execFluidSwap(bytes memory data) internal {
        (
            address pool,
            address tokenIn,
            ,
            address wrappedNative,
            bool swap0to1,
            bool inNative,
            bool outNative,
            uint256 amountIn
        ) = abi.decode(data, (address, address, address, address, bool, bool, bool, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        uint256 ethBefore = address(this).balance;
        if (inNative) {
            // Unwrap exactly amountIn; swapIn requires msg.value == amountIn
            // for a native token-in and reverts on any mismatch.
            IWrappedNative(wrappedNative).withdraw(amountIn);
            IFluidDexT1(pool).swapIn{value: amountIn}(swap0to1, amountIn, 0, address(this));
        } else {
            // The pool pulls token-in from us to the Liquidity layer inside
            // its liquidityCallback, so the pool is the spender.
            IERC20(tokenIn).forceApprove(pool, amountIn);
            IFluidDexT1(pool).swapIn(swap0to1, amountIn, 0, address(this));
        }
        if (outNative) {
            // Wrap whatever native arrived (balance delta, so pre-existing
            // ETH dust is left untouched).
            uint256 received = address(this).balance - ethBefore;
            if (received > 0) {
                IWrappedNative(wrappedNative).deposit{value: received}();
            }
        }
    }

    /// PancakeSwap Infinity CL swap via a direct Vault lock.
    /// data: (vault, wrappedNative, PoolKey, zeroForOne, amountIn).
    /// amountIn == 0 -> dynamic (full balance of the graph token-in, i.e.
    /// the wrapped native when the input currency is native).
    function _execInfinitySwap(bytes memory data) internal {
        (
            address vault,
            address wrappedNative,
            IInfinityCLPoolManager.InfinityPoolKey memory key,
            bool zeroForOne,
            uint256 amountIn
        ) = abi.decode(
            data,
            (address, address, IInfinityCLPoolManager.InfinityPoolKey, bool, uint256)
        );
        address currencyIn = zeroForOne ? key.currency0 : key.currency1;
        address currencyOut = zeroForOne ? key.currency1 : key.currency0;
        bool inNative = currencyIn == address(0);
        bool outNative = currencyOut == address(0);
        if (amountIn == 0) {
            amountIn = IERC20(inNative ? wrappedNative : currencyIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        uint256 ethBefore = address(this).balance;
        if (inNative) {
            // Settle inside the lock pays native via settle{value}; unwrap
            // up front (any unspent remainder is re-wrapped below).
            IWrappedNative(wrappedNative).withdraw(amountIn);
        }
        // Authenticate the lockAcquired callback: only this vault, only once.
        bytes32 slot = INFINITY_VAULT_SLOT;
        assembly { tstore(slot, vault) }
        IInfinityVault(vault).lock(abi.encode(vault, key, zeroForOne, amountIn));
        assembly { tstore(slot, 0) }
        if (inNative || outNative) {
            // Re-wrap native excess: unspent input (partial fill) and/or
            // native output taken from the Vault.
            uint256 excess = address(this).balance - ethBefore;
            if (excess > 0) {
                IWrappedNative(wrappedNative).deposit{value: excess}();
            }
        }
    }

    /// Infinity Vault lock callback (ILockCallback). Only callable by the
    /// vault armed in transient storage by `_execInfinitySwap`, exactly once
    /// per lock. Runs the CL swap and reconciles both deltas: negative =
    /// owed to the Vault (settle), positive = owed to us (take).
    function lockAcquired(bytes calldata data) external returns (bytes memory) {
        bytes32 slot = INFINITY_VAULT_SLOT;
        address expected;
        assembly { expected := tload(slot) }
        if (expected == address(0) || msg.sender != expected) {
            revert Unauthorized(msg.sender);
        }
        assembly { tstore(slot, 0) }
        (
            address vault,
            IInfinityCLPoolManager.InfinityPoolKey memory key,
            bool zeroForOne,
            uint256 amountIn
        ) = abi.decode(data, (address, IInfinityCLPoolManager.InfinityPoolKey, bool, uint256));
        if (vault != expected) revert Unauthorized(vault);
        // Exact input: amountSpecified < 0. Price limit at the tick bound so
        // the full amount executes unless liquidity runs out (partial fill
        // then leaves input unspent, reconciled by the delta amounts).
        uint160 sqrtLimit = zeroForOne
            ? uint160(4295128740) // MIN_SQRT_PRICE + 1
            : uint160(1461446703485210103287273052203988822378723970341); // MAX - 1
        int256 delta = IInfinityCLPoolManager(key.poolManager).swap(
            key,
            IInfinityCLPoolManager.SwapParams({
                zeroForOne: zeroForOne,
                amountSpecified: -int256(amountIn),
                sqrtPriceLimitX96: sqrtLimit
            }),
            ""
        );
        int128 amt0 = int128(delta >> 128);
        int128 amt1 = int128(delta);
        _reconcileInfinityDelta(vault, key.currency0, amt0);
        _reconcileInfinityDelta(vault, key.currency1, amt1);
        return "";
    }

    function _reconcileInfinityDelta(address vault, address currency, int128 amount) internal {
        if (amount < 0) {
            uint256 owed = uint256(uint128(-amount));
            if (currency == address(0)) {
                IInfinityVault(vault).settle{value: owed}();
            } else {
                IInfinityVault(vault).sync(currency);
                IERC20(currency).safeTransfer(vault, owed);
                IInfinityVault(vault).settle();
            }
        } else if (amount > 0) {
            IInfinityVault(vault).take(currency, address(this), uint256(uint128(amount)));
        }
    }

    /// Aave V3 supply (underlying→aToken) or withdraw (aToken→underlying),
    /// keyed by tokenIn. data: (pool, aToken, underlying, tokenIn, amountIn).
    /// amountIn == 0 → full balance of tokenIn.
    ///
    /// Withdraw amount handling is load-bearing: aToken balances are scaled,
    /// so supplying `amt` can leave a balance of `amt - 1` wei and an
    /// exact-amount withdraw reverts (measured on mainnet aWETH
    /// 2026-12-15: supply 0.1 → balance 0.1-1wei, withdraw(0.1) reverted,
    /// withdraw(type(uint256).max) returned 0.1-1wei). Dynamic withdraw
    /// therefore uses max (Aave's full-balance sentinel) and fixed withdraw
    /// is capped to the actual balance, leaving at most dust behind; the
    /// cycle profit gate accounts for it.
    function _execAave(bytes memory data) internal {
        (address pool, address aToken, address underlying, address tokenIn, uint256 amountIn) =
            abi.decode(data, (address, address, address, address, uint256));
        if (tokenIn == underlying) {
            if (amountIn == 0) {
                amountIn = IERC20(underlying).balanceOf(address(this));
            }
            if (amountIn == 0) return;
            IERC20(underlying).forceApprove(pool, amountIn);
            IAaveV3Pool(pool).supply(underlying, amountIn, address(this), 0);
        } else {
            uint256 bal = IERC20(aToken).balanceOf(address(this));
            if (bal == 0) return;
            uint256 amount = amountIn == 0
                ? type(uint256).max
                : (amountIn < bal ? amountIn : bal);
            IAaveV3Pool(pool).withdraw(underlying, amount, address(this));
        }
    }

    /// Rocket Pool rETH mint (WETH→rETH) or burn (rETH→WETH), keyed by
    /// tokenIn. data: (rETH, WETH, depositPool, tokenIn, amountIn).
    /// amountIn == 0 → full balance of tokenIn.
    ///
    /// Mint: unwrap WETH to native ETH, deposit into the Rocket Pool
    /// deposit pool (mints rETH to this contract net of the deposit fee;
    /// min 0.01 ETH / max / enabled enforced by the pool — the Rust linear
    /// leg mirrors fee+cap in its rate/caps, and a violating leg reverts
    /// here, filtering the cycle in eth_call validation). Freshly minted
    /// rETH was transferable in the same block in mainnet eth_call
    /// simulation (2026-12-15), so the next leg can sell it immediately.
    /// Burn: burn rETH for native ETH (bounded by liquid collateral,
    /// mirrored as the leg's cap), then re-wrap exactly the ETH received
    /// (balance delta, so pre-existing ETH dust/msg.value is untouched).
    function _execRocketReth(bytes memory data) internal {
        (address reth, address weth, address depositPool, address tokenIn, uint256 amountIn) =
            abi.decode(data, (address, address, address, address, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        if (tokenIn == weth) {
            IWETH9(weth).withdraw(amountIn);
            IRocketDepositPool(depositPool).deposit{value: amountIn}();
        } else {
            uint256 bal = IERC20(reth).balanceOf(address(this));
            if (amountIn > bal) amountIn = bal;
            if (amountIn == 0) return;
            uint256 ethBefore = address(this).balance;
            IRocketTokenReth(reth).burn(amountIn);
            uint256 ethReceived = address(this).balance - ethBefore;
            if (ethReceived > 0) {
                IWETH9(weth).deposit{value: ethReceived}();
            }
        }
    }

    /// Spark PSM3 swap. data: (psm, tokenIn, tokenOut, amountIn).
    /// amountIn == 0 -> full balance of tokenIn.
    function _execPsm3(bytes memory data) internal {
        (address psm, address tokenIn, address tokenOut, uint256 amountIn) =
            abi.decode(data, (address, address, address, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IERC20(tokenIn).forceApprove(psm, amountIn);
        IPsm3(psm).swapExactIn(tokenIn, tokenOut, amountIn, 0, address(this), 0);
    }

    /// Compound III Comet supply/withdraw, keyed by tokenIn.
    /// data: (comet, baseToken, tokenIn, amountIn). amountIn == 0 -> full
    /// balance. Withdraw is capped to the Comet (present-value) balance:
    /// supplying `amt` can credit `amt - 1` wei after index rounding, and
    /// an exact-amount withdraw above balance would borrow instead of
    /// reverting — capping keeps the leg a pure redeem.
    function _execComet(bytes memory data) internal {
        (address comet, address baseToken, address tokenIn, uint256 amountIn) =
            abi.decode(data, (address, address, address, uint256));
        if (tokenIn == baseToken) {
            if (amountIn == 0) {
                amountIn = IERC20(baseToken).balanceOf(address(this));
            }
            if (amountIn == 0) return;
            IERC20(baseToken).forceApprove(comet, amountIn);
            IComet(comet).supply(baseToken, amountIn);
        } else {
            uint256 bal = IERC20(comet).balanceOf(address(this));
            if (bal == 0) return;
            uint256 amount = amountIn == 0 || amountIn > bal ? bal : amountIn;
            IComet(comet).withdraw(baseToken, amount);
        }
    }

    /// LST primary mint, keyed by tokenIn == weth (mint only; redeem is
    /// non-atomic and never encoded). data: (lst, weth, minter, tokenIn,
    /// amountIn). amountIn == 0 -> full WETH balance. Unwrap WETH to
    /// native ETH, then stETH.submit{value}(0) (minter == 0) or
    /// frxETHMinter.submit{value}() — both mint 1:1 to this contract.
    function _execLstMint(bytes memory data) internal {
        (address lst, address weth, address minter, address tokenIn, uint256 amountIn) =
            abi.decode(data, (address, address, address, address, uint256));
        if (tokenIn != weth) return;
        if (amountIn == 0) {
            amountIn = IERC20(weth).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IWETH9(weth).withdraw(amountIn);
        if (minter == address(0)) {
            IStEth(lst).submit{value: amountIn}(address(0));
        } else {
            IFrxEthMinter(minter).submit{value: amountIn}();
        }
    }

    /// Wrapped-native wrap/unwrap, keyed by tokenIn. data: (wrapped,
    /// tokenIn, amountIn). tokenIn == address(0) -> wrap native via
    /// deposit{value}; else unwrap via withdraw. amountIn == 0 -> full
    /// balance (native balance when wrapping — in a simple cycle the
    /// native balance at this leg is exactly the previous leg's output,
    /// since native is token-in of exactly one leg and no native settle
    /// debt can coexist with it). Fixed amounts are capped to balance.
    function _execWrappedNative(bytes memory data) internal {
        (address wrapped, address tokenIn, uint256 amountIn) =
            abi.decode(data, (address, address, uint256));
        if (tokenIn == address(0)) {
            uint256 bal = address(this).balance;
            if (amountIn == 0 || amountIn > bal) amountIn = bal;
            if (amountIn == 0) return;
            IWETH9(wrapped).deposit{value: amountIn}();
        } else {
            uint256 bal = IERC20(wrapped).balanceOf(address(this));
            if (amountIn == 0 || amountIn > bal) amountIn = bal;
            if (amountIn == 0) return;
            IWETH9(wrapped).withdraw(amountIn);
        }
    }

    /// LST/LRT primary stake, keyed by tokenIn == weth (mint only;
    /// redeem is a queue and never encoded). data: (lst, weth, staking,
    /// mode, tokenIn, amountIn). amountIn == 0 -> full WETH balance.
    /// Unwrap WETH to native ETH, then Mantle stake{value}(0) (mode 0)
    /// or Kelp depositETH{value}(0, "") (mode 1) — both mint to this
    /// contract at the protocol rate; the cycle profit gate is the
    /// slippage check, as with every other leg.
    function _execLstStake(bytes memory data) internal {
        (address lst, address weth, address staking, uint256 mode, address tokenIn, uint256 amountIn) =
            abi.decode(data, (address, address, address, uint256, address, uint256));
        if (tokenIn != weth) return;
        if (amountIn == 0) {
            amountIn = IERC20(weth).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IWETH9(weth).withdraw(amountIn);
        if (mode == 0) {
            IMantleStaking(staking).stake{value: amountIn}(0);
        } else {
            IKelpDepositPool(staking).depositETH{value: amountIn}(0, "");
        }
        // lst is carried for payload symmetry with sentinel 29; the
        // minted token is determined by the staking contract.
        lst;
    }

    function _recordSettle(Currency currency, uint256 amount) internal {
        if (_settleAmounts[currency] == 0 && amount != 0) {
            _settleKeys.push(currency);
        }
        _settleAmounts[currency] += amount;
    }

    // -----------------------------------------------------------------------
    // Receive ETH
    // -----------------------------------------------------------------------

    receive() external payable {}

    /// @notice Convenience: approve PoolManager to pull tokens during settle().
    function approvePoolManager(address token) external onlyOwner {
        IERC20(token).safeIncreaseAllowance(address(poolManager), type(uint256).max);
    }
}
