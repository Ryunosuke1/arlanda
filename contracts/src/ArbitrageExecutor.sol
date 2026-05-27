// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

// Import IFlashLoanRecipient — its receiveFlashLoan uses the interface's own IERC20.
// We DO NOT import IERC20 from anywhere else to avoid type clashes.
import {IFlashLoanRecipient} from "@balancer-labs/v2-interfaces/contracts/vault/IFlashLoanRecipient.sol";
import {IERC20} from "@balancer-labs/v2-interfaces/contracts/solidity-utils/openzeppelin/IERC20.sol";
import {IVault} from "@balancer-labs/v2-interfaces/contracts/vault/IVault.sol";

// For SafeERC20 we work directly with addresses.
import {SafeERC20} from "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import {IERC20 as OzIerc20} from "@openzeppelin/contracts/interfaces/IERC20.sol";

contract ArbitrageExecutor is IFlashLoanRecipient {
    using SafeERC20 for OzIerc20;

    address private immutable owner;
    IVault private immutable vault;

    address constant TAKE = address(0x0000000000000000000000000000000000000001);

    struct Call3 {
        address target;
        bytes data;
    }

    error CallFailed(uint256 index, address target, bytes reason);
    error InsufficientProfit(uint256 profit, uint256 min);

    constructor(address _vault) {
        owner = msg.sender;
        vault = IVault(_vault);
    }

    function multicall(
        Call3[] calldata calls,
        address profitToken,
        uint256 minProfit
    ) external payable returns (uint256 profit) {
        // Build flash loan request from first TAKE sentinel.
        IERC20[] memory flashTokens = new IERC20[](1);
        uint256[] memory amounts = new uint256[](1);

        for (uint256 i = 0; i < calls.length; i++) {
            if (calls[i].target == TAKE) {
                (address tokenAddr, uint256 amount) =
                    abi.decode(calls[i].data, (address, uint256));
                flashTokens[0] = IERC20(tokenAddr);
                amounts[0] = amount;
                break;
            }
        }
        require(address(flashTokens[0]) != address(0), "no TAKE call found");

        uint256 balanceBefore = OzIerc20(profitToken).balanceOf(address(this));
        bytes memory userData = abi.encode(calls, profitToken);
        vault.flashLoan(IFlashLoanRecipient(address(this)), flashTokens, amounts, userData);
        uint256 balanceAfter = OzIerc20(profitToken).balanceOf(address(this));
        profit = balanceAfter - balanceBefore;
        if (profit < minProfit) revert InsufficientProfit(profit, minProfit);
    }

    /// @inheritdoc IFlashLoanRecipient
    function receiveFlashLoan(
        IERC20[] memory tokens,
        uint256[] memory amounts,
        uint256[] memory feeAmounts,
        bytes memory userData
    ) external override {
        require(msg.sender == address(vault), "only vault");

        (Call3[] memory calls, address profitToken) =
            abi.decode(userData, (Call3[], address));

        // Execute swap calls (skip TAKE sentinels — flash loan already provided tokens).
        for (uint256 i = 0; i < calls.length; i++) {
            if (calls[i].target == TAKE) continue;
            (bool success, bytes memory ret) = calls[i].target.call(calls[i].data);
            if (!success) revert CallFailed(i, calls[i].target, ret);
        }

        // Approve vault to pull repayment.
        for (uint256 i = 0; i < tokens.length; i++) {
            uint256 totalOwed = amounts[i] + feeAmounts[i];
            OzIerc20(address(tokens[i])).safeIncreaseAllowance(address(vault), totalOwed);
        }
    }

    // --- Owner helpers ---

    modifier onlyOwner() {
        require(msg.sender == owner, "only owner");
        _;
    }

    function sweep(address token) external onlyOwner {
        uint256 amount = OzIerc20(token).balanceOf(address(this));
        if (amount > 0) OzIerc20(token).safeTransfer(owner, amount);
    }

    function sweepETH() external onlyOwner {
        uint256 amount = address(this).balance;
        if (amount > 0) payable(owner).transfer(amount);
    }

    receive() external payable {}
}
