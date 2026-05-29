// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {SafeERC20} from "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";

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
contract DragonArbExecutor {
    using SafeERC20 for IERC20;

    enum Kind { V2, V3, KlaySwap }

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
    }

    address public owner;
    /// Wrapped native (WKAIA), for KLAYswap native-KAIA wrap/unwrap boundaries.
    address public immutable wkaia;

    error NotOwner(address caller);
    error NoLegs();
    error InsufficientOut(uint256 got, uint256 min);
    error LegFailed(uint256 index);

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

        for (uint256 i = 0; i < legs.length; i++) {
            Leg calldata leg = legs[i];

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
            } else {
                address[] memory path = new address[](2);
                path[0] = leg.tokenIn;
                path[1] = leg.tokenOut;
                IUniswapV2Router(leg.router).swapExactTokensForTokens(amountIn, 0, path, address(this), deadline);
            }
        }

        out = IERC20(profitToken).balanceOf(address(this));
        if (out < minOut) revert InsufficientOut(out, minOut);
        IERC20(profitToken).safeTransfer(msg.sender, out);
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
