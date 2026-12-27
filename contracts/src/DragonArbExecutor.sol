// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {SafeERC20} from "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import {LiquidityBookLeg} from "./LiquidityBookLeg.sol";

/// DragonSwap V3 SwapRouter (PancakeV3 fork). PancakeV3's `exactInputSingle`
/// KEEPS the `deadline` field (unlike Uniswap's SwapRouter02, which dropped it),
/// so the params struct must include it or every call reverts.
interface IV3SwapRouter {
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

/// Uniswap/Pancake V2 router. DragonSwap V2 (PancakeV2 fork) uses this interface.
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
/// no fee/tickSpacing pool key. Selector 0xbc651188.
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

/// Algebra Integral SwapRouter with deployer in params (KittenSwap).
/// Selector 0x1679c792.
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

/// KLAYswap (Ozys) exchange/pool (KSLP). Custom AMM — NOT a Uniswap router.
/// `exchangePos(token, amount)` is an exact-INPUT sell: `token` is the input
/// token, output (the other side) is sent to msg.sender, net of fee. It is
/// `payable`: for a native-KAIA-paired pool, swapping KAIA in means
/// `exchangePos{value: amount}(address(0), amount)`; swapping out to KAIA sends
/// native value back (hence `receive()`). There is NO min-output arg — the
/// caller enforces slippage (we rely on the cycle-level minOut check).
interface IKSLP {
    function exchangePos(address token, uint256 amount) external payable returns (uint256);
}

/// Wrapped native (WKAIA). KLAYswap KAIA pools use native value, so we wrap/
/// unwrap at the boundary to keep the running cycle balance in WKAIA ERC20.
interface IWKAIA {
    function deposit() external payable;
    function withdraw(uint256) external;
}

/// DragonSwap V2 pair (PancakeV2 fork) — used as a FLASH source. `swap` with
/// non-empty `data` performs a flash swap: the pair sends the requested output
/// then calls back `pancakeCall` (Pancake fork uses `pancakeCall`, NOT
/// `uniswapV2Call` — verified on-chain), expecting repayment + the 0.25% fee.
interface IDragonV2Pair {
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
    function token0() external view returns (address);
    function token1() external view returns (address);
}

/// Solidly/Velodrome-fork router (Equilibre on Kava). Single-hop swap via a
/// V1-style Route `{from, to, stable}` (verified on-chain — no `factory` field).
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

/// DragonSwap V3 pool (PancakeV3 fork) — used as a deeper FLASH source. `flash`
/// sends the requested amounts then calls back `pancakeV3FlashCallback` (Pancake
/// fork name — verified on-chain) with the fee owed per side. Repay
/// amount + fee to the pool before the callback returns.
interface IDragonV3Pool {
    function flash(address recipient, uint256 amount0, uint256 amount1, bytes calldata data) external;
    function token0() external view returns (address);
    function token1() external view returns (address);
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


/// WETH9 wrap/unwrap of native ETH.
interface IWETH9 {
    function deposit() external payable;
    function withdraw(uint256 amount) external;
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


/// Velodrome/Aerodrome V2 router: Route carries the factory (different
/// selector than the original Solidly router above).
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

/// Uniswap V3 SwapRouter02: exactInputSingle params have NO deadline field
/// (unlike the PancakeV3 fork router in IV3SwapRouter above).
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

/// Curve StableSwap exchange (int128 indices; NG + classic share the ABI).
interface ICurveExchange {
    function exchange(int128 i, int128 j, uint256 dx, uint256 minDy) external returns (uint256);
}

/// Curve CryptoSwap/Tricrypto exchange (uint256 indices).
interface ICurveCryptoExchange {
    function exchange(uint256 i, uint256 j, uint256 dx, uint256 minDy) external returns (uint256);
}

/// Balancer V2 Vault single-pool swap.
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
    function swap(SingleSwap memory singleSwap, FundManagement memory funds, uint256 limit, uint256 deadline)
        external payable returns (uint256 amountCalculated);
}

/// Slipstream / Ramses V3 SwapRouter: exactInputSingle keys by int24
/// tickSpacing (not uint24 fee) and keeps the deadline field.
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

/// @title  DragonArbExecutor
/// @notice Atomic V2/V3 cycle executor for chains WITHOUT a Uniswap V4
///         PoolManager (e.g. Kaia / DragonSwap). It is deliberately separate
///         from `ArbitrageRouter` (which is built around V4 flash accounting):
///         this contract uses no flash accounting at all — the caller funds the
///         cycle up front.
///
///         Flow: `executeCycle` pulls `startAmount` of the cycle's first token
///         from the caller, runs each swap leg in sequence (each leg consuming
///         the running balance of its input token), then returns the entire
///         `profitToken` balance to the caller and reverts unless it covers
///         `minOut` (set this to startAmount + desired profit). Atomic: if any
///         leg reverts or the profit check fails, the whole tx reverts.
///
///         Legs are tagged V2 vs V3 by `Leg.kind`; the per-leg `router` makes it
///         chain- and DEX-aware (DragonSwap V2 router / V3 SwapRouter02).
contract DragonArbExecutor is LiquidityBookLeg {
    using SafeERC20 for IERC20;

    enum Kind {
        V2,          // 0
        V3,          // 1
        KlaySwap,    // 2
        Solidly,     // 3
        LiquidityBook, // 4: LFJ/Merchant Moe, fee = binStep | version<<16
        Fluid,       // 5: data = ArbitrageRouter sentinel-20 payload
        InfinityCLAMM, // 6: data = sentinel-21 payload (Vault lock)
        Aave,        // 7: data = sentinel-22 payload (supply/withdraw)
        RocketRETH,  // 8: data = sentinel-23 payload (mint/burn)
        SolidlyVelo, // 9: Velodrome Route w/ factory; data = abi.encode(factory)
        Curve,       // 10: data = sentinel-14/15-style payload (pool, tokenIn, i, j, amountIn); fee != 0 = crypto indices
        Balancer,    // 11: data = sentinel payload (vault, poolId, tokenIn, tokenOut, amountIn, deadline)
        V3Router02,  // 12: Uniswap SwapRouter02 (no deadline in params)
        Slipstream,  // 13: tickSpacing-keyed exactInputSingle w/ deadline; fee = tickSpacing (uint24 cast)
        CamelotV2,   // 14: Camelot-style V2 (HyperSwap); SupportingFeeOnTransfer form, referrer = address(0)
        Algebra,     // 15: Algebra CL; data = sentinel-26 payload (router, tokenIn, tokenOut, deployer, hasDeployer, amountIn, deadline)
        Psm3,        // 16: Spark PSM3; data = sentinel-27 payload (psm, tokenIn, tokenOut, amountIn)
        Comet,       // 17: Compound III Comet; data = sentinel-28 payload (comet, baseToken, tokenIn, amountIn)
        LstMint,     // 18: LST primary mint; data = sentinel-29 payload (lst, weth, minter, tokenIn, amountIn)
        Metric,        // 19: Metric propAMM; data = sentinel-30 payload (simpleRouter, pool, tokenIn, tokenOut, zeroForOne, amountIn, deadline)
        WrappedNative, // 20: wrapped-native wrap/unwrap; data = sentinel-31 payload (wrapped, tokenIn, amountIn)
        LstStake       // 21: LST/LRT primary stake; data = sentinel-32 payload (lst, weth, staking, mode, tokenIn, amountIn)
    }

    /// A swap leg. For V2/V3: `router` is the DEX router, `tokenIn`/`tokenOut`
    /// the ERC20s, `fee` the V3 tier. For KlaySwap: `router` is the POOL (KSLP
    /// exchange) address, and `tokenIn`/`tokenOut` are the pool's ON-CHAIN tokens
    /// where the native-KAIA side is the ZERO address (we wrap/unwrap WKAIA at
    /// that boundary). `fee` is unused for KlaySwap.
    struct Leg {
        Kind kind;
        address router;
        address tokenIn;
        address tokenOut;
        uint24 fee;
        /// Sentinel payload for Fluid/Infinity/Aave/RocketRETH kinds
        /// (identical ABI to the ArbitrageRouter sentinel data, amountIn
        /// 0 = dynamic full balance). Empty for V2/V3/KlaySwap/Solidly/LB.
        bytes data;
    }

    address public owner;
    /// Wrapped native (WKAIA), for KLAYswap native-KAIA wrap/unwrap boundaries.
    address public immutable wkaia;

    /// Flash guard: set only for the duration of our own `executeCycleFlash`, so
    /// `pancakeCall` can only run as our flash callback from the expected pair.
    bool private _flashing;
    address private _flashPair;

    error NotOwner(address caller);
    error NoLegs();
    error InsufficientOut(uint256 got, uint256 min);
    error LegFailed(uint256 index);
    error UnauthorizedFlash(address caller);
    error Unauthorized(address caller);
    bytes32 constant INFINITY_VAULT_SLOT = keccak256("arlanda.infinity.expectedVault");

    modifier onlyOwner() {
        if (msg.sender != owner) revert NotOwner(msg.sender);
        _;
    }

    constructor(address _wkaia) {
        owner = msg.sender;
        wkaia = _wkaia;
    }

    /// Receive native KAIA (KLAYswap pays out native value when swapping to the
    /// KAIA side; we wrap it to WKAIA immediately after).
    receive() external payable {}

    /// Execute a closed V2/V3 arbitrage cycle. `legs[0].tokenIn` is the start
    /// token; the caller must have approved this contract for `startAmount` of
    /// it. Reverts unless the final `profitToken` balance >= `minOut`.
    function executeCycle(
        Leg[] calldata legs,
        uint256 startAmount,
        address profitToken,
        uint256 minOut,
        uint256 deadline
    ) external returns (uint256 out) {
        if (legs.length == 0) revert NoLegs();
        // Pull the start token = profitToken (the cycle is closed, anchored at
        // profitToken). Using profitToken (not legs[0].tokenIn) is correct even
        // when leg 0 is a KLAYswap native-KAIA leg whose on-chain tokenIn is 0x0.
        IERC20(profitToken).safeTransferFrom(msg.sender, address(this), startAmount);
        _runLegs(legs, deadline);
        out = IERC20(profitToken).balanceOf(address(this));
        if (out < minOut) revert InsufficientOut(out, minOut);
        IERC20(profitToken).safeTransfer(msg.sender, out);
    }

    /// Prefunded variant: the contract already holds the start token
    /// (exactly the cycle input; legs consume full balances). Used by
    /// in-revm validation, where the validator deals the profit token to
    /// this contract in the fork cache instead of a caller approval.
    /// Returns the full final balance (start + profit). Permissionless
    /// like executeCycle (which also returns the entire balance).
    function executeCyclePrefunded(
        Leg[] calldata legs,
        address profitToken,
        uint256 minOut,
        uint256 deadline
    ) external returns (uint256 out) {
        if (legs.length == 0) revert NoLegs();
        _runLegs(legs, deadline);
        out = IERC20(profitToken).balanceOf(address(this));
        if (out < minOut) revert InsufficientOut(out, minOut);
        IERC20(profitToken).safeTransfer(msg.sender, out);
    }

    /// Flash-funded variant: borrow `borrowAmount` of `profitToken` from a
    /// DragonSwap V2 `flashPair` (0.25% fee), run the cycle, repay the flash, and
    /// send the remaining profit to the caller — no upfront capital needed.
    /// `flashPair` must contain `profitToken` and MUST NOT be a pool used in the
    /// cycle (the pair is reentrancy-locked during its own swap callback).
    function executeCycleFlash(
        Leg[] calldata legs,
        address flashPair,
        uint256 borrowAmount,
        address profitToken,
        uint256 minProfit,
        uint256 deadline
    ) external {
        if (legs.length == 0) revert NoLegs();
        // Which side of the pair is profitToken?
        bool token0IsProfit = IDragonV2Pair(flashPair).token0() == profitToken;
        (uint256 a0, uint256 a1) =
            token0IsProfit ? (borrowAmount, uint256(0)) : (uint256(0), borrowAmount);
        bytes memory data = abi.encode(legs, profitToken, borrowAmount, minProfit, deadline, msg.sender);
        _flashing = true;
        _flashPair = flashPair;
        IDragonV2Pair(flashPair).swap(a0, a1, address(this), data); // → pancakeCall
        _flashing = false;
        _flashPair = address(0);
    }

    /// DragonSwap V2 flash-swap callback (Pancake fork name). Runs the cycle with
    /// the borrowed funds, repays borrow + 0.25% fee, forwards profit to caller.
    function pancakeCall(address /*sender*/, uint256, uint256, bytes calldata data) external {
        if (!_flashing || msg.sender != _flashPair) revert UnauthorizedFlash(msg.sender);
        (
            Leg[] memory legs,
            address profitToken,
            uint256 borrow,
            uint256 minProfit,
            uint256 deadline,
            address caller
        ) = abi.decode(data, (Leg[], address, uint256, uint256, uint256, address));

        _runLegs(legs, deadline);

        // Repay borrow + 0.25% DragonSwap V2 fee: ceil(borrow * 10000 / 9975).
        uint256 repay = (borrow * 10000) / 9975 + 1;
        uint256 bal = IERC20(profitToken).balanceOf(address(this));
        if (bal < repay + minProfit) revert InsufficientOut(bal, repay + minProfit);
        IERC20(profitToken).safeTransfer(msg.sender, repay); // back to the pair
        IERC20(profitToken).safeTransfer(caller, bal - repay); // profit to caller
    }

    /// Flash-funded variant using a DragonSwap V3 POOL (deeper liquidity than V2).
    /// Borrows `borrowAmount` of `profitToken` from `flashPool`, runs the cycle,
    /// repays borrow + the pool's flash fee, forwards profit. `flashPool` must
    /// hold `profitToken` and not be used in the cycle.
    function executeCycleFlashV3(
        Leg[] calldata legs,
        address flashPool,
        uint256 borrowAmount,
        address profitToken,
        uint256 minProfit,
        uint256 deadline
    ) external {
        if (legs.length == 0) revert NoLegs();
        bool token0IsProfit = IDragonV3Pool(flashPool).token0() == profitToken;
        (uint256 a0, uint256 a1) =
            token0IsProfit ? (borrowAmount, uint256(0)) : (uint256(0), borrowAmount);
        bytes memory data = abi.encode(legs, profitToken, borrowAmount, minProfit, deadline, msg.sender);
        _flashing = true;
        _flashPair = flashPool;
        IDragonV3Pool(flashPool).flash(address(this), a0, a1, data); // → pancakeV3FlashCallback
        _flashing = false;
        _flashPair = address(0);
    }

    /// DragonSwap V3 flash callback (Pancake fork name). `fee0`/`fee1` are the
    /// fees owed per side; only the borrowed side is nonzero.
    function pancakeV3FlashCallback(uint256 fee0, uint256 fee1, bytes calldata data) external {
        if (!_flashing || msg.sender != _flashPair) revert UnauthorizedFlash(msg.sender);
        (
            Leg[] memory legs,
            address profitToken,
            uint256 borrow,
            uint256 minProfit,
            uint256 deadline,
            address caller
        ) = abi.decode(data, (Leg[], address, uint256, uint256, uint256, address));

        _runLegs(legs, deadline);

        uint256 repay = borrow + fee0 + fee1; // only the borrowed side's fee is nonzero
        uint256 bal = IERC20(profitToken).balanceOf(address(this));
        if (bal < repay + minProfit) revert InsufficientOut(bal, repay + minProfit);
        IERC20(profitToken).safeTransfer(msg.sender, repay); // back to the pool
        IERC20(profitToken).safeTransfer(caller, bal - repay); // profit to caller
    }

    /// Run the swap legs in sequence on the contract's running balance. Shared by
    /// the caller-funded (`executeCycle`) and flash (`pancakeCall`) paths.
    function _runLegs(Leg[] memory legs, uint256 deadline) internal {
        for (uint256 i = 0; i < legs.length; i++) {
            Leg memory leg = legs[i];

            if (leg.kind == Kind.LiquidityBook) {
                _execDragonLiquidityBookLeg(leg.router, leg.tokenIn, leg.tokenOut, leg.fee, deadline);
                continue;
            }
            if (leg.kind == Kind.Fluid) { _execFluidSwap(leg.data); continue; }
            if (leg.kind == Kind.InfinityCLAMM) { _execInfinitySwap(leg.data); continue; }
            if (leg.kind == Kind.Aave) { _execAave(leg.data); continue; }
            if (leg.kind == Kind.RocketRETH) { _execRocketReth(leg.data); continue; }
            if (leg.kind == Kind.Curve) { _execCurve(leg.data, leg.fee != 0); continue; }
            if (leg.kind == Kind.Balancer) { _execBalancer(leg.data); continue; }
            if (leg.kind == Kind.Algebra) { _execAlgebraSwap(leg.data); continue; }
            if (leg.kind == Kind.Psm3) { _execPsm3(leg.data); continue; }
            if (leg.kind == Kind.Comet) { _execComet(leg.data); continue; }
            if (leg.kind == Kind.LstMint) { _execLstMint(leg.data); continue; }
            if (leg.kind == Kind.Metric) { _execMetricSwap(leg.data); continue; }
            if (leg.kind == Kind.WrappedNative) { _execWrappedNative(leg.data); continue; }
            if (leg.kind == Kind.LstStake) { _execLstStake(leg.data); continue; }

            if (leg.kind == Kind.KlaySwap) {
                // KLAYswap: call the pool (leg.router) directly. The native-KAIA
                // side is the 0x0 sentinel; wrap/unwrap WKAIA at that boundary so
                // the running balance stays ERC20 between legs.
                if (leg.tokenIn == address(0)) {
                    uint256 amt = IERC20(wkaia).balanceOf(address(this));
                    if (amt == 0) revert LegFailed(i);
                    IWKAIA(wkaia).withdraw(amt);                 // WKAIA -> native KAIA
                    IKSLP(leg.router).exchangePos{value: amt}(address(0), amt);
                } else {
                    uint256 amt = IERC20(leg.tokenIn).balanceOf(address(this));
                    if (amt == 0) revert LegFailed(i);
                    IERC20(leg.tokenIn).forceApprove(leg.router, amt);
                    IKSLP(leg.router).exchangePos(leg.tokenIn, amt);
                }
                if (leg.tokenOut == address(0)) {
                    IWKAIA(wkaia).deposit{value: address(this).balance}(); // native KAIA -> WKAIA
                }
                continue;
            }

            uint256 amountIn = IERC20(leg.tokenIn).balanceOf(address(this));
            if (amountIn == 0) revert LegFailed(i);
            IERC20(leg.tokenIn).forceApprove(leg.router, amountIn);
            if (leg.kind == Kind.V3) {
                IV3SwapRouter(leg.router).exactInputSingle(
                    IV3SwapRouter.ExactInputSingleParams({
                        tokenIn: leg.tokenIn,
                        tokenOut: leg.tokenOut,
                        fee: leg.fee,
                        recipient: address(this),
                        deadline: deadline,
                        amountIn: amountIn,
                        amountOutMinimum: 0,
                        sqrtPriceLimitX96: 0
                    })
                );
            } else if (leg.kind == Kind.Slipstream) {
                ISlipstreamRouter(leg.router).exactInputSingle(
                    ISlipstreamRouter.ExactInputSingleParams({
                        tokenIn: leg.tokenIn,
                        tokenOut: leg.tokenOut,
                        tickSpacing: int24(uint24(leg.fee)),
                        recipient: address(this),
                        deadline: deadline,
                        amountIn: amountIn,
                        amountOutMinimum: 0,
                        sqrtPriceLimitX96: 0
                    })
                );
            } else if (leg.kind == Kind.V3Router02) {
                IV3SwapRouter02(leg.router).exactInputSingle(
                    IV3SwapRouter02.ExactInputSingleParams({
                        tokenIn: leg.tokenIn,
                        tokenOut: leg.tokenOut,
                        fee: leg.fee,
                        recipient: address(this),
                        amountIn: amountIn,
                        amountOutMinimum: 0,
                        sqrtPriceLimitX96: 0
                    })
                );
            } else if (leg.kind == Kind.Solidly) {
                // Original Solidly single-hop. `fee != 0` flags a stable pool.
                ISolidlyRouter.Route[] memory routes = new ISolidlyRouter.Route[](1);
                routes[0] = ISolidlyRouter.Route({ from: leg.tokenIn, to: leg.tokenOut, stable: leg.fee != 0 });
                ISolidlyRouter(leg.router).swapExactTokensForTokens(amountIn, 0, routes, address(this), deadline);
            } else if (leg.kind == Kind.SolidlyVelo) {
                // Velodrome/Aerodrome single-hop; factory rides in `data`.
                address factory = abi.decode(leg.data, (address));
                IVelodromeRouter.Route[] memory routes = new IVelodromeRouter.Route[](1);
                routes[0] = IVelodromeRouter.Route({ from: leg.tokenIn, to: leg.tokenOut, stable: leg.fee != 0, factory: factory });
                IVelodromeRouter(leg.router).swapExactTokensForTokens(amountIn, 0, routes, address(this), deadline);
            } else if (leg.kind == Kind.CamelotV2) {
                address[] memory path = new address[](2);
                path[0] = leg.tokenIn;
                path[1] = leg.tokenOut;
                ICamelotV2Router(leg.router).swapExactTokensForTokensSupportingFeeOnTransferTokens(
                    amountIn, 0, path, address(this), address(0), deadline);
            } else {
                address[] memory path = new address[](2);
                path[0] = leg.tokenIn;
                path[1] = leg.tokenOut;
                IUniswapV2Router(leg.router).swapExactTokensForTokens(amountIn, 0, path, address(this), deadline);
            }
        }
    }

    /// Algebra CL swap. data: (router, tokenIn, tokenOut, deployer,
    /// hasDeployer, amountIn, deadline) — ArbitrageRouter sentinel-26
    /// payload; amountIn == 0 -> dynamic full balance.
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


    /// Metric propAMM swap (Kind 19, sentinel-30 payload). data: (simpleRouter, pool,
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

    /// Curve exchange. data: (pool, tokenIn, i, j, amountIn) — the same
    /// payload as the ArbitrageRouter Curve sentinels; amountIn == 0 ->
    /// dynamic full balance. `crypto` selects uint256 vs int128 indices.
    function _execCurve(bytes memory data, bool crypto) internal {
        (address pool, address tokenIn, uint256 i, uint256 j, uint256 amountIn) =
            abi.decode(data, (address, address, uint256, uint256, uint256));
        if (amountIn == 0) {
            amountIn = IERC20(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;
        IERC20(tokenIn).forceApprove(pool, amountIn);
        if (crypto) {
            ICurveCryptoExchange(pool).exchange(i, j, amountIn, 0);
        } else {
            ICurveExchange(pool).exchange(int128(int256(i)), int128(int256(j)), amountIn, 0);
        }
    }

    /// Balancer V2 Vault swap. data: (vault, poolId, tokenIn, tokenOut,
    /// amountIn, deadline) — ArbitrageRouter sentinel payload;
    /// amountIn == 0 -> dynamic full balance.
    function _execBalancer(bytes memory data) internal {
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
            0,
            deadline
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
    /// amountIn == 0 -> full balance of tokenIn. Mirrors
    /// ArbitrageRouter._execPsm3 (sentinel 27).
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
    /// balance. Withdraw capped to the Comet balance (an over-balance
    /// withdraw would borrow). Mirrors ArbitrageRouter._execComet
    /// (sentinel 28).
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

    /// LST primary mint (mint only). data: (lst, weth, minter, tokenIn,
    /// amountIn). amountIn == 0 -> full WETH balance. Mirrors
    /// ArbitrageRouter._execLstMint (sentinel 29).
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

    /// Wrapped-native wrap/unwrap; mirrors ArbitrageRouter
    /// _execWrappedNative (sentinel-31 payload).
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

    /// LST/LRT primary stake (mint only); mirrors ArbitrageRouter
    /// _execLstStake (sentinel-32 payload, mode 0 = Mantle, 1 = Kelp).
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
        lst;
    }

    /// Recover any token stranded in the contract (e.g. leftover from a partial
    /// cycle or a non-closed route).
    function sweep(address token, address to) external onlyOwner {
        uint256 bal = IERC20(token).balanceOf(address(this));
        if (bal > 0) IERC20(token).safeTransfer(to, bal);
    }

    function transferOwnership(address newOwner) external onlyOwner {
        owner = newOwner;
    }
}
