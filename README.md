# Arlanda

Arlanda is a chain-agnostic, multi-ecosystem (EVM + Cosmos) **detection** engine for
no-principal (flash-loan-backed) arbitrage opportunities across decentralised exchanges.
It discovers pools, builds a log-price weighted graph, finds negative-weight cycles with
a Bellman-Ford loop solver, sizes each cycle analytically (closed-form Möbius), and
validates the result with on-chain Quoters or an in-process EVM (revm). It is
**monitor-only by default** — no private key is read and no transaction is submitted
unless an operator explicitly enables execution.

## Architecture

```
TokenId { Evm(Address), Cosmos(String) }     ← chain-agnostic token identity
         │
         ▼
AnyPool (pool abstraction)                   ← per-DEX pool types
  ├── UniswapV2Pool / V3Pool / V4Pool
  ├── VelodromeV1/V2 Volatile/Stable
  ├── VelodromeSlipstreamPool (Aerodrome CL)
  ├── CurvePool (StableSwap-NG / Tricrypto-NG)
  ├── SkyPool (PSM + ERC-4626 savings vault)
  ├── AavePool (flash-loan source)
  ├── IziSwapPool (iZUMi discretized CL)
  ├── MaverickPool (bin AMM)
  ├── SyncSwapPool (vault AMM)
  ├── IdentityPool (1:1 wrappers / LST rate legs)
  └── CosmosPool::OsmosisGamm (Osmosis GAMM)
         │
         ▼
LoopSolver                                   ← negative-cycle enumeration
  (DFS on Bellman-Ford log-price graph,      ← tx_decomposer::analytic_optimal_input
   configurable MAX_HOPS / SEARCH_BUDGET)    ← closed-form optimal input sizing
         │
         ├── revm (in-process EVM fork)      ← EVM validation + V4 prefetch
         ├── EraVM sidecar                   ← ZKsync Era zkEVM validation
         └── Closed-form (Cosmos GAMM)       ← Osmosis constant-weighted-product
```

Key modules:

| Module | Role |
|--------|------|
| `engine` | Orchestrates discovery, refresh, solve, validate |
| `loop_solver` | Bellman-Ford negative-cycle finder |
| `tx_decomposer` | Analytic optimal sizing + cycle decomposition |
| `topology` | Graph construction from pool reserves |
| `discovery` | Per-DEX pool discovery (subgraph + on-chain) |
| `pools` | Pool math (quote, refresh, update from logs) |
| `enumerator` | Batched on-chain pool state refresh |
| `revm_sim` | In-process EVM simulation via revm |
| `eravm_client` | IPC client for the ZKsync EraVM sidecar |
| `executor` | Calldata encoding for the ArbitrageRouter |
| `mempool` | Pending-tx backrun detector (Ethereum) |
| `constants` | Per-chain addresses and default RPC endpoints |
| `registry` | DEX entry registry + discovery factory |

## Supported Chains

| Chain | Chain ID | Notes |
|-------|----------|-------|
| Ethereum | 1 | EVM |
| Arbitrum One | 42161 | EVM |
| Optimism | 10 | EVM, WS_SUB mode |
| Base | 8453 | EVM |
| Polygon | 137 | EVM |
| ZKsync Era | 324 | zkEVM; EraVM sidecar for validation |
| Unichain | 130 | EVM, OP Stack |
| Monad | 143 | EVM, ~400ms blocks |
| Arc testnet | 5042002 | EVM testnet |
| Kaia (Klaytn) | 8217 | EVM |
| Kaia Kairos | 1001 | EVM testnet |
| Kava EVM | 2222 | EVM |
| Kava testnet | 2221 | EVM testnet |
| Tempo | 4217 | EVM (no native gas token) |
| Tempo testnet | 42431 | EVM testnet |
| Sepolia | 11155111 | EVM testnet |
| Osmosis | osmosis-1 | Cosmos SDK; GAMM pools via LCD REST |

## Supported DEX Families

Discovery modules are in `src/discovery/`:

