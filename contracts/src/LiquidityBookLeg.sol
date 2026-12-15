// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

/// @title  LiquidityBookLeg — Liquidity Book (LFJ V2.1/V2.2, Merchant Moe)
///         execution leg for ArbitrageRouter / DragonArbExecutor.
/// @notice PROPOSAL FILE (2026-12-15): neither deployed router has an LB
///         branch yet. Integration steps:
///         1. ArbitrageRouter: `contract ArbitrageRouter is ...,
///            LiquidityBookLeg`, add sentinel
///            `address constant SWAP_LIQUIDITY_BOOK = address(uint160(19));`
///            (sentinel 19 is the final assignment: 1..18 taken, Fluid 20,
///            Infinity 21, Aave 22, Rocket 23 — keep in sync with
///            src/executor.rs `swap_liquidity_book_sentinel`) and dispatch
///            in `unlockCallback`:
///            `else if (calls[i].target == SWAP_LIQUIDITY_BOOK) {
///                 _execLiquidityBookSwap(calls[i].data);
///             }`
///            NOTE: the V4-flash ArbitrageRouter only runs where a Uniswap
///            V4 PoolManager exists — of the wired LB chains that is
///            Arbitrum only (Avalanche/BSC/Mantle have none).
///         2. DragonArbExecutor (V4-independent; the only executor that can
///            run LB legs on Avalanche/BSC/Mantle once deployed there):
///            append `LiquidityBook` to `enum Kind` (value 4; append-only
///            so existing kind tags keep their meaning), inherit
///            LiquidityBookLeg, and add a `_runLegs` branch:
///            `else if (leg.kind == Kind.LiquidityBook) {
///                 _execDragonLiquidityBookLeg(
///                     leg.router, leg.tokenIn, leg.tokenOut, leg.fee, deadline);
///             }`
///            where `leg.router` is the LBRouter and `leg.fee` packs
///            `binStep | (version << 16)` (binStep is uint16, version is
///            the LBRouter Version enum: V2_1 = 2, V2_2 = 3). The Rust
///            side of this packing is `cycle_to_legs` in src/bin_submit.rs.
///         Rust encoding counterpart: `enc_liquidity_book` in
///         src/executor.rs — sentinel 19, data =
///         (lbRouter, pair, tokenIn, tokenOut, binStep, version, amountIn,
///         deadline), amountIn == 0 → swap the full current balance.
///
/// @dev LBRouter ABI verified against lfj-gg/joe-v2 `ILBRouter.sol`
///      (Version { V1, V2, V2_1, V2_2 }; Path { uint256[] pairBinSteps;
///      Version[] versions; IERC20[] tokenPath; }). Merchant Moe's router
///      is the V2.2 codebase with the V2.1 factory unset
///      (getFactoryV2_1() == 0, getFactory() == Moe factory), so Moe legs
///      pass version = 3 — verified on-chain 2026-12-15 by eth_call
///      simulation (version=3 resolves the pair and reaches transferFrom;
///      version=2 reverts in the zero-address factory lookup). Pair
///      lookup inside the router is
///      order-insensitive (factory sorts tokenA/tokenB), so tokenPath is
///      simply [tokenIn, tokenOut] in either direction.
///
/// @dev Partial-fill guard: an LB swap whose input exceeds the bins'
///      liquidity does NOT revert — the unspent remainder stays in the
///      pair (donated). Every other router leg uses amountOutMin = 0 and
///      consumes the full input, so an LB leg first clamps amountIn via
///      the pair's `getSwapOut` (amountInLeft) and swaps only the
///      consumable part; the clamped remainder stays in this contract
///      for the cycle's settle/profit accounting.

/// LBRouter (LFJ V2.1/V2.2, Merchant Moe) — single-hop exact-in swap.
interface ILBRouter {
    enum Version {
        V1,
        V2,
        V2_1,
        V2_2
    }
    struct Path {
        uint256[] pairBinSteps;
        Version[] versions;
        address[] tokenPath;
    }
    function swapExactTokensForTokens(
        uint256 amountIn,
        uint256 amountOutMin,
        Path calldata path,
        address to,
        uint256 deadline
    ) external returns (uint256 amountOut);
    /// V2.2 router: the V2.2 factory. V2.1 / Merchant Moe router: their
    /// (only) LB factory.
    function getFactory() external view returns (address);
    /// V2.2-codebase routers only: the V2.1 factory they can also route
    /// to (zero on Merchant Moe). Absent (reverts) on the V2.1 router.
    function getFactoryV2_1() external view returns (address);
}

/// LBFactory pair lookup (order-insensitive in tokenA/tokenB).
interface ILBFactory {
    struct LBPairInformation {
        uint16 binStep;
        address LBPair;
        bool createdByOwner;
        bool ignoredForRouting;
    }
    function getLBPairInformation(address tokenA, address tokenB, uint256 binStep)
        external
        view
        returns (LBPairInformation memory);
}

/// LBPair views used by the partial-fill clamp.
interface ILBPair {
    function getTokenX() external view returns (address);
    function getTokenY() external view returns (address);
    function getSwapOut(uint128 amountIn, bool swapForY)
        external
        view
        returns (uint128 amountInLeft, uint128 amountOut, uint128 fee);
}

interface IERC20Lb {
    function balanceOf(address account) external view returns (uint256);
    function allowance(address owner, address spender) external view returns (uint256);
    function approve(address spender, uint256 amount) external returns (bool);
}

