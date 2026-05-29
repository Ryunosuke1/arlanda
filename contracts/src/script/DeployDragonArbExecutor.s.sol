// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {Script} from "forge-std/Script.sol";
import {console} from "forge-std/console.sol";
import {DragonArbExecutor} from "../DragonArbExecutor.sol";

/// @notice Deploys the V4-independent V2/V3 cycle executor for Kaia/DragonSwap.
///   Kairos testnet:
///     forge script script/DeployDragonArbExecutor.s.sol \
///       --rpc-url https://public-en-kairos.node.kaia.io \
///       --private-key $KAIROS_PK --broadcast
contract DeployDragonArbExecutor is Script {
    function run() external {
        vm.startBroadcast();
        DragonArbExecutor exec = new DragonArbExecutor();
        vm.stopBroadcast();
        console.log("DragonArbExecutor deployed at:", address(exec));
    }
}
