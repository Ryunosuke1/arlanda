// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {Test} from "forge-std/Test.sol";
import {IPoolManager} from "@uniswap/v4-core/src/interfaces/IPoolManager.sol";
import {IERC20} from "@openzeppelin/contracts/interfaces/IERC20.sol";
import {ArbitrageRouter} from "../src/ArbitrageRouter.sol";
import {DragonArbExecutor} from "../src/DragonArbExecutor.sol";
import {Call3} from "../src/interfaces/IArbitrageRouter.sol";

/// Base mainnet-fork roundtrip proof for the Metric propAMM leg:
/// ArbitrageRouter sentinel 30 and DragonArbExecutor Kind 19, both swap
/// directions through MetricOmmSimpleRouter.exactInputSingle against the
/// live Base WETH/USDC pool (token0 = WETH, token1 = USDC).
///
/// The pool's reference price is oracle-anchored; at a fork head whose
/// oracle word is stale the swaps revert (StaleWord) instead of filling
/// at a wrong price. Pin a fresh block with FORK_BLOCK if needed.
/// Run:
///   FORK_URL=https://mainnet.base.org forge test \
///     --match-contract MetricPropAmmForkTest -vv
contract MetricPropAmmForkTest is Test {
    address constant BASE_V4_PM = 0x498581fF718922c3f8e6A244956aF099B2652b2b;
    address constant WETH = 0x4200000000000000000000000000000000000006;
    address constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address constant POOL = 0xadfBb8ce464997eB3d432e7f1aDEA4c8E3b0f621;
    address constant SIMPLE_ROUTER = 0xfbE0C77E5Ac02bAd241fd430307478Eb91A8A92B;
    address constant SWAP_METRIC = address(uint160(30));

    ArbitrageRouter router;
    DragonArbExecutor dragon;

    function setUp() public {
        string memory url = vm.envOr("FORK_URL", string("https://mainnet.base.org"));
        uint256 forkBlock = vm.envOr("FORK_BLOCK", uint256(0));
        if (forkBlock == 0) {
            vm.createSelectFork(url);
        } else {
            vm.createSelectFork(url, forkBlock);
        }
        router = new ArbitrageRouter(IPoolManager(BASE_V4_PM));
        dragon = new DragonArbExecutor(WETH);
    }

    function _metricCall(address tokenIn, address tokenOut, bool zeroForOne, uint256 deadline)
        internal
        pure
        returns (Call3 memory)
    {
        // amountIn 0 = dynamic full balance (executor enc_metric payload).
        return Call3({
            target: SWAP_METRIC,
            data: abi.encode(SIMPLE_ROUTER, POOL, tokenIn, tokenOut, zeroForOne, uint256(0), deadline)
        });
    }

    function test_router_weth_usdc_weth_round_trip() public {
        uint256 seed = 0.1 ether;
        deal(WETH, address(router), seed);
        uint256 dl = block.timestamp + 3600;

        Call3[] memory calls = new Call3[](2);
        calls[0] = _metricCall(WETH, USDC, true, dl);
        calls[1] = _metricCall(USDC, WETH, false, dl);

        uint256 gasBefore = gasleft();
        uint256 profit = router.multicall(calls, WETH, 0);
        emit log_named_uint("router WETH seed (wei)", seed);
        emit log_named_uint("router WETH back (wei)", profit);
        emit log_named_uint("router roundtrip gas", gasBefore - gasleft());

        assertEq(IERC20(USDC).balanceOf(address(router)), 0, "USDC fully swapped back");
        // Spread ~1.8bps measured 2026-12-27; allow a 1% band for oracle drift.
        assertGt(profit, seed * 99 / 100, "WETH round-tripped through Metric");
        assertLe(profit, seed, "no value created");
    }

    function test_router_usdc_weth_usdc_round_trip() public {
        uint256 seed = 1_000e6;
        deal(USDC, address(router), seed);
        uint256 dl = block.timestamp + 3600;

        Call3[] memory calls = new Call3[](2);
        calls[0] = _metricCall(USDC, WETH, false, dl);
        calls[1] = _metricCall(WETH, USDC, true, dl);

        uint256 gasBefore = gasleft();
        uint256 profit = router.multicall(calls, USDC, 0);
        emit log_named_uint("router USDC seed (6dp)", seed);
        emit log_named_uint("router USDC back (6dp)", profit);
        emit log_named_uint("router roundtrip gas", gasBefore - gasleft());

        assertEq(IERC20(WETH).balanceOf(address(router)), 0, "WETH fully swapped back");
        assertGt(profit, seed * 99 / 100, "USDC round-tripped through Metric");
        assertLe(profit, seed, "no value created");
    }

    function _metricLeg(address tokenIn, address tokenOut, bool zeroForOne, uint256 deadline)
        internal
        pure
        returns (DragonArbExecutor.Leg memory)
    {
        return DragonArbExecutor.Leg({
            kind: DragonArbExecutor.Kind.Metric,
            router: SIMPLE_ROUTER,
            tokenIn: tokenIn,
            tokenOut: tokenOut,
            fee: 0,
            data: abi.encode(SIMPLE_ROUTER, POOL, tokenIn, tokenOut, zeroForOne, uint256(0), deadline)
        });
    }

    function test_dragon_weth_usdc_weth_round_trip() public {
        uint256 seed = 0.1 ether;
        deal(WETH, address(dragon), seed);
        uint256 dl = block.timestamp + 3600;

        DragonArbExecutor.Leg[] memory legs = new DragonArbExecutor.Leg[](2);
        legs[0] = _metricLeg(WETH, USDC, true, dl);
        legs[1] = _metricLeg(USDC, WETH, false, dl);

        uint256 gasBefore = gasleft();
        uint256 out = dragon.executeCyclePrefunded(legs, WETH, 0, dl);
        emit log_named_uint("dragon WETH seed (wei)", seed);
        emit log_named_uint("dragon WETH back (wei)", out);
        emit log_named_uint("dragon roundtrip gas", gasBefore - gasleft());

        assertEq(IERC20(USDC).balanceOf(address(dragon)), 0, "USDC fully swapped back");
        assertGt(out, seed * 99 / 100, "WETH round-tripped through Metric (Dragon)");
        assertLe(out, seed, "no value created");
    }

    function test_dragon_usdc_weth_usdc_round_trip() public {
        uint256 seed = 1_000e6;
        deal(USDC, address(dragon), seed);
        uint256 dl = block.timestamp + 3600;

        DragonArbExecutor.Leg[] memory legs = new DragonArbExecutor.Leg[](2);
        legs[0] = _metricLeg(USDC, WETH, false, dl);
        legs[1] = _metricLeg(WETH, USDC, true, dl);

        uint256 gasBefore = gasleft();
        uint256 out = dragon.executeCyclePrefunded(legs, USDC, 0, dl);
        emit log_named_uint("dragon USDC seed (6dp)", seed);
        emit log_named_uint("dragon USDC back (6dp)", out);
        emit log_named_uint("dragon roundtrip gas", gasBefore - gasleft());

        assertEq(IERC20(WETH).balanceOf(address(dragon)), 0, "WETH fully swapped back");
        assertGt(out, seed * 99 / 100, "USDC round-tripped through Metric (Dragon)");
        assertLe(out, seed, "no value created");
    }
}
