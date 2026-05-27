#!/usr/bin/env bash
set -e

cd "$(dirname "$0")/.."

ANVIL_PORT="${ANVIL_PORT:-8545}"
RPC_URL="http://localhost:$ANVIL_PORT"
FORK_URL="${FORK_URL:-https://eth-mainnet.g.alchemy.com/v2/scuUU20T7Pi3WXSfgvkrZp1DpdoY1dW5}"
POOL_MANAGER="${POOL_MANAGER:-0x000000000004444c5dc75cB358380D2e3dE08A90}"

# 1. Start anvil fork in background
echo "Starting anvil fork on port $ANVIL_PORT..."
anvil --fork-url "$FORK_URL" --port "$ANVIL_PORT" --block-time 12 &
ANVIL_PID=$!

# 2. Wait for anvil to be ready
for i in $(seq 1 30); do
  if curl -sf -X POST "$RPC_URL" -H "Content-Type: application/json" \
    -d '{"jsonrpc":"2.0","method":"eth_blockNumber","params":[],"id":1}' > /dev/null 2>&1; then
    break
  fi
  sleep 1
done

# 3. Deploy ArbitrageRouter
echo "Deploying ArbitrageRouter..."
ARB_BYTECODE=$(jq -r '.bytecode.object' contracts/out/ArbitrageRouter.sol/ArbitrageRouter.json)
DEPLOY_OUTPUT=$(cast send \
  --rpc-url "$RPC_URL" \
  --unlocked \
  --from 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266 \
  --create "$ARB_BYTECODE" \
  "constructor(address)" \
  "$POOL_MANAGER" 2>&1)

ARB_ADDR=$(echo "$DEPLOY_OUTPUT" | grep 'contractAddress' | awk '{print $2}')

echo ""
echo "========================================"
echo "  anvil:  $RPC_URL"
echo "  router: $ARB_ADDR"
echo "========================================"
echo ""
echo "export ARBITRAGE_ROUTER=$ARB_ADDR"
echo "export RPC_URL=$RPC_URL"
echo ""
echo "Press Ctrl+C to stop anvil"

wait $ANVIL_PID
