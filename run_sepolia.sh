#!/usr/bin/env bash
#
# Run the Arlanda engine against Ethereum Sepolia (testnet) using the deployed
# ArbitrageRouter (all execution legs: V2/V3/V4, Sushi, Balancer V2+V3, Curve
# stable+crypto, ERC-4626, wrap, PSM, Pancake V3).
#
# Modes:
#   ./run_sepolia.sh            # DRY-RUN: discover -> solve -> eth_call sim (no tx)
#   ./run_sepolia.sh --send     # BROADCAST: also fires profitable cycles (needs $PRIVATE_KEY)
#
# The private key is NEVER stored here. For --send, export it first (TESTNET ONLY):
#   export PRIVATE_KEY=0x...
#   ./run_sepolia.sh --send
#
# Optional env overrides: RUST_LOG, GAS_LIMIT, PROFIT_TOKEN, RELEASE=1.
set -euo pipefail

# Sepolia ArbitrageRouter — latest bytecode (V3 Balancer + Curve crypto legs).
ROUTER="${ARBITRAGE_ROUTER:-0x90ac9c9db46954ba9d4a420759c63ede71cae64a}"

cd "$(dirname "$0")"

export CHAIN=sepolia
export ARBITRAGE_ROUTER="$ROUTER"
export RUST_LOG="${RUST_LOG:-arlanda=info}"
# If an explicit RPC is supplied, use that same Sepolia endpoint for discovery
# and transaction submission rather than any inherited RPC_URLS override.
if [[ -n "${RPC_URL:-}" ]]; then
  export RPC_URLS="$RPC_URL"
fi
# Multi-tick V4 arbs can use ~4.6M gas; leave headroom (see broadcast gas note).
export GAS_LIMIT="${GAS_LIMIT:-10000000}"

# `RELEASE=1 ./run_sepolia.sh` builds optimized (faster solve, slower first build).
CARGO_FLAGS=(run --quiet --bin arlanda)
[[ "${RELEASE:-}" == "1" ]] && CARGO_FLAGS=(run --release --quiet --bin arlanda)

if [[ "${1:-}" == "--send" ]]; then
  if [[ -z "${PRIVATE_KEY:-}" ]]; then
    echo "ERROR: --send requires \$PRIVATE_KEY in the environment (TESTNET key only)." >&2
    echo "       export PRIVATE_KEY=0x...   then re-run with --send" >&2
    exit 1
  fi
  export E2E_TESTNET=1
  echo "=== SEND mode: broadcasting profitable cycles via $ROUTER ==="
  echo "    signer: $(cast wallet address "$PRIVATE_KEY" 2>/dev/null || echo '<set>')"
  exec cargo "${CARGO_FLAGS[@]}"
else
  # Dry-run: drop any signer so the broadcast path stays a no-op.
  unset PRIVATE_KEY || true
  echo "=== DRY-RUN: discover -> solve -> eth_call sim (no tx). Pass --send to broadcast. ==="
  exec cargo "${CARGO_FLAGS[@]}"
fi
