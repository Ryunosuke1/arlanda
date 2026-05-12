#!/usr/bin/env bash
set -e
RPC="${RPC_URL:-http://localhost:8545}"
FROM="0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266"

V2_FACTORY=0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f
WETH=0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2
USDC=0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48
DAI=0x6B175474E89094C44Da98b954EedeAC495271d0F

echo "=== Step 1: Get current reserves of WETH/USDC pair ==="
WETH_USDC=$(cast call $V2_FACTORY "getPair(address,address)(address)" $WETH $USDC --rpc-url $RPC)
echo "WETH/USDC pair: $WETH_USDC"
cast call $WETH_USDC "getReserves()(uint112,uint112,uint32)" --rpc-url $RPC 2>&1 || echo "  (low/no liquidity)"

echo ""
echo "=== Step 2: Get current reserves of WETH/DAI pair ==="
WETH_DAI=$(cast call $V2_FACTORY "getPair(address,address)(address)" $WETH $DAI --rpc-url $RPC)
echo "WETH/DAI pair: $WETH_DAI"
cast call $WETH_DAI "getReserves()(uint112,uint112,uint32)" --rpc-url $RPC 2>&1 || echo "  (low/no liquidity)"

echo ""
echo "=== To add liquidity: ==="
echo "# Deposit WETH"
echo "cast send $WETH \"deposit()\" --value 100ether --rpc-url $RPC --unlocked --from $FROM"
echo ""
echo "# Approve pair to spend tokens"
echo "cast send $WETH \"approve(address,uint256)\" $WETH_USDC 100ether --rpc-url $RPC --unlocked --from $FROM"
echo "cast send $USDC \"approve(address,uint256)\" $WETH_USDC 200000e6 --rpc-url $RPC --unlocked --from $FROM"
echo ""
echo "# Add liquidity via pair.mint"
echo "cast send $WETH \"transfer(address,uint256)\" $WETH_USDC 100ether --rpc-url $RPC --unlocked --from $FROM"
echo "cast send $USDC \"transfer(address,uint256)\" $WETH_USDC 200000e6 --rpc-url $RPC --unlocked --from $FROM"
echo "cast send $WETH_USDC \"mint(address)\" $FROM --rpc-url $RPC --unlocked --from $FROM"
