// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import "@balancer-labs/v2-interfaces/contracts/vault/IFlashLoanRecipient.sol";
import "@balancer-labs/v2-interfaces/contracts/vault/IVault.sol";
import "hardhat/console.sol";

contract ArbitrageExecutor is IFlashLoanRecipient {

    address private immutable owner;
    IVault private immutable vault;

    // Struct to hold the arbitrary calls
    struct Call {
        address target;
        bytes data;
    }

    event FlashLoanExecuted(address indexed loanToken, uint256 loanAmount, uint256 profit);
    event ArbitrageAttempted(address indexed loanToken, uint256 loanAmount, uint256 profit);
    event ArbitrageFailed(address indexed loanToken, uint256 loanAmount, string reason);

    constructor(address _vault) {
        owner = msg.sender;
        vault = IVault(_vault);
    }

    /**
     * @notice The entry point for executing a flash loan with arbitrary calls.
     * @param tokens The address of the token to borrow.
     * @param amounts The amount of the token to borrow.
     * @param calls The array of calls to execute with the borrowed funds.
     */
    function executeFlashLoan(
        IERC20[] memory tokens,
        uint256[] memory amounts,
        Call[] calldata calls
    ) external {

        // Encode the calls array to pass it as userData
        bytes memory userData = abi.encode(calls);

        vault.flashLoan(IFlashLoanRecipient(address(this)), tokens, amounts, userData);
    }

    /**
     * @notice The callback function executed by the Balancer Vault.
     */
    function receiveFlashLoan(
        IERC20[] memory tokens,
        uint256[] memory amounts,
        uint256[] memory feeAmounts,
        bytes memory userData
    ) external override {
        require(msg.sender == address(vault), "Only Balancer Vault can call this function");

        // Decode the calls from userData
        Call[] memory calls = abi.decode(userData, (Call[]));

        // Execute all the calls
        for (uint i = 0; i < calls.length; i++) {
            (bool success, ) = calls[i].target.call(calls[i].data);
            require(success, "Arbitrage call failed");
        }

        for (uint i = 0; i < tokens.length; i++) {
            uint256 totalOwed = amounts[i] + feeAmounts[i];
            require(tokens[i].balanceOf(address(this)) >= totalOwed, "Insufficient funds to repay flash loan");
            tokens[i].transfer(address(vault), totalOwed);
            tokens[i].transfer(owner, tokens[i].balanceOf(address(this)) - totalOwed);
        }
    }

    // --- Owner Functions ---

    modifier onlyOwner() {
        require(msg.sender == owner, "Only owner can call this function");
        _;
    }

    function withdrawTokens(address tokenAddress) external onlyOwner {
        IERC20 token = IERC20(tokenAddress);
        uint256 balance = token.balanceOf(address(this));
        if (balance > 0) {
            token.transfer(owner, balance);
        }
    }

    function withdrawEther() external onlyOwner {
        uint256 balance = address(this).balance;
        if (balance > 0) {
            payable(owner).transfer(balance);
        }
    }
    
    receive() external payable {}
}