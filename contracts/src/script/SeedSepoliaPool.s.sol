// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {Script} from "forge-std/Script.sol";
import {console} from "forge-std/console.sol";
import {IPoolManager} from "@uniswap/v4-core/src/interfaces/IPoolManager.sol";
import {IHooks} from "@uniswap/v4-core/src/interfaces/IHooks.sol";
import {Currency} from "@uniswap/v4-core/src/types/Currency.sol";
import {PoolKey} from "@uniswap/v4-core/src/types/PoolKey.sol";
import {Call3} from "../interfaces/IArbitrageRouter.sol";
import {ArbitrageRouter} from "../ArbitrageRouter.sol";
import {IERC20} from "@openzeppelin/contracts/interfaces/IERC20.sol";

interface IWETH9 {
    function deposit() external payable;
}

/// @notice Pushes the existing Sepolia WETH/USDC V4 pool off market.
/// @dev Uses testnet ETH only. The pool key is verified in pools/uniswap_v4.rs.
contract SeedSepoliaPool is Script {
    address private constant WETH = 0xfff9976782d46cc05630d1f6ebab18b2324d6b14;
    address private constant USDC = 0x1c7d4b196cb0c7b01d743fbc6116a902379c7238;
    address private constant HOOK = 0xde28c71c1275e8e4a0bf14025e9746cfa0fcd0c0;
    address private constant POOL_MANAGER = 0xE03A1074c86CFeDd5C142C4F04F1a1536e203543;
    uint24 private constant FEE = 3000;
    int24 private constant TICK_SPACING = 120;
    uint256 private constant DEFAULT_DISTORTION = 0.01 ether;

    function run() external {
        require(block.chainid == 11155111, "Sepolia only");
        address router = vm.envAddress("ARBITRAGE_ROUTER");
        uint256 amount = vm.envOr("DISTORT_WETH_AMOUNT", DEFAULT_DISTORTION);
        require(amount > 0 && amount <= uint256(type(int256).max), "invalid distortion amount");

        PoolKey memory key = PoolKey({
            currency0: Currency.wrap(USDC),
            currency1: Currency.wrap(WETH),
            fee: FEE,
            tickSpacing: TICK_SPACING,
            hooks: IHooks(HOOK)
        });
        IPoolManager.SwapParams memory params = IPoolManager.SwapParams({
            zeroForOne: false,
            amountSpecified: -int256(amount),
            sqrtPriceLimitX96: type(uint160).max - 1
        });
        Call3[] memory calls = new Call3[](1);
        calls[0] = Call3({
            target: POOL_MANAGER,
            data: abi.encode(key, params, bytes(""))
        });

        vm.startBroadcast();
        IWETH9(WETH).deposit{value: amount}();
        require(IERC20(WETH).transfer(router, amount), "WETH transfer failed");
        uint256 usdcOut = ArbitrageRouter(payable(router)).multicall(calls, USDC, 0);
        vm.stopBroadcast();

        require(usdcOut > 0, "pool swap returned no USDC");
        console.log("SEPOLIA_DISTORTION_WETH:", amount);
        console.log("SEPOLIA_DISTORTION_USDC_OUT:", usdcOut);
        console.log("SEPOLIA_V4_POOL=0x1e4b619a38116e30191161fe61a7674468769f475b5cecba691e083d3a855861");
    }
}