abstract contract LiquidityBookLeg {
    error LbTokenNotInPair(address tokenIn, address pair);
    error LbPairNotFound(address tokenIn, address tokenOut, uint256 binStep);

    /// ArbitrageRouter sentinel-19 leg.
    /// data: (lbRouter, pair, tokenIn, tokenOut, binStep, version, amountIn, deadline)
    ///   amountIn == 0 → swap the full current balanceOf(tokenIn) (dynamic).
    function _execLiquidityBookSwap(bytes memory data) internal {
        (
            address lbRouter,
            address pair,
            address tokenIn,
            address tokenOut,
            uint256 binStep,
            uint256 version,
            uint256 amountIn,
            uint256 deadline
        ) = abi.decode(data, (address, address, address, address, uint256, uint256, uint256, uint256));
        _swapLiquidityBook(lbRouter, pair, tokenIn, tokenOut, binStep, uint8(version), amountIn, deadline);
    }

    /// DragonArbExecutor Kind.LiquidityBook leg. The Dragon `Leg` struct
    /// has no pair field, so the pair is resolved through the LBRouter's
    /// factory (needed for the partial-fill clamp). Swaps the full
    /// current balance, like every other Dragon leg.
    /// `packedFee` = binStep | (version << 16).
    function _execDragonLiquidityBookLeg(
        address lbRouter,
        address tokenIn,
        address tokenOut,
        uint24 packedFee,
        uint256 deadline
    ) internal {
        uint256 binStep = uint256(packedFee) & 0xffff;
        uint8 version = uint8(uint256(packedFee) >> 16);
        address pair = _resolveLbPair(lbRouter, tokenIn, tokenOut, binStep, version);
        _swapLiquidityBook(lbRouter, pair, tokenIn, tokenOut, binStep, version, 0, deadline);
    }

    function _swapLiquidityBook(
        address lbRouter,
        address pair,
        address tokenIn,
        address tokenOut,
        uint256 binStep,
        uint8 version,
        uint256 amountIn,
        uint256 deadline
    ) internal {
        if (amountIn == 0) {
            amountIn = IERC20Lb(tokenIn).balanceOf(address(this));
        }
        if (amountIn == 0) return;

        // Direction + pair sanity: tokenIn must be one side of the pair.
        bool swapForY;
        if (tokenIn == ILBPair(pair).getTokenX()) {
            swapForY = true;
        } else if (tokenIn == ILBPair(pair).getTokenY()) {
            swapForY = false;
        } else {
            revert LbTokenNotInPair(tokenIn, pair);
        }

        // Partial-fill clamp (see header): swap only what the bins can
        // consume; the rest would otherwise be stranded in the pair.
        if (amountIn > type(uint128).max) amountIn = type(uint128).max;
        (uint128 amountInLeft,,) = ILBPair(pair).getSwapOut(uint128(amountIn), swapForY);
        if (amountInLeft > 0) {
            amountIn -= amountInLeft;
            if (amountIn == 0) return;
        }

        _forceApproveLb(tokenIn, lbRouter, amountIn);

        uint256[] memory pairBinSteps = new uint256[](1);
        pairBinSteps[0] = binStep;
        ILBRouter.Version[] memory versions = new ILBRouter.Version[](1);
        versions[0] = ILBRouter.Version(version);
        address[] memory tokenPath = new address[](2);
        tokenPath[0] = tokenIn;
        tokenPath[1] = tokenOut;

        ILBRouter(lbRouter).swapExactTokensForTokens(
            amountIn,
            0, // amountOutMin: profit gated at cycle level, like other legs
            ILBRouter.Path({pairBinSteps: pairBinSteps, versions: versions, tokenPath: tokenPath}),
            address(this),
            deadline
        );
    }

    /// Resolve the LBPair for (tokenIn, tokenOut, binStep) via the factory
    /// matching `version`: V2_2 → router.getFactory(); V2_1 →
    /// router.getFactoryV2_1() on a V2.2 router, falling back to
    /// getFactory() on V2.1/Merchant Moe routers (which have no
    /// getFactoryV2_1).
    function _resolveLbPair(
        address lbRouter,
        address tokenIn,
        address tokenOut,
        uint256 binStep,
        uint8 version
    ) internal view returns (address pair) {
        address factory;
        if (version == uint8(ILBRouter.Version.V2_1)) {
            try ILBRouter(lbRouter).getFactoryV2_1() returns (address f) {
                factory = f;
            } catch {
                factory = ILBRouter(lbRouter).getFactory();
            }
            // A V2.2 router on a chain without V2.1 pairs may return 0.
            if (factory == address(0)) factory = ILBRouter(lbRouter).getFactory();
        } else {
            factory = ILBRouter(lbRouter).getFactory();
        }
        pair = ILBFactory(factory).getLBPairInformation(tokenIn, tokenOut, binStep).LBPair;
        if (pair == address(0)) revert LbPairNotFound(tokenIn, tokenOut, binStep);
    }

    /// SafeERC20.forceApprove equivalent, kept import-free so this file
    /// drops into either executor without new dependencies (both already
    /// vendor OpenZeppelin; swapping in `forceApprove` is equivalent).
    function _forceApproveLb(address token, address spender, uint256 amount) internal {
        if (IERC20Lb(token).allowance(address(this), spender) < amount) {
            // USDT-style tokens revert on non-zero -> non-zero approve.
            try IERC20Lb(token).approve(spender, 0) {} catch {}
            require(IERC20Lb(token).approve(spender, amount), "LB approve failed");
        }
    }
}
