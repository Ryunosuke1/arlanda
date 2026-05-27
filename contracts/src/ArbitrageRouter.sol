pragma solidity ^0.8.26;

import {IPoolManager} from "@uniswap/v4-core/src/interfaces/IPoolManager.sol";
import {IUnlockCallback} from "@uniswap/v4-core/src/interfaces/callback/IUnlockCallback.sol";
import {Currency} from "@uniswap/v4-core/src/types/Currency.sol";
import {BalanceDelta} from "@uniswap/v4-core/src/types/BalanceDelta.sol";
import {PoolKey} from "@uniswap/v4-core/src/types/PoolKey.sol";
import {IERC20} from "@openzeppelin/contracts/interfaces/IERC20.sol";
import {SafeERC20} from "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import {Call3, IArbitrageRouter} from "./interfaces/IArbitrageRouter.sol";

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
