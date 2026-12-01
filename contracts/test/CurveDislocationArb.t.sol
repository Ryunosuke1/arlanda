// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {Test} from "forge-std/Test.sol";
import {IPoolManager} from "@uniswap/v4-core/src/interfaces/IPoolManager.sol";
import {IERC20} from "@openzeppelin/contracts/interfaces/IERC20.sol";
import {ArbitrageRouter} from "../src/ArbitrageRouter.sol";
import {Call3} from "../src/interfaces/IArbitrageRouter.sol";

interface ICurveCryptoExchange {
    function exchange(uint256 i, uint256 j, uint256 dx, uint256 min_dy) external returns (uint256);
}

/// Mainnet-fork end-to-end: MANUFACTURE a Curve price dislocation, then prove the
/// router captures the cross-venue arb (Uniswap V3 -> Curve) for a WETH profit.
///
/// We dump a large amount of WETH into the Curve TricryptoUSDC pool, which makes
/// WETH cheap *there* (USDC buys more WETH on Curve than on Uniswap). The arb is
/// then: WETH --Uniswap(market)--> USDC --Curve(cheap WETH)--> more WETH.
contract CurveDislocationArbForkTest is Test {
    address constant V4_PM       = 0x000000000004444c5dc75cB358380D2e3dE08A90;
    address constant WETH        = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant USDC        = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address constant UNI_V3_ROUTER = 0x68b3465833fb72A70ecDF485E0e4C7bD8665Fc45; // SwapRouter02
    // Curve TricryptoUSDC: coins [USDC(0), WBTC(1), WETH(2)].
    address constant CURVE = 0x7F86Bf177Dd4F3494b841a37e810A34dD56c829B;

    address constant SWAP_V3            = address(uint160(3));   // dynamic Uniswap V3
    address constant SWAP_CURVE_CRYPTO  = address(uint160(14));  // Curve crypto exchange

    ArbitrageRouter router;

    function setUp() public {
        string memory url = vm.envOr(
            "FORK_URL",
            string("https://eth-mainnet.g.alchemy.com/v2/scuUU20T7Pi3WXSfgvkrZp1DpdoY1dW5")
        );
        vm.createSelectFork(url);
        router = new ArbitrageRouter(IPoolManager(V4_PM));
    }

    /// Dump `dist` WETH into the Curve pool to drive WETH cheap there.
    function _distortCurve(uint256 dist) internal {
        deal(WETH, address(this), dist);
        IERC20(WETH).approve(CURVE, dist);
        ICurveCryptoExchange(CURVE).exchange(2, 0, dist, 0); // WETH(2) -> USDC(0)
    }

    function test_curve_dislocation_creates_profitable_arb() public {
        uint256 arbIn = 5e18;

        // Baseline (no dislocation): the WETH->USDC->WETH round trip should LOSE
        // to fees/impact, i.e. a pristine market has no free arb.
        uint256 snap = vm.snapshot();
        deal(WETH, address(router), arbIn);
        uint256 basis = _runArb(arbIn);
        assertLt(basis, arbIn, "pristine market: round trip is not profitable");
        vm.revertTo(snap);

        // Now MANUFACTURE the dislocation, then run the same arb.
        _distortCurve(2000e18);
        deal(WETH, address(router), arbIn);
        uint256 profit = _runArb(arbIn);

        emit log_named_decimal_uint("WETH in ", arbIn, 18);
        emit log_named_decimal_uint("WETH out", profit, 18);
        assertGt(profit, arbIn, "Curve dislocation makes the cross-venue arb profitable");
        assertEq(IERC20(USDC).balanceOf(address(router)), 0, "USDC fully consumed");
    }

    function _runArb(uint256 /*arbIn*/) internal returns (uint256 profit) {
        uint256 dl = block.timestamp + 3600;
        Call3[] memory calls = new Call3[](2);
        // WETH -> USDC on Uniswap V3 (market), dynamic (full balance).
        calls[0] = Call3({target: SWAP_V3, data: abi.encode(UNI_V3_ROUTER, WETH, USDC, uint24(500), dl)});
        // USDC -> WETH on Curve (cheap WETH after the dump), dynamic. i=0(USDC) j=2(WETH).
        calls[1] = Call3({target: SWAP_CURVE_CRYPTO, data: abi.encode(CURVE, USDC, uint256(0), uint256(2), uint256(0))});
        profit = router.multicall(calls, WETH, 0);
    }
}
