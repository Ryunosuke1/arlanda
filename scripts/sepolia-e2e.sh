#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
: "${RPC_URL:?Set RPC_URL to an Ethereum Sepolia HTTP RPC endpoint}"
: "${PRIVATE_KEY:?Set PRIVATE_KEY to a funded Sepolia-only key}"

if ! command -v forge >/dev/null || ! command -v cast >/dev/null; then
  echo "Foundry (forge and cast) is required." >&2
  exit 1
fi

chain_id="$(cast chain-id --rpc-url "$RPC_URL")"
if [[ "$chain_id" != "11155111" ]]; then
  echo "Refusing to run: RPC_URL reports chain id $chain_id, not Sepolia (11155111)." >&2
  exit 1
fi

POOL_MANAGER=0xE03A1074c86CFeDd5C142C4F04F1a1536e203543 # Sepolia PoolManager (mainnet 0x0000...4444 has no code on Sepolia)
export CHAIN=sepolia
export RPC_URL
unset RPC_URLS

echo "Deploying ArbitrageRouter to Sepolia..."
deploy_output="$(
  cd "$ROOT/contracts"
  POOL_MANAGER="$POOL_MANAGER" forge script src/script/Deploy.s.sol:DeployScript \
    --rpc-url "$RPC_URL" --private-key "$PRIVATE_KEY" --broadcast -vvvv
)"
printf '%s\n' "$deploy_output"
router="$(printf '%s\n' "$deploy_output" | sed -nE 's/.*ARBITRAGE_ROUTER: (0x[[:xdigit:]]{40}).*/\1/p' | tail -n 1)"
if [[ -z "$router" ]]; then
  echo "Could not read the deployed router address from Foundry output." >&2
  exit 1
fi
export ARBITRAGE_ROUTER="$router"
echo "Seeding the Sepolia V4 pool with a testnet-only WETH trade..."
(
  cd "$ROOT/contracts"
  ARBITRAGE_ROUTER="$ARBITRAGE_ROUTER" forge script \
    src/script/SeedSepoliaPool.s.sol:SeedSepoliaPool \
    --rpc-url "$RPC_URL" --private-key "$PRIVATE_KEY" --broadcast -vvvv
)

echo "Running solver and submitting the best validated cycle..."
output_file="$(mktemp)"
trap 'rm -f "$output_file"' EXIT
set +e
(cd "$ROOT" && E2E_TESTNET=1 ./run_sepolia.sh --send) 2>&1 | tee "$output_file"
run_status=${PIPESTATUS[0]}
set -e
if [[ "$run_status" -ne 0 ]] || ! grep -q '^E2E_RESULT ' "$output_file"; then
  echo "Sepolia E2E did not produce a successful balance-delta assertion." >&2
  exit 1
fi
