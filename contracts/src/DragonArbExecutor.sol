// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {SafeERC20} from "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";

/// Uniswap/Pancake V3 SwapRouter02 — `exactInputSingle` has NO `deadline` in the
/// params struct. DragonSwap V3 (PancakeV3 fork) uses this interface.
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

    enum Kind { V2, V3 }

    struct Leg {
        Kind kind;
        address router;
        address tokenIn;
        address tokenOut;
        uint24 fee; // V3 only; ignored for V2
    }

    address public owner;

    error NotOwner(address caller);
    error NoLegs();
    error InsufficientOut(uint256 got, uint256 min);
    error LegFailed(uint256 index);

    modifier onlyOwner() {
        if (msg.sender != owner) revert NotOwner(msg.sender);
        _;
    }

    constructor() {
        owner = msg.sender;
    }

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
        IERC20(legs[0].tokenIn).safeTransferFrom(msg.sender, address(this), startAmount);

        for (uint256 i = 0; i < legs.length; i++) {
            Leg calldata leg = legs[i];
            uint256 amountIn = IERC20(leg.tokenIn).balanceOf(address(this));
            if (amountIn == 0) revert LegFailed(i);
            IERC20(leg.tokenIn).forceApprove(leg.router, amountIn);
            if (leg.kind == Kind.V3) {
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
