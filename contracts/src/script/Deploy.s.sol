pragma solidity ^0.8.26;

import {Script} from "forge-std/Script.sol";
import {console} from "forge-std/console.sol";
import {IPoolManager} from "@uniswap/v4-core/src/interfaces/IPoolManager.sol";
import {ArbitrageRouter} from "../ArbitrageRouter.sol";

/// @notice forge script script/Deploy.s.sol --rpc-url ... --broadcast
contract DeployScript is Script {
    function run() external {
        // PoolManager on the forked chain
        address poolManager = vm.envAddress("POOL_MANAGER");
        vm.startBroadcast();
        ArbitrageRouter router = new ArbitrageRouter(IPoolManager(poolManager));
        vm.stopBroadcast();
        console.log("ARBITRAGE_ROUTER:", address(router));
    }
}
