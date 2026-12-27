# Solana adapter (unit 4)

Solana mainnet-beta as a non-EVM chain in the shared solver core, mirroring
the Cosmos adapter's split: the Möbius composition / cycle search / ranking
are chain-agnostic; discovery, quote state, encoding and simulation live in
`src/solana/`.

## Design

- Tokens key on `TokenId::Solana(mint_pubkey)`; pools enter topology as
  `AnyPool::Solana`. `Chain::Solana` / `ChainKind::Solana`; detection runs
  through `Engine::analytic_tick` (no EVM executor), profit anchor wSOL
  (`PROFIT_MINT` overrides).
- **Jupiter is a validation oracle only** (`src/solana/jupiter.rs`), never a
  topology pool: it routes over the same Raydium/Orca liquidity, so putting
  it in the graph would double-count and invent cycles through its own route.
- Discovery (`src/solana/discovery.rs`): Raydium API v3 inventory
  (standard CP pools quote off API vault amounts; CLMM state — liquidity,
  sqrt price Q64.64, vaults, tick — read from chain), Orca public API
  inventory with Whirlpool state read from chain, plus the JitoSOL
  stake-pool mint leg as a capped linear pool (rate =
  `pool_token_supply / total_lamports` from the stake-pool account; redeem
  direction suppressed — epoch-delayed, non-atomic). CL pools below active
  liquidity 1e12 are floored out of topology (dust-L degenerate spot prices
  fill the candidate cap with phantoms).
- No flash leg: own-capital sizing. The encoder models the 1232-byte tx cap
  (rejects oversize) and compute-unit budget (`SetComputeUnitLimit/Price`;
  fee = 5000 lamports/signature + priority fee).
- Encoding (`src/solana/tx.rs`): PDA derivation (own SHA-256 + ed25519
  off-curve check), legacy tx serialization, Orca `swap`/`swap_v2`,
  Raydium CPMM `swap_base_input`, SPL stake-pool `DepositSol`, ATA
  create-idempotent, SOL wrap. Raydium CLMM / AMM v4 pools are
  discovered/quoted but their swap encoding is not yet proven, so
  `build_cycle_tx` rejects those legs.
- Simulation only: the RPC client has no `sendTransaction`.

## Measurement (2026-12-27, `examples/solana_sim_check.rs`)

- Discovery (min TVL $10k): 2,449 pools — Raydium standard 1,350, Raydium
  CLMM 650, Orca 448, JitoSOL leg 1; 2,023 after the CL liquidity floor;
  ~1,896 distinct mints. JitoSOL rate 0.758149 JitoSOL/SOL (1.319001 SOL per
  JitoSOL), matching the stake-pool account.
- Solver (wSOL anchor, hops ≤ 4, cap 1024): ~500–640 candidates,
  analytic gross > 0 for most, net of base fee > 0 similar. Analytic gross
  is a model upper bound (CL single-range, API CP reserves): the best
  analytic cycle (gross ≈ 266 SOL at 139 SOL input, through a thin CPMM
  pool) hand-verified via Jupiter leg-by-leg quotes returned
  input − 0.75 SOL — a phantom, **not** an opportunity. No hand-verified
  net-positive opportunity was found.
- Jupiter oracle cross-check (best single discovered pool vs Jupiter
  best route): 1 SOL→USDC ratio 1.000–1.003, 100 USDC→SOL 0.9995–1.0001,
  1 SOL→JitoSOL 0.99997, 1 JitoSOL→SOL 0.99989. Before the CL liquidity
  floor, a dust-L CLMM pool quoted 2.53× Jupiter — the floor exists because
  of that measurement.

## Execution proof (mainnet `simulateTransaction`, never broadcast)

Unsigned simulation (`sigVerify=false`, `replaceRecentBlockhash=true`)
against mainnet state, 2026-12-27:

| leg | tx bytes | units consumed | result |
| --- | ---: | ---: | --- |
| Orca Whirlpool `SwapV2` | 715 | 44,471 | err = null |
| Raydium CPMM `SwapBaseInput` | 598 | 25,241 | err = null |
| SPL stake-pool `DepositSol` (JitoSOL mint) | 452 | 11,239 | err = null |
| 2-leg Orca cycle encoding (size check) | 850 | — | ≤ 1232 cap |

Reproduce: `SOLANA_SIM_PAYER=poolvault SOLANA_SIM_FEE_PAYER=<pubkey>
cargo run --no-default-features --example solana_sim_check`
(pool-vault authority simulation setup; the fee payer only pays the
simulated fee — nothing is signed or sent).

## Env

`SOLANA_RPC_URL`, `RAYDIUM_API_BASE`, `ORCA_API_BASE`, `JUPITER_API_BASE`,
`SOLANA_MIN_TVL_USD` (default 10000), `SOLANA_RAYDIUM_PAGES` (2),
`SOLANA_ORCA_LIMIT` (500), `SOLANA_CU_PRICE_MICRO` (0), `PROFIT_MINT`.
Run detection: `CHAIN=solana cargo run`.
