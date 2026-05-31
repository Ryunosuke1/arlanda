pragma solidity ^0.8.26;

import {Script} from "forge-std/Script.sol";
import {console} from "forge-std/console.sol";
import {IERC20} from "@openzeppelin/contracts/interfaces/IERC20.sol";

interface IWETHDeposit {
    function deposit() external payable;
}

/// @notice Deploys test liquidity on anvil fork.
///         forge script script/DeployTestPool.s.sol --rpc-url ... --broadcast
contract DeployTestPool is Script {
    // Uniswap V2 Factory (mainnet)
    address constant FACTORY = 0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f;

    // WETH
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;

    // Grab tokens from env
    address TOKEN0 = vm.envAddress("TOKEN0");
    address TOKEN1 = vm.envAddress("TOKEN1");
    uint256 AMOUNT0 = vm.envUint("AMOUNT0");
    uint256 AMOUNT1 = vm.envUint("AMOUNT1");

    function setUp() external {}

    function run() external {
        // 1. Compute pair address
        address pair = address(uint160(uint256(
            keccak256(abi.encodePacked(
                hex"ff",
                FACTORY,
                keccak256(abi.encodePacked(TOKEN0, TOKEN1)),
                hex"96e8ac4277198ff8b6f785478aa9a39f403cb768dd02cbee326c3e7da18b1f1f" // V2 init code hash
            ))
        )));

        vm.startBroadcast();

        // 2. Mint test tokens if needed (for non-WETH token)
        if (TOKEN0 != WETH) {
            // Use the token's mint function if available, or just use balance from fork
            (bool ok,) = TOKEN0.call(abi.encodeWithSignature("mint(address,uint256)", msg.sender, AMOUNT0));
            if (!ok) {
                // Token doesn't have public mint — use existing balance from fork
                console.log("TOKEN0: no public mint, using fork balance");
            }
        }
        if (TOKEN1 != WETH) {
            (bool ok,) = TOKEN1.call(abi.encodeWithSignature("mint(address,uint256)", msg.sender, AMOUNT1));
            if (!ok) {
                console.log("TOKEN1: no public mint, using fork balance");
            }
        }

        // 3. Deposit ETH to get WETH if needed
        if (TOKEN0 == WETH) {
            IWETHDeposit(WETH).deposit{value: AMOUNT0}();
        }
        if (TOKEN1 == WETH) {
            IWETHDeposit(WETH).deposit{value: AMOUNT1}();
        }

        // 4. Transfer tokens to pair
        IERC20(TOKEN0).transfer(pair, AMOUNT0);
        IERC20(TOKEN1).transfer(pair, AMOUNT1);

        // 5. Call pair.mint() to create LP tokens (adds liquidity)
        (bool ok,) = pair.call(abi.encodeWithSignature("mint(address)", msg.sender));
        require(ok, "mint failed");

        console.log("Pair address:", pair);
        console.log("Added liquidity:", AMOUNT0, AMOUNT1);

        vm.stopBroadcast();
    }
}
