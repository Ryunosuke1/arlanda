#!/usr/bin/env bash
set -e
RPC="${RPC_URL:-http://localhost:8545}"
FROM=0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
WHALE=0x55FE002aefF02F77364de339a1292923A15844B8

USDC=0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48
WETH=0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2
DAI=0x6B175474E89094C44Da98b954EedeAC495271d0F

WETH_USDC=0xB4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc
WETH_DAI=0xA478c2975Ab1Ea89e8196811F51A7B7Ade33eB11

# 1. Get USDC from whale
cast rpc anvil_impersonateAccount $WHALE --rpc-url $RPC > /dev/null
cast send --unlocked --from $WHALE $USDC "transfer(address,uint256)" $FROM 5000000000000 --rpc-url $RPC > /dev/null
cast rpc anvil_stopImpersonatingAccount $WHALE --rpc-url $RPC > /dev/null

# 2. Deposit WETH
cast send --unlocked --from $FROM $WETH "deposit()" --value 0.5ether --rpc-url $RPC > /dev/null

# 3. Transfer to WETH/USDC pair (all USDC = 5M, 0.1 WETH = ~$200)
#    This distorts the price to ~$50/USDC which is way off, creating arbitrage
cast send --unlocked --from $FROM $USDC "transfer(address,uint256)" $WETH_USDC 5000000000000 --rpc-url $RPC > /dev/null
cast send --unlocked --from $FROM $WETH "transfer(address,uint256)" $WETH_USDC 100000000000000000 --rpc-url $RPC > /dev/null

# Mint LP tokens
cast send --unlocked --from $FROM $WETH_USDC "mint(address)" $FROM --rpc-url $RPC > /dev/null

echo "=== After distortion ==="
cast call $WETH_USDC "getReserves()(uint112,uint112,uint32)" --rpc-url $RPC
cast call $WETH_DAI "getReserves()(uint112,uint112,uint32)" --rpc-url $RPC

echo ""
echo "=== Running bot ==="
ARBITRAGE_ROUTER=0x3AC08aeA91B7377c91f9Ade0D522DB93A50940c9 \
RPC_URL=$RPC \
cargo run --bin arlanda 2>&1 | grep -E "Cycle|eth_call|estimated|TRANSFER|profit|found|failed" | head -10
