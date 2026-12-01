// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {Test} from "forge-std/Test.sol";
import {IPoolManager} from "@uniswap/v4-core/src/interfaces/IPoolManager.sol";
import {IERC20} from "@openzeppelin/contracts/interfaces/IERC20.sol";
import {ArbitrageRouter} from "../src/ArbitrageRouter.sol";
import {Call3} from "../src/interfaces/IArbitrageRouter.sol";

interface IUniV2Router {
    function swapExactTokensForTokens(uint256 amountIn, uint256 amountOutMin, address[] calldata path, address to, uint256 deadline)
        external returns (uint256[] memory);
}

interface IBalVault {
    enum SwapKind { GIVEN_IN, GIVEN_OUT }
    struct SingleSwap { bytes32 poolId; SwapKind kind; address assetIn; address assetOut; uint256 amount; bytes userData; }
    struct FundManagement { address sender; bool fromInternalBalance; address recipient; bool toInternalBalance; }
    function swap(SingleSwap calldata s, FundManagement calldata f, uint256 limit, uint256 deadline) external returns (uint256);
}

/// Mainnet-fork proof that the router captures a MANUFACTURED price dislocation
/// across DEX families, same pattern as CurveDislocationArb: a pristine market
/// has no free arb (round trip loses fees), but after we deliberately skew one
/// venue the cross-venue cycle (Uniswap V3 <-> venue) becomes profitable and the
/// router banks it. Generalizes "does the engine work through DEX X" to V2/Sushi
/// and Balancer V2.
abstract contract DislocationBase is Test {
    address constant V4_PM = 0x000000000004444c5dc75cB358380D2e3dE08A90;
    address constant WETH  = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant USDC  = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address constant WBTC  = 0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599;
    address constant UNI_V3_ROUTER = 0x68b3465833fb72A70ecDF485E0e4C7bD8665Fc45;

    address constant SWAP_V2       = address(uint160(2));
    address constant SWAP_V3       = address(uint160(3));
    address constant SWAP_BALANCER = address(uint160(6));

    ArbitrageRouter router;

    function setUp() public {
        string memory url = vm.envOr(
            "FORK_URL",
            string("https://eth-mainnet.g.alchemy.com/v2/scuUU20T7Pi3WXSfgvkrZp1DpdoY1dW5")
        );
        vm.createSelectFork(url);
        router = new ArbitrageRouter(IPoolManager(V4_PM));
    }

    function _v3(address tokenIn, address tokenOut, uint24 fee) internal view returns (Call3 memory) {
        return Call3({target: SWAP_V3, data: abi.encode(UNI_V3_ROUTER, tokenIn, tokenOut, fee, block.timestamp + 3600)});
    }
}

/// SushiSwap V2 (UniswapV2 fork): skew the Sushi WETH/USDC pair so WETH is cheap
/// there, then arb WETH --UniV3--> USDC --Sushi--> WETH.
contract SushiDislocationArbForkTest is DislocationBase {
    address constant SUSHI_ROUTER = 0xd9e1cE17f2641f24aE83637ab66a2cca9C378B9F;

    function _runArb(uint24 uniFee) internal returns (uint256) {
        Call3[] memory calls = new Call3[](2);
        calls[0] = _v3(WETH, USDC, uniFee);                                                         // WETH -> USDC (UniV3, market)
        calls[1] = Call3({target: SWAP_V2, data: abi.encode(SUSHI_ROUTER, USDC, WETH, block.timestamp + 3600)}); // USDC -> WETH (Sushi)
        return router.multicall(calls, WETH, 0);
    }

    function test_sushi_dislocation_creates_profitable_arb() public {
        uint256 arbIn = 3e18;

        uint256 snap = vm.snapshot();
        deal(WETH, address(router), arbIn);
        assertLt(_runArb(500), arbIn, "pristine market: round trip is not profitable");
        vm.revertTo(snap);

        // Manufacture: dump WETH -> USDC on Sushi, driving WETH cheap there.
        uint256 dist = 150e18;
        deal(WETH, address(this), dist);
        IERC20(WETH).approve(SUSHI_ROUTER, dist);
        address[] memory path = new address[](2);
        path[0] = WETH; path[1] = USDC;
        IUniV2Router(SUSHI_ROUTER).swapExactTokensForTokens(dist, 0, path, address(this), block.timestamp + 3600);

        deal(WETH, address(router), arbIn);
        uint256 profit = _runArb(500);
        emit log_named_decimal_uint("Sushi: WETH in ", arbIn, 18);
        emit log_named_decimal_uint("Sushi: WETH out", profit, 18);
        assertGt(profit, arbIn, "Sushi dislocation makes Uniswap<->Sushi arb profitable");
        assertEq(IERC20(USDC).balanceOf(address(router)), 0, "USDC fully consumed");
    }
}

/// Balancer V2 weighted pool: skew the WBTC/WETH 50/50 pool so WETH is cheap
/// there, then arb WETH --UniV3--> WBTC --Balancer--> WETH.
contract BalancerDislocationArbForkTest is DislocationBase {
    address constant VAULT = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    bytes32 constant WBTC_WETH_POOL = 0xa6f548df93de924d73be7d25dc02554c6bd66db500020000000000000000000e;

    function _runArb(uint24 uniFee) internal returns (uint256) {
        Call3[] memory calls = new Call3[](2);
        calls[0] = _v3(WETH, WBTC, uniFee);                                                                              // WETH -> WBTC (UniV3, market)
        calls[1] = Call3({target: SWAP_BALANCER, data: abi.encode(VAULT, WBTC_WETH_POOL, WBTC, WETH, uint256(0), block.timestamp + 3600)}); // WBTC -> WETH (Balancer)
        return router.multicall(calls, WETH, 0);
    }

    function test_balancer_dislocation_creates_profitable_arb() public {
        uint256 arbIn = 3e18;

        uint256 snap = vm.snapshot();
        deal(WETH, address(router), arbIn);
        assertLt(_runArb(3000), arbIn, "pristine market: round trip is not profitable");
        vm.revertTo(snap);

        // Manufacture: dump WETH -> WBTC on Balancer, driving WETH cheap there.
        // Capped under the weighted pool's 30% MAX_IN_RATIO (pool holds ~400 WETH).
        uint256 dist = 100e18;
        deal(WETH, address(this), dist);
        IERC20(WETH).approve(VAULT, dist);
        IBalVault(VAULT).swap(
            IBalVault.SingleSwap({poolId: WBTC_WETH_POOL, kind: IBalVault.SwapKind.GIVEN_IN, assetIn: WETH, assetOut: WBTC, amount: dist, userData: ""}),
            IBalVault.FundManagement({sender: address(this), fromInternalBalance: false, recipient: address(this), toInternalBalance: false}),
            0, block.timestamp + 3600
        );

        deal(WETH, address(router), arbIn);
        uint256 profit = _runArb(3000);
        emit log_named_decimal_uint("Balancer: WETH in ", arbIn, 18);
        emit log_named_decimal_uint("Balancer: WETH out", profit, 18);
        assertGt(profit, arbIn, "Balancer dislocation makes Uniswap<->Balancer arb profitable");
        assertEq(IERC20(WBTC).balanceOf(address(router)), 0, "WBTC fully consumed");
    }
}
