// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import {Script} from "forge-std/Script.sol";
import {console} from "forge-std/console.sol";
import {ERC20} from "@openzeppelin/contracts/token/ERC20/ERC20.sol";
import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";

/// Minimal test ERC20 (mints full supply to deployer).
contract TestToken is ERC20 {
    constructor(string memory n, string memory s, uint256 supply) ERC20(n, s) {
        _mint(msg.sender, supply);
    }
}

interface IWKAIA {
    function deposit() external payable;
    function approve(address, uint256) external returns (bool);
    function balanceOf(address) external view returns (uint256);
}

interface IV2Router {
    function factory() external view returns (address);
    function addLiquidity(
        address tokenA, address tokenB,
        uint256 amountADesired, uint256 amountBDesired,
        uint256 amountAMin, uint256 amountBMin,
        address to, uint256 deadline
    ) external returns (uint256 amountA, uint256 amountB, uint256 liquidity);
}

interface IV2Factory {
    function getPair(address, address) external view returns (address);
}

/// @notice Builds a controlled triangular arbitrage on DragonSwap V2 (Kairos):
///   WKAIA -> TKA -> TKB -> WKAIA, with pair3 priced so the loop is profitable.
///   forge script src/script/DeployKairosArbScenario.s.sol:DeployKairosArbScenario \
///     --rpc-url https://public-en-kairos.node.kaia.io --private-key $PK --broadcast
contract DeployKairosArbScenario is Script {
    address constant WKAIA  = 0x043c471bEe060e00A56CcD02c0Ca286808a5A436;
    address constant ROUTER = 0x8203cBc504CE43c3Cad07Be0e057f25B1d4DB578; // DragonSwap V2 Router

    function run() external {
        uint256 e18 = 1e18;
        vm.startBroadcast();

        // 1. Deploy two test tokens (1e24 supply each to deployer).
        TestToken tka = new TestToken("ArlandaTestA", "TKA", 1_000_000 * e18);
        TestToken tkb = new TestToken("ArlandaTestB", "TKB", 1_000_000 * e18);

        // 2. Wrap 45 KAIA -> WKAIA for liquidity (need 20 + 24 = 44).
        IWKAIA(WKAIA).deposit{value: 45 * e18}();

        // 3. Approve router for all three tokens.
        IWKAIA(WKAIA).approve(ROUTER, type(uint256).max);
        tka.approve(ROUTER, type(uint256).max);
        tkb.approve(ROUTER, type(uint256).max);

        uint256 dl = block.timestamp + 3600;

        // 4. Add liquidity creating a profitable loop:
        //    P1 WKAIA/TKA = 20/20   (1 WKAIA ~ 1 TKA)
        //    P2 TKA/TKB   = 20/20   (1 TKA   ~ 1 TKB)
        //    P3 TKB/WKAIA = 20/24   (1 TKB   ~ 1.2 WKAIA)  <-- distortion
        //    Loop WKAIA->TKA->TKB->WKAIA ~ x1.2 gross, strongly +ve net of 0.3% legs.
        IV2Router(ROUTER).addLiquidity(WKAIA, address(tka), 20 * e18, 20 * e18, 0, 0, msg.sender, dl);
        IV2Router(ROUTER).addLiquidity(address(tka), address(tkb), 20 * e18, 20 * e18, 0, 0, msg.sender, dl);
        IV2Router(ROUTER).addLiquidity(address(tkb), WKAIA, 20 * e18, 24 * e18, 0, 0, msg.sender, dl);

        vm.stopBroadcast();

        address fac = IV2Router(ROUTER).factory();
        console.log("WKAIA:", WKAIA);
        console.log("TKA:  ", address(tka));
        console.log("TKB:  ", address(tkb));
        console.log("P1 WKAIA/TKA:", IV2Factory(fac).getPair(WKAIA, address(tka)));
        console.log("P2 TKA/TKB:  ", IV2Factory(fac).getPair(address(tka), address(tkb)));
        console.log("P3 TKB/WKAIA:", IV2Factory(fac).getPair(address(tkb), WKAIA));
    }
}
