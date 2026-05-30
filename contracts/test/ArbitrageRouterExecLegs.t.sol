// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {Test} from "forge-std/Test.sol";
import {IPoolManager} from "@uniswap/v4-core/src/interfaces/IPoolManager.sol";
import {IERC20} from "@openzeppelin/contracts/interfaces/IERC20.sol";
import {ArbitrageRouter} from "../src/ArbitrageRouter.sol";
import {Call3} from "../src/interfaces/IArbitrageRouter.sol";

/// Mainnet-fork tests for the deterministic execution legs added to the router:
/// SWAP_ERC4626 (deposit/redeem) and SWAP_WRAP (wstETH wrap/unwrap). Each does a
/// round trip through the router inside the V4 unlock and asserts the leg moved
/// tokens (round trips are ~lossless, so ending balance ≈ seed). Run:
///   forge test --match-contract ExecLegs --fork-url <mainnet>
contract ArbitrageRouterExecLegsForkTest is Test {
    address constant V4_PM   = 0x000000000004444c5dc75cB358380D2e3dE08A90;
    // ERC-4626: Curve scrvUSD over crvUSD.
    address constant CRVUSD  = 0xf939E0A03FB07F59A73314E73794Be0E57ac1b4E;
    address constant SCRVUSD = 0x0655977FEb2f289A4aB78af67BAB0d17aAb84367;
    // Wrap: Lido wstETH over stETH.
    address constant WSTETH  = 0x7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0;
    address constant STETH   = 0xae7ab96520DE3A18E5e111B5EaAb095312D7fE84;

    address constant SWAP_ERC4626 = address(0x0000000000000000000000000000000000000008);
    address constant SWAP_WRAP    = address(0x0000000000000000000000000000000000000009);

    ArbitrageRouter router;

    function setUp() public {
        string memory url = vm.envOr(
            "FORK_URL",
            string("https://eth-mainnet.g.alchemy.com/v2/scuUU20T7Pi3WXSfgvkrZp1DpdoY1dW5")
        );
        vm.createSelectFork(url);
        router = new ArbitrageRouter(IPoolManager(V4_PM));
    }

    function test_erc4626_deposit_redeem_round_trip() public {
        uint256 seed = 5000e18;
        deal(CRVUSD, address(router), seed);

        Call3[] memory calls = new Call3[](2);
        // deposit crvUSD -> scrvUSD (tokenIn == asset), dynamic amount (0).
        calls[0] = Call3({target: SWAP_ERC4626, data: abi.encode(SCRVUSD, CRVUSD, CRVUSD, uint256(0))});
        // redeem scrvUSD -> crvUSD (tokenIn == vault), dynamic.
        calls[1] = Call3({target: SWAP_ERC4626, data: abi.encode(SCRVUSD, CRVUSD, SCRVUSD, uint256(0))});

        uint256 profit = router.multicall(calls, CRVUSD, 0);

        assertEq(IERC20(SCRVUSD).balanceOf(address(router)), 0, "all shares redeemed");
        // 4626 round trip is lossless to <=1 wei; allow a tiny rounding band.
        assertGt(profit, seed * 999 / 1000, "crvUSD round-tripped through the vault");
        assertLe(profit, seed, "no value created");
    }

    function test_wrap_unwrap_round_trip() public {
        uint256 seed = 5e18;
        deal(WSTETH, address(router), seed);

        Call3[] memory calls = new Call3[](2);
        // unwrap wstETH -> stETH (tokenIn == wrapper), dynamic.
        calls[0] = Call3({target: SWAP_WRAP, data: abi.encode(WSTETH, STETH, WSTETH, uint256(0))});
        // wrap stETH -> wstETH (tokenIn == underlying), dynamic.
        calls[1] = Call3({target: SWAP_WRAP, data: abi.encode(WSTETH, STETH, STETH, uint256(0))});

        uint256 profit = router.multicall(calls, WSTETH, 0);

        // stETH is rebasing (1-2 wei rounding on transfer/wrap); allow a small band.
        assertGt(profit, seed * 999 / 1000, "wstETH round-tripped through wrap/unwrap");
        assertLe(profit, seed, "no value created");
    }
}
