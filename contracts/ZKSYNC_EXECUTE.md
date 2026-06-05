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

## Verification — all green

EVM (`forge test test/ZksyncFlashArb.t.sol`, revm):
- **5 logic tests** — mock pools enforce the real 0.3% UniV2 K-invariant, so a wrong
  `amountOut` reverts: profitable cycle captures **+4.00 WETH** and repays lender +
  premium; an unprofitable cycle **reverts fail-closed** (no funds stranded); `minProfit`
  floor, `onlyOwner`, and pool-only `executeOperation` all hold.
- **Real-Aave Ethereum fork** (`ETH_RPC_URL`): borrows real WETH from the ACTUAL Aave V3
  Pool, runs the cycle, repays flash + premium, captures **+2.08 real WETH**.

zkEVM (foundry-zksync — zksolc + the actual EraVM, gas ≈ 1e9 confirms the zkEVM VM):
- **5 logic tests pass on EraVM** (+4.00 WETH) — proves the contract compiles with zksolc
  and runs correctly on ZKsync's real VM.
- **ZKsync mainnet fork + real ZKsync Aave V3** (`ZKSYNC_RPC_URL=https://mainnet.era.zksync.io`,
  `ZksyncFlashArbZkForkTest`): forks ZKsync Era, borrows real WETH from the REAL ZKsync
  Aave V3 Pool `0x78e3…43c`, runs the cycle on EraVM, captures **+2.08 real WETH**. The
  gold-standard proof — real chain state, real VM, real Aave deployment.

Reproduce the zkEVM runs (the full project's V4/router contracts don't compile under
zksolc, so isolate this contract + test into a minimal foundry project):
```bash
FS="$PWD/lib/forge-std/src"
mkdir -p zk/src zk/test && cp src/ZksyncFlashArb.sol zk/src/ && cp test/ZksyncFlashArb.t.sol zk/test/
printf '[profile.default]\nsrc="src"\ntest="test"\nsolc_version="0.8.26"\nremappings=["forge-std/=%s/"]\n' "$FS" > zk/foundry.toml
cd zk && forge test --zksync --match-contract ZksyncFlashArbTest          # EraVM logic
ZKSYNC_RPC_URL=https://mainnet.era.zksync.io forge test --zksync --match-contract ZksyncFlashArbZkForkTest  # real ZKsync fork
```

## Status / follow-ups
- Detection: **done** (engine, `CHAIN=zksync`).
- Executor contract: **written + verified** (`ZksyncFlashArb.sol`, 6/6 forge tests incl.
  a real-Aave fork). Pending zksolc compile + deploy by the operator (needs their key +
  gas — the bot stays detection-only by policy).
- Next: SyncSwap (largest TVL, non-standard vault interface) for more coverage;
  per-pool fee accuracy (Koi/Mute can be < 0.30%); an auto-submit path
  (detector → build Hop[] → ZKsync tx) behind an explicit operator opt-in.
