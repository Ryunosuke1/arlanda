// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

/// @title FlashLiquidator — no-principal flash-loan LIQUIDATION executor (Aave-family).
///
/// Mirrors `ZksyncFlashArb` (Aave V3 `flashLoanSimple` + UniV2 `_swapV2` + fail-closed),
/// but instead of a cross-DEX arbitrage cycle the borrowed asset is used to LIQUIDATE an
/// undercollateralized borrower on an Aave-V3-family lending pool (Aave V3 / Spark).
///
/// Funding is a single Aave V3 `flashLoanSimple`, so the operator needs ZERO principal —
/// only gas. Flow:
///   owner.run(...)
///     -> flashLoanSimple(debtAsset, debtToCover) from the Aave V3 flash pool
///       -> executeOperation:
///            lendingPool.liquidationCall(collateralAsset, debtAsset, user, debtToCover, false)
///              (repays `debtToCover` of the borrower's debt, seizes collateral + bonus)
///            _swapV2(collateralAsset -> debtAsset) on a UniV2-fork pair (priced off live
///              reserves, exactly like ZksyncFlashArb)
///            approve flash pool to pull `amount + premium`
///       -> keep profit
///
/// Everything is atomic and fail-closed: if the seized-collateral swap doesn't clear the
/// flash debt + premium + `minProfit`, the WHOLE tx reverts and only gas is lost (safe
/// against stale prices, stale reserves, and honeypot/taxed collateral).
///
/// Off-chain detector → on-chain execution: the engine finds the liquidatable position
/// (HF < 1), the optimal `debtToCover`, the collateral asset, and the deepest UniV2-fork
/// pool to dump the seized collateral; the caller passes them to `run(...)`. The swap's
/// `amountOut` is computed in-contract from LIVE reserves, so execution prices itself off
/// the true block state.
///
/// Single-protocol (Aave-family) by design. A Morpho Blue / Compound V3 (Comet) variant
/// would only differ in the liquidation call ABI + collateral-receipt mechanics — add a
/// `Protocol` enum + a branch in `_liquidate`, keeping the flash/swap/fail-closed spine.
contract FlashLiquidator {
    address public owner;
    /// The Aave V3 pool used as the FLASH-LOAN source (constructor arg).
    address public immutable aavePool;

    /// One liquidation job. `lendingPool` is the Aave-V3-family pool that holds the
    /// borrower's position (may differ from the flash source — e.g. flash from Aave,
    /// liquidate on Spark). `swapPair`/`swapFeeBps` describe the UniV2-fork pool used to
    /// turn the seized `collateralAsset` back into `debtAsset`.
    struct Liquidation {
        address lendingPool; // Aave-V3-family pool with liquidationCall(...)
        address collateralAsset; // seized collateral underlying
        address debtAsset; // == flash asset; repaid to the borrower's position
        address user; // borrower being liquidated
        uint256 debtToCover; // amount of debt to repay (== flash amount)
        address swapPair; // UniV2-fork pair: collateralAsset <-> debtAsset
        uint16 swapFeeBps; // pair fee, e.g. 30 = 0.30%
    }

    error NotOwner();
    error NotPool();
    error BadInitiator();
    error WrongFlashAsset();
    error NoCollateralSeized();
    error NotProfitable();

    modifier onlyOwner() {
        if (msg.sender != owner) revert NotOwner();
        _;
    }

    constructor(address _aavePool) {
        owner = msg.sender;
        aavePool = _aavePool;
    }

    /// Operator entrypoint: flash-borrow `job.debtToCover` of `job.debtAsset`, liquidate
    /// `job.user`, swap the seized `job.collateralAsset` back to `job.debtAsset`, repay
    /// flash + premium, keep the rest. Reverts unless net proceeds clear the debt by at
    /// least `minProfit`.
    function run(Liquidation calldata job, uint256 minProfit) external onlyOwner {
        bytes memory params = abi.encode(job, minProfit);
        IAavePool(aavePool).flashLoanSimple(address(this), job.debtAsset, job.debtToCover, params, 0);
    }

    /// Aave V3 flash-loan callback. Runs the liquidation + swap and leaves
    /// `amount + premium` approved for the flash pool to pull. Only the flash pool may
    /// call; only a loan this contract initiated is honored.
    function executeOperation(
        address asset,
        uint256 amount,
        uint256 premium,
        address initiator,
        bytes calldata params
    ) external returns (bool) {
        if (msg.sender != aavePool) revert NotPool();
        if (initiator != address(this)) revert BadInitiator();

        (Liquidation memory job, uint256 minProfit) = abi.decode(params, (Liquidation, uint256));
        if (asset != job.debtAsset) revert WrongFlashAsset();

        // 1) Repay the borrower's debt and seize collateral (+ liquidation bonus).
        uint256 seized = _liquidate(job, amount);
        if (seized == 0) revert NoCollateralSeized();

        // 2) Swap the seized collateral back into the flash (debt) asset off live reserves.
        uint256 proceeds = _swapV2(job.swapPair, job.collateralAsset, seized, job.swapFeeBps);

        // 3) Fail-closed profitability gate.
        uint256 owed = amount + premium;
        if (proceeds < owed + minProfit) revert NotProfitable();

        // 4) Leave the flash debt for the pool to pull.
        IERC20(asset).approve(aavePool, owed);
        return true;
    }

    /// Aave-V3-family liquidation. Approves the lending pool to pull `debtToCover` of the
    /// debt asset, calls `liquidationCall` (receiveAToken=false → underlying collateral is
    /// transferred here), and returns the collateral actually received (measured by
    /// balance delta, so partial liquidations / rounding are handled honestly).
    function _liquidate(Liquidation memory job, uint256 debtToCover) internal returns (uint256 seized) {
        IERC20(job.debtAsset).approve(job.lendingPool, debtToCover);
        uint256 collBefore = IERC20(job.collateralAsset).balanceOf(address(this));
        ILendingPool(job.lendingPool).liquidationCall(
            job.collateralAsset, job.debtAsset, job.user, debtToCover, false
        );
        uint256 collAfter = IERC20(job.collateralAsset).balanceOf(address(this));
        seized = collAfter - collBefore;
    }

    /// Constant-product swap through a UniV2-fork pair, sized off live reserves. Identical
    /// math to ZksyncFlashArb's `_swapV2` (a one-wei-too-high `amountOut` fails the pair's
    /// K-invariant), so execution prices itself off the true block state.
    function _swapV2(
        address pair,
        address tokenIn,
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

/// Aave-V3-family lending pool (Aave V3 / Spark share this signature).
interface ILendingPool {
    function liquidationCall(
        address collateralAsset,
        address debtAsset,
        address user,
        uint256 debtToCover,
        bool receiveAToken
    ) external;
}
