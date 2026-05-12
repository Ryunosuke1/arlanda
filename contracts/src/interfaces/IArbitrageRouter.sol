pragma solidity ^0.8.26;

struct Call3 {
    address target;
    bytes data;
}

interface IArbitrageRouter {
    function multicall(
        Call3[] calldata calls,
        address profitToken,
        uint256 minProfit
    ) external payable returns (uint256 profit);
}
