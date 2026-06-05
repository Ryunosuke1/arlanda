# ZKsync Era — no-principal arbitrage: detect → execute

The chain. Snapshot detection returns analytic **$0** on every efficient EVM chain
(Base / Optimism / Unichain / Ethereum). **ZKsync Era is the exception** — thinner bot
competition (zkEVM tooling friction) leaves cross-DEX dislocations open for multiple
blocks. Live measurement (3002 pools across Koi / SpaceFi / gemswap): best analytic
optimal-size profit ≈ **$128 net-of-0.3%-fee**, the dominant cycle being a clean
`WETH → USDC.e → USD+ → WETH` stablecoin triangular arb (USD+ = Overnight's real
stablecoin, not a honeypot). No principal needed — the legs are flash-loanable via
Aave V3 (deployed on ZKsync Era).

## 1. Detect

```bash
CHAIN=zksync RUST_LOG=info \
RPC_URLS="https://mainnet.era.zksync.io,https://zksync.drpc.org" \
./target/debug/arlanda
```

Reads the "best ANALYTIC optimal-size profit across candidates" line and the per-cycle
`Step` dump (pool_id, tokenIn→tokenOut). Loop it with `BG_ROUTE_LOOP=1 BG_ROUTE_TICKS=N
BG_ROUTE_INTERVAL_SECS=25` to sample persistence / $-per-hour.

## 2. Execute (capability — gated on the operator's key; the bot never auto-fires)

`contracts/src/ZksyncFlashArb.sol` is a standalone Aave-V3-flash executor (non-V4
chain → its own contract, not the V4 ArbitrageRouter). Funding is a single
`flashLoanSimple`, so the operator needs **zero principal, only gas**. The cycle is
atomic and fail-closed: if proceeds don't clear `debt + minProfit`, the whole tx
reverts (safe against stale reserves / honeypots).

Verified ZKsync addresses:
- Aave V3 Pool: `0x78e30497a3c7527d953c6B1E3541b021A98Ac43c`
- WETH: `0x5AEa5775959fBC2557Cc8789bC1bf90A239D9a91`
- USDC.e: `0x3355df6D4c9C3035724Fd0e3914dE96A5a83aaf4`
- DEX factories: Koi `0x40be1cba…627d`, SpaceFi `0x0700fb51…f6a7`, gemswap `0x065c8703…560c`

### Compile + deploy (zksolc — standard EVM solc won't produce zkEVM bytecode)

```bash
# foundry-zksync (or hardhat-zksync). Standard Solidity, no exotic opcodes.
forge build --zksync
forge create contracts/src/ZksyncFlashArb.sol:ZksyncFlashArb \
  --zksync --rpc-url https://mainnet.era.zksync.io \
  --private-key $PRIVATE_KEY \
  --constructor-args 0x78e30497a3c7527d953c6B1E3541b021A98Ac43c
```

### Fire one detected cycle

Map each detected `Step` to a `Hop{ pair, tokenIn, tokenOut, feeBps }` (feeBps = the
pool's real fee, usually 30 for 0.30%) and call:

```solidity
run(flashAsset, flashAmount, hops, minProfit)
//   flashAsset  = the cycle's start/end token (e.g. WETH)
//   flashAmount = the analytic optimal input
//   minProfit   = a safety floor (>= flash premium + gas) so a degraded cycle reverts
```

`amountOut` per hop is recomputed in-contract from live reserves, so the trade prices
itself off the true block state. Profit accrues in the contract; `withdraw(token, amt)`.

## Status / follow-ups
- Detection: **done** (engine, `CHAIN=zksync`).
- Executor contract: **written** (`ZksyncFlashArb.sol`), pending zksolc compile + deploy
  by the operator (needs their key + gas — the bot stays detection-only by policy).
- Next: SyncSwap (largest TVL, non-standard vault interface) for more coverage;
  per-pool fee accuracy (Koi/Mute can be < 0.30%); an auto-submit path
  (detector → build Hop[] → ZKsync tx) behind an explicit operator opt-in.
