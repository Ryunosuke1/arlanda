// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

/// @title ZksyncFlashArb — no-principal cross-DEX arbitrage executor for ZKsync Era.
///
/// ZKsync Era is non-V4 (and revm can't simulate its zkEVM), so — per the project's
/// "separate standalone .sol executor for non-V4 chains" rule — this is its own
/// contract, NOT the V4 flash-accounting ArbitrageRouter.
///
/// Funding is a single Aave V3 `flashLoanSimple` (deployed on ZKsync Era), so the
/// operator needs ZERO principal — only gas. The borrowed asset is routed through a
/// chain of UniV2-fork pools (Koi / SpaceFi / gemswap — `swap()` + `getReserves()`),
/// the cycle must return to the borrowed asset, and the flash loan + premium is
/// repaid from the proceeds. Everything is atomic: if the cycle doesn't clear the
/// debt + `minProfit`, the whole tx reverts and only gas is lost (fail-closed — safe
/// against stale reserves and honeypot/taxed tokens).
///
/// Off-chain detector → on-chain execution: the engine's loop-solver finds the cycle
/// and the optimal input; the caller passes them to `run(...)`. Per-hop `feeBps` is
/// supplied by the caller (the pool's real fee); `amountOut` is computed in-contract
/// from LIVE reserves, so the execution prices itself off the true block state.
contract ZksyncFlashArb {
    address public owner;
    address public immutable aavePool;

    /// One swap leg: `tokenIn` -> `tokenOut` on UniV2-fork `pair` charging `feeBps`
    /// (e.g. 30 = 0.30%). `amountIn` is the running balance; `amountOut` is derived
    /// from the pair's live reserves at execution time.
    struct Hop {
        address pair;
        address tokenIn;
        address tokenOut;
        uint16 feeBps;
    }

    error NotOwner();
    error NotPool();
    error BadInitiator();
    error HopChain();
    error CycleNotClosed();
    error NotProfitable();

    modifier onlyOwner() {
        if (msg.sender != owner) revert NotOwner();
        _;
    }

    constructor(address _aavePool) {
        owner = msg.sender;
        aavePool = _aavePool;
    }

    /// Operator entrypoint: flash-borrow `flashAmount` of `flashAsset`, run `hops`
    /// (must start AND end in `flashAsset`), repay flash + premium, keep the rest.
    /// Reverts unless net proceeds clear the debt by at least `minProfit`.
    function run(
        address flashAsset,
        uint256 flashAmount,
        Hop[] calldata hops,
        uint256 minProfit
    ) external onlyOwner {
        bytes memory params = abi.encode(hops, minProfit);
        IAavePool(aavePool).flashLoanSimple(address(this), flashAsset, flashAmount, params, 0);
    }

    /// Aave V3 flash-loan callback. Runs the cycle and leaves `amount + premium`
    /// approved for the pool to pull. Only the pool may call; only a loan this
    /// contract initiated is honored.
    function executeOperation(
        address asset,
        uint256 amount,
        uint256 premium,
        address initiator,
        bytes calldata params
    ) external returns (bool) {
        if (msg.sender != aavePool) revert NotPool();
        if (initiator != address(this)) revert BadInitiator();

        (Hop[] memory hops, uint256 minProfit) = abi.decode(params, (Hop[], uint256));

        uint256 bal = amount;
        address tok = asset;
        for (uint256 i = 0; i < hops.length; i++) {
            Hop memory h = hops[i];
            if (h.tokenIn != tok) revert HopChain();
            bal = _swapV2(h.pair, h.tokenIn, h.tokenOut, bal, h.feeBps);
            tok = h.tokenOut;
        }
        if (tok != asset) revert CycleNotClosed();

        uint256 owed = amount + premium;
        if (bal < owed + minProfit) revert NotProfitable();

        IERC20(asset).approve(aavePool, owed);
        return true;
    }

    /// Constant-product swap through a UniV2-fork pair, sized off live reserves.
    function _swapV2(
        address pair,
        address tokenIn,
        address /*tokenOut*/,
        uint256 amountIn,
        uint16 feeBps
    ) internal returns (uint256 amountOut) {
        (uint112 r0, uint112 r1, ) = IV2Pair(pair).getReserves();
        address t0 = IV2Pair(pair).token0();
        bool inIsToken0 = tokenIn == t0;
        (uint256 rIn, uint256 rOut) = inIsToken0 ? (uint256(r0), uint256(r1)) : (uint256(r1), uint256(r0));

        uint256 amountInWithFee = amountIn * (10000 - feeBps);
        amountOut = (amountInWithFee * rOut) / (rIn * 10000 + amountInWithFee);

        IERC20(tokenIn).transfer(pair, amountIn);
        (uint256 a0Out, uint256 a1Out) = inIsToken0 ? (uint256(0), amountOut) : (amountOut, uint256(0));
        IV2Pair(pair).swap(a0Out, a1Out, address(this), "");
    }

    /// Sweep profit (or any stranded token) to the owner.
    function withdraw(address token, uint256 amount) external onlyOwner {
        IERC20(token).transfer(owner, amount);
    }

    function setOwner(address newOwner) external onlyOwner {
        owner = newOwner;
    }
}

interface IERC20 {
    function transfer(address to, uint256 amount) external returns (bool);
    function approve(address spender, uint256 amount) external returns (bool);
    function balanceOf(address account) external view returns (uint256);
}

interface IV2Pair {
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
    function token0() external view returns (address);
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 ts);
}

interface IAavePool {
    function flashLoanSimple(
        address receiverAddress,
        address asset,
        uint256 amount,
        bytes calldata params,
        uint16 referralCode
    ) external;
}
