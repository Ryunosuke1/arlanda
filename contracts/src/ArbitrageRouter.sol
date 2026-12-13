pragma solidity ^0.8.26;

import {IPoolManager} from "@uniswap/v4-core/src/interfaces/IPoolManager.sol";
import {IUnlockCallback} from "@uniswap/v4-core/src/interfaces/callback/IUnlockCallback.sol";
import {Currency} from "@uniswap/v4-core/src/types/Currency.sol";
import {BalanceDelta} from "@uniswap/v4-core/src/types/BalanceDelta.sol";
import {PoolKey} from "@uniswap/v4-core/src/types/PoolKey.sol";
import {IERC20} from "@openzeppelin/contracts/interfaces/IERC20.sol";
import {SafeERC20} from "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import {Call3, IArbitrageRouter} from "./interfaces/IArbitrageRouter.sol";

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

interface ILiquidityBookPair {
    function getTokenX() external view returns (address);
    function getTokenY() external view returns (address);
    function swap(bool swapForY, address to) external returns (bytes32 amountsOut);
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
contract ArbitrageRouter is IArbitrageRouter, IUnlockCallback {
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
    /// Sentinel: Liquidity Book pair swap. `data` = (pair, tokenIn, tokenOut,
    /// amountIn); amountIn == 0 spends the full current tokenIn balance.
    address constant SWAP_LIQUIDITY_BOOK = address(uint160(19));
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
                poolManager.sync(c);
                IERC20(token).safeTransfer(address(poolManager), owed);
                poolManager.settle();
            }
            delete _settleAmounts[c];
        }
        delete _settleKeys;

        // 3. Extract & return profit ----------------------------------------

        uint256 profitBalance = IERC20(profitToken).balanceOf(address(this));
        if (profitBalance > 0) {
            IERC20(profitToken).safeTransfer(refundTo, profitBalance);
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

    function _execLiquidityBookSwap(bytes memory data) internal {
        (address pair, address tokenIn, address tokenOut, uint256 amountIn) =
            abi.decode(data, (address, address, address, uint256));
        if (amountIn == 0) amountIn = IERC20(tokenIn).balanceOf(address(this));
        if (amountIn == 0) return;

        ILiquidityBookPair lbPair = ILiquidityBookPair(pair);
        bool swapForY;
        if (tokenIn == lbPair.getTokenX() && tokenOut == lbPair.getTokenY()) {
            swapForY = true;
        } else if (tokenIn != lbPair.getTokenY() || tokenOut != lbPair.getTokenX()) {
            revert("invalid Liquidity Book pair tokens");
        }

        IERC20(tokenIn).safeTransfer(pair, amountIn);
        lbPair.swap(swapForY, address(this));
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
