#!/usr/bin/env bash
#
# Run the Arlanda engine and submit profitable cycles via Flashbots instead of
# the public mempool. Flashbots simulates the bundle and only includes it if it
# is profitable, so a losing cycle costs NO gas (unlike a public-mempool revert).
#
# Two submission modes (the engine picks based on which env var is set):
#   FLASHBOTS_RELAY=<url>    -> signed eth_sendBundle to a bundle relay  (default)
#   FLASHBOTS_PROTECT=<url>  -> private tx via a Protect RPC  (use --protect)
#
# Usage (PRIVATE_KEY is required and read from the environment — TESTNET only on
# Sepolia; a real key only with eyes open on mainnet):
#   export PRIVATE_KEY=0x...
#   ./run_flashbots.sh                 # Sepolia, bundle relay
#   ./run_flashbots.sh --protect       # Sepolia, private tx via Protect RPC
#   CHAIN=ethereum ARBITRAGE_ROUTER=0x... ./run_flashbots.sh   # mainnet (real funds!)
#
# Optional env overrides: FLASHBOTS_RELAY, FLASHBOTS_PROTECT, RUST_LOG, GAS_LIMIT,
# PROFIT_TOKEN, RELEASE=1.
set -euo pipefail
cd "$(dirname "$0")"

CHAIN="${CHAIN:-sepolia}"
export CHAIN

# Router per chain. Sepolia has a deployed router; mainnet needs ARBITRAGE_ROUTER
# set explicitly (no mainnet deploy by default — guard against accidents).
case "$CHAIN" in
  sepolia)  : "${ARBITRAGE_ROUTER:=0x90ac9c9db46954ba9d4a420759c63ede71cae64a}" ;;
  ethereum) if [[ -z "${ARBITRAGE_ROUTER:-}" ]]; then
              echo "ERROR: CHAIN=ethereum needs ARBITRAGE_ROUTER=<deployed mainnet router>." >&2
              echo "       (No mainnet router is deployed by default — this is real funds.)" >&2
              exit 1
            fi ;;
  *) echo "ERROR: unsupported CHAIN=$CHAIN (use sepolia or ethereum)." >&2; exit 1 ;;
esac
export ARBITRAGE_ROUTER

if [[ -z "${PRIVATE_KEY:-}" ]]; then
  echo "ERROR: Flashbots submission requires \$PRIVATE_KEY in the environment." >&2
  echo "       export PRIVATE_KEY=0x...   (TESTNET key for Sepolia)" >&2
  exit 1
fi

# Default Flashbots endpoints per chain (override via env to use another relay).
if [[ "${1:-}" == "--protect" ]]; then
  case "$CHAIN" in
    sepolia)  : "${FLASHBOTS_PROTECT:=https://rpc-sepolia.flashbots.net}" ;;
    ethereum) : "${FLASHBOTS_PROTECT:=https://rpc.flashbots.net}" ;;
  esac
  export FLASHBOTS_PROTECT
  unset FLASHBOTS_RELAY || true
  echo "=== Flashbots PROTECT (private tx) on $CHAIN via $FLASHBOTS_PROTECT ==="
else
  case "$CHAIN" in
    sepolia)  : "${FLASHBOTS_RELAY:=https://relay-sepolia.flashbots.net}" ;;
    ethereum) : "${FLASHBOTS_RELAY:=https://relay.flashbots.net}" ;;
  esac
  export FLASHBOTS_RELAY
  unset FLASHBOTS_PROTECT || true
  echo "=== Flashbots BUNDLE on $CHAIN via $FLASHBOTS_RELAY ==="
fi

export RUST_LOG="${RUST_LOG:-arlanda=info}"
export GAS_LIMIT="${GAS_LIMIT:-10000000}"
echo "    router: $ARBITRAGE_ROUTER   signer: $(cast wallet address "$PRIVATE_KEY" 2>/dev/null || echo '<set>')"

CARGO_FLAGS=(run --quiet --bin arlanda)
[[ "${RELEASE:-}" == "1" ]] && CARGO_FLAGS=(run --release --quiet --bin arlanda)
exec cargo "${CARGO_FLAGS[@]}"
