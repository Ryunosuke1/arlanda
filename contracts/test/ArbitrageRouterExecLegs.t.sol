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
    address constant SWAP_V3_DEADLINE = address(0x000000000000000000000000000000000000000A);
    // PancakeSwap V3 (deadline-keeping exactInputSingle).
    address constant PANCAKE_V3_ROUTER = 0x1b81D678ffb9C0263b24A97847620C99d213eB14;
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant USDT = 0xdAC17F958D2ee523a2206206994597C13D831ec7;
    // PSM legs.
    address constant SWAP_LITEPSM = address(uint160(11));
    address constant SWAP_DAIUSDS = address(uint160(12));
    address constant LITEPSM = 0xf6e72Db5454dd049d0788e411b06CfAF16853042;
    address constant DAIUSDS = 0x3225737a9Bbb6473CB4a45b7244ACa2BeFdB276A;
    address constant DAI  = 0x6B175474E89094C44Da98b954EedeAC495271d0F;
    address constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address constant USDS = 0xdC035D45d973E3EC169d2276DDab16f1e407384F;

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

    function test_pancake_v3_deadline_round_trip() public {
        uint256 seed = 3e18;
        deal(WETH, address(router), seed);
        uint256 dl = block.timestamp + 3600;

        Call3[] memory calls = new Call3[](2);
        // WETH -> USDT (0.05% tier), dynamic.
        calls[0] = Call3({target: SWAP_V3_DEADLINE, data: abi.encode(PANCAKE_V3_ROUTER, WETH, USDT, uint24(500), uint256(0), dl)});
        // USDT -> WETH (0.05% tier), dynamic.
        calls[1] = Call3({target: SWAP_V3_DEADLINE, data: abi.encode(PANCAKE_V3_ROUTER, USDT, WETH, uint24(500), uint256(0), dl)});

        uint256 profit = router.multicall(calls, WETH, 0);

        assertEq(IERC20(USDT).balanceOf(address(router)), 0, "USDT fully swapped back");
        // 2x 0.05% fee + impact; allow ~1% band.
        assertGt(profit, seed * 99 / 100, "WETH round-tripped through Pancake V3 (deadline)");
        assertLe(profit, seed, "no value created");
    }

    function test_litepsm_usdc_dai_round_trip() public {
        uint256 seed = 10_000e6;
        deal(USDC, address(router), seed);

        Call3[] memory calls = new Call3[](2);
        // USDC -> DAI (sellGem), dynamic.
        calls[0] = Call3({target: SWAP_LITEPSM, data: abi.encode(LITEPSM, DAI, USDC, USDC, uint256(0))});
        // DAI -> USDC (buyGem), dynamic.
        calls[1] = Call3({target: SWAP_LITEPSM, data: abi.encode(LITEPSM, DAI, USDC, DAI, uint256(0))});

        uint256 profit = router.multicall(calls, USDC, 0);
        // 1:1, fee 0; round trip returns ~all USDC.
        assertGt(profit, seed * 9999 / 10000, "USDC round-tripped through litePSM");
        assertLe(profit, seed, "no value created");
    }

    function test_daiusds_round_trip() public {
        uint256 seed = 10_000e18;
        deal(DAI, address(router), seed);

        Call3[] memory calls = new Call3[](2);
        // DAI -> USDS, dynamic.
        calls[0] = Call3({target: SWAP_DAIUSDS, data: abi.encode(DAIUSDS, DAI, USDS, DAI, uint256(0))});
        // USDS -> DAI, dynamic.
        calls[1] = Call3({target: SWAP_DAIUSDS, data: abi.encode(DAIUSDS, DAI, USDS, USDS, uint256(0))});

        uint256 profit = router.multicall(calls, DAI, 0);
        // 1:1 converter; round trip returns exactly the seed.
        assertGe(profit, seed * 9999 / 10000, "DAI round-tripped through DaiUsds");
        assertLe(profit, seed, "no value created");
    }
}
