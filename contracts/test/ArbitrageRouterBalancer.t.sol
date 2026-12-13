// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {Test} from "forge-std/Test.sol";
import {IPoolManager} from "@uniswap/v4-core/src/interfaces/IPoolManager.sol";
import {IERC20} from "@openzeppelin/contracts/interfaces/IERC20.sol";
import {ArbitrageRouter} from "../src/ArbitrageRouter.sol";
import {Call3} from "../src/interfaces/IArbitrageRouter.sol";

/// Mainnet-fork test for the SWAP_BALANCER leg. Deploys the router, deals it
/// WETH, and round-trips WETH->WBTC->WETH through the real Balancer V2 Vault via
/// two SWAP_BALANCER calls. Proves the new contract path approves the Vault and
/// executes Vault.swap against live Balancer liquidity (the round trip loses
/// fees + price impact, so it ends with slightly less WETH — which is the point:
/// the swaps ran). Run: forge test --match-contract Balancer --fork-url <mainnet>
contract ArbitrageRouterBalancerForkTest is Test {
    address constant WETH  = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant WBTC  = 0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599;
    address constant VAULT = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address constant V4_PM = 0x000000000004444c5dc75cB358380D2e3dE08A90;
    // Balancer V2 WBTC/WETH 50/50 weighted pool.
    bytes32 constant WBTC_WETH_POOL = 0xa6f548df93de924d73be7d25dc02554c6bd66db500020000000000000000000e;
    // SWAP_BALANCER sentinel (address(6)).
    address constant SWAP_BALANCER = address(0x0000000000000000000000000000000000000006);

    ArbitrageRouter router;

    function setUp() public {
        // Fork mainnet (FORK_URL overrides the default endpoint).
        string memory url = vm.envOr(
            "FORK_URL",
            string("https://eth-mainnet.g.alchemy.com/v2/scuUU20T7Pi3WXSfgvkrZp1DpdoY1dW5")
        );
        vm.createSelectFork(url);
        router = new ArbitrageRouter(IPoolManager(V4_PM));
    }

    function _balancerCall(address tokenIn, address tokenOut) internal view returns (Call3 memory) {
        // amountIn == 0 → dynamic: swap the full current balanceOf(tokenIn).
        bytes memory data = abi.encode(VAULT, WBTC_WETH_POOL, tokenIn, tokenOut, uint256(0), block.timestamp + 3600);
        return Call3({target: SWAP_BALANCER, data: data});
    }

    function test_balancer_round_trip_executes() public {
        uint256 seed = 5 ether;
        deal(WETH, address(router), seed);
        assertEq(IERC20(WETH).balanceOf(address(router)), seed, "seed WETH");

        Call3[] memory calls = new Call3[](2);
        calls[0] = _balancerCall(WETH, WBTC); // WETH -> WBTC via Balancer
        calls[1] = _balancerCall(WBTC, WETH); // WBTC -> WETH via Balancer

        uint256 profit = router.multicall(calls, WETH, 0);

        // The two Balancer swaps executed: WBTC fully consumed, WETH returned
        // (less fees + price impact). A revert here would mean the leg is broken.
        assertEq(IERC20(WBTC).balanceOf(address(router)), 0, "WBTC fully swapped back");
        assertGt(profit, 4 ether, "round-trip returned WETH (swaps ran)");
        assertLt(profit, seed, "round-trip lost fees/impact (sanity)");
    }
}
