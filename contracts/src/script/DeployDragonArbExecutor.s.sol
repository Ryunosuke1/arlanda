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
        // WKAIA (wrapped native) for the target chain — Kairos default; override
        // via env WKAIA. Used for KLAYswap native-KAIA wrap/unwrap.
        address wkaia = vm.envOr("WKAIA", 0x043c471bEe060e00A56CcD02c0Ca286808a5A436);
        vm.startBroadcast();
        DragonArbExecutor exec = new DragonArbExecutor(wkaia);
        vm.stopBroadcast();
        console.log("DragonArbExecutor deployed at:", address(exec));
    }
}