| Family | Variants | Discovery |
|--------|----------|-----------|
| Uniswap V2 | V2 + forks (SushiSwap, PancakeSwap, Koi, SpaceFi, GemSwap, DragonSwap, …) | Subgraph or on-chain `allPairs` |
| Uniswap V3 | V3 + forks (SushiSwap V3, PancakeSwap V3, Kinetix V3, …) | Subgraph or on-chain `PoolCreated` scan |
| Uniswap V4 | V4 (Ethereum, Optimism, Unichain) | Subgraph |
| Solidly / Velodrome | V1 stable/volatile, V2 stable/volatile | Subgraph or on-chain `allPairs` |
| Aerodrome / Velodrome CL | Slipstream (concentrated liquidity) | Subgraph |
| Curve | StableSwap-NG, Tricrypto-NG, Twocrypto-NG | On-chain factory enumeration |
| Balancer | V2 weighted pools | Balancer GraphQL API |
| SyncSwap | Classic (xy=k) + Stable (Solidly curve) | On-chain PoolMaster enumeration |
| iZiSwap (iZUMi) | Discretized-liquidity CL | Subgraph + on-chain Quoter |
| Maverick V2 | Bin AMM | On-chain factory enumeration |
| KLAYswap | Kaia-native AMM | On-chain |
| Sky / Spark | PSM (USDS/DAI↔USDC) + ERC-4626 vaults (sUSDS/sDAI) | Synthetic (no factory) |
| Aave V3 | Flash-loan source | Subgraph (liquidation discovery) |
| Morpho | Isolated lending markets | Subgraph (liquidation discovery) |
| Comet (Compound V3) | Lending | On-chain (liquidation discovery) |
| Venus | Compound V2 fork (ZKsync) | On-chain (liquidation discovery) |
| Osmosis GAMM | Weighted-product AMM | Cosmos LCD REST |

## How to Run

```sh
# Required: chain name and RPC endpoint(s)
CHAIN=zksync RPC_URLS=https://mainnet.era.zksync.io cargo run

# Multiple endpoints (FallbackLayer load-balances across them)
CHAIN=ethereum RPC_URLS=https://rpc1.example.com,https://rpc2.example.com cargo run
```

### Detection Modes

| Env var | Effect |
|---------|--------|
| _(default)_ | Snapshot / equilibrium scan |
| `WS_SUB=1` | Subscribe to confirmed swap logs; re-solve on perturbation |
| `MEMPOOL_BACKRUN=1` | Watch Ethereum pending mempool; simulate + back-run |
| `BG_ROUTE_LOOP=1` | Continuous background route re-evaluation |
| `REVM_SIM=1` | Enable in-process EVM validation via revm |

### Tuning Knobs

| Env var | Default | Effect |
|---------|---------|--------|
| `DEX_ONLY` | _(all)_ | Comma-separated DEX names to include (e.g. `uniswap_v2,uniswap_v3`) |
| `MAX_HOPS` | 8 | Longest cycle the loop solver will enumerate |
| `MAX_CANDIDATES` | 64 | Cycles forwarded to on-chain validation |
| `SEARCH_BUDGET` | 50000 | DFS step budget for cycle enumeration |
| `MIN_V3_LIQUIDITY` | 0 | Drop V3 pools below this liquidity threshold |
| `MESSARI_MIN_TVL` | 0 | Drop Messari-schema V3 pools below this TVL (USD) |
| `SLIPSTREAM_MIN_TVL` | 0 | Drop Slipstream pools below this TVL (USD) |
| `SOLIDLY_MAX_POOLS` | _(all)_ | Cap on-chain Solidly pool enumeration |
| `RPC_URLS` | chain default | Comma-separated RPC endpoint override |
| `RPC_MAX_RETRIES` | 10 | Retry count for transient RPC errors |
| `RPC_BACKOFF_MS` | 400 | Base backoff for RPC retries (ms) |

## Safety

**Monitor-only by default.** No `PRIVATE_KEY` env var is read and no transaction is
submitted until an operator explicitly enables execution. All cycle sizing uses a
closed-form analytic model; on-chain Quoter validation runs before any optional
execution step. EraVM (ZKsync) transactions additionally run through an isolated sidecar
validator (`eravm-validator/`) to avoid mainnet reverts.
