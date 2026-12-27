# Arlanda

Chain-agnostic (EVM + Cosmos + non-EVM quote adapters), library-first **detection** engine for
no-principal (flash-loan-backed) arbitrage across DEX venues. Goal:
comprehensive dApp/chain coverage, fast (ms-class analytic tick), a complete
library. **Monitor/simulation-only by default** — no private key is read and
nothing is submitted unless an operator explicitly enables execution.

Coverage: **206 DexEntry** registry entries across Ethereum, Arbitrum,
Optimism, Base, Polygon, BSC, Avalanche, zkSync Era, Unichain, Monad, Ink,
Soneium, Mantle, Sonic, Scroll, Linea, X Layer, Berachain, Kaia, Kava, Plasma,
Tempo, Arc, Robinhood, Elysium, HyperEVM, Fraxtal, Rootstock, testnets (Sepolia family, BSC testnet,
Fuji, Kairos, Amoy), and Cosmos (Osmosis, Neutron). Non-EVM quote/discovery
adapters (`src/nonevm/`, read-only) cover Ekubo (Starknet), Cetus aggregator
(Sui), SunSwap (Tron), and Rhea classic (NEAR), with Aptos documented pending
a verified Thala lens address; TON/Cardano/XRPL are skipped (non-atomic
execution models). Sei is EVM-compatible and tracked with the existing-leg
batch, not duplicated in the non-EVM module. Venue families include
Uniswap V2/V3/V4 and forks, Solidly/Velodrome/Aerodrome (+Slipstream),
Curve (Stable/Twocrypto/Tricrypto/FXSwap), Balancer V2, Liquidity Book,
Fluid DEX, PancakeSwap Infinity CLAMM, SyncSwap, iZiSwap, Maverick,
KLAYswap, Ramses, Fluxion, Algebra CL (QuickSwap/Camelot/nest/KittenSwap), ERC-4626/PSM/LST/Aave mint-redeem linear legs,
and liquidation legs. A venue counts as supported only after router/executor
transactions through it pass on testnet, or on a revm fork where no testnet
venue exists.

## Library usage

Embed `Engine` and loop `find_best_route_async` (reference bot: `src/main.rs`):

```rust
use alloy::providers::ProviderBuilder;
use arlanda::{Chain, Engine, constants};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let chain = Chain::Unichain;
    let config = constants::get_config(chain);
    let urls = arlanda::resolve_rpc_urls(config.default_rpc_endpoints);
    let provider = ProviderBuilder::new()
        .connect_client(arlanda::build_rpc_client(&urls).await);

    let mut engine = Engine::new(provider);
    for disc in arlanda::registry::build_discoveries(&config.dexes, API_KEY, chain) {
        engine.add_discovery(disc);
    }
    // Optional: local revm validation (no deployed router needed)
    // engine.set_revm_validation(rpc_url, init_code);
    // Extra profit-token anchors: set PROFIT_TOKENS=0x…,0x… (subcycles
    // re-anchor to them; flash-source checked for non-primary anchors).

    loop {
        let report = engine
            .find_best_route_async(chain, arlanda::TokenId::evm(config.weth))
            .await?;
        if report.best_net_profit > alloy::primitives::U256::ZERO {
            // report.instructions / report.best_net_profit (single best cycle;
            // summed estimates over pool-sharing cycles are NOT realizable)
        }
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}
```

Event-driven: `engine.spawn_log_subscription(ws_urls, chain, profit_token)`
keeps topology push-fresh via Sync/Swap logs (address-scoped, multi-endpoint
failover, getLogs catch-up); re-solve per block/tick.

## How it works

discovery → topology → analytic tick (log-rate filter, analytic-optimal-profit
ranking, Möbius closed-form sizing, gas-deducted net screen) → revm
whole-cycle validation (warm state cache, WS slot-attribution invalidation,
parallel + JSON-RPC-batch fetch) → `RouteReport` → optional submit
(Flashbots/direct, opt-in only).

Analytic best is an upper bound: thin pools make it a phantom often.
`best_net_profit` after revm validation is the number to trust; hand-verify
any "net-profitable" claim. L2 gas is deducted; OP-stack L1 data fee is not.

## Features

- `persistent-cache` (default off): on-disk revm + topology snapshot,
  runtime opt-in via `Engine::set_persistent_cache(...)` or `REVM_CACHE_PATH`.
  Storage values are not trusted — slots are refetched at the fork block.
  Helps cold restart; long-lived processes pay nothing when off.
- `ipopt-solver`: Ipopt equilibrium solver (heavy native build).

## Resident mode

```sh
CHAIN=unichain WS_SUB=1 REVM_SIM=1 RPC_URL=https://unichain-rpc.publicnode.com \
RPC_URLS=https://unichain-rpc.publicnode.com \
WS_RPC_URLS=wss://unichain-rpc.publicnode.com \
WS_TICK_MS=5000 WS_TICKS=0 WS_CONFIRM_USD=0.1 WS_CONFIRM_COOLDOWN_SECS=0 \
SEARCH_BUDGET=500000 cargo run --release --features persistent-cache
```

Analytic ticks run continuously; a tick whose gas-deducted analytic net
clears `WS_CONFIRM_USD` spawns one revm confirm (never blocks ticks, one in
flight). `ALERT net_candidate` = revm-validated net > 0 candidate, not a
confirmed opportunity. Railway profile: `Dockerfile.railway`,
`docs/railway-speed-test.md` (simulation-only, router/key force-unset).

## Superchain interop

Testnet-proven (OP Sepolia ↔ Unichain Sepolia, Lagoon): `sendETH` roundtrip
legs land, but relay is manual and a relayed message cannot initiate the
return leg — cross-chain cycles are **not atomic** (4 txs, capital resident
on both chains). Mainnet activation is scheduled 2027-01-11; re-measure then.
See PR #87 notes.

## Environment variables

Library users configure via `Engine` setters; env vars are the binary layer.

### Core / chain / RPC
| Var | Meaning |
|---|---|
| `CHAIN` | Chain name (ethereum, unichain, monad, …) |
| `RPC_URL` | Single read endpoint (also revm fork backing; required for `REVM_SIM`) |
| `RPC_URLS` | CSV endpoints, load-balanced with failover |
| `RPC_ACTIVE_COUNT` | Simultaneously active endpoints (default 5) |
| `RPC_MAX_RETRIES` / `RPC_BACKOFF_MS` / `RPC_TIMEOUT_SECS` / `RPC_CUPS` | Retry/backoff/timeout/rate tuning |
| `WS_RPC_URLS` / `WS_RPC_URL` | WS endpoints (CSV preferred, failover) |
| `PROFIT_TOKEN` | Primary anchor token (default chain WETH) |
| `PROFIT_TOKENS` | CSV extra anchors; subcycles re-anchor to them |
| `PROFIT_DENOM` | Cosmos anchor denom (default uosmo/untrn) |
| `PROFIT_TOKEN_USD` | Anchor USD price override for $ thresholds |
| `DEX_ONLY` | CSV DexEntry names to restrict discovery |

### Solver / ranking
| Var | Meaning |
|---|---|
| `MAX_HOPS` | Longest cycle (default 8) |
| `MAX_CANDIDATES` | Candidate cap forwarded to validation (default 256; resident 1024) |
| `SEARCH_BUDGET` | DFS step budget (default 50000; resident 500000) |
| `RANK_MODE` | `analytic` (default) / `depth` / `weight` |
| `DEPTH_RANK` | Depth-score ranking toggle |
| `NET_GAS_SCREEN` | `0` disables gas-deducted analytic screen |
| `ANALYTIC_GAS_PRICE_WEI` / `ANALYTIC_GAS_TTL_SECS` | Pin/cache gas price for net screen |
| `MIN_PROFIT_WEI` | Minimum net to report |
| `SIZE_SWEEP_*` / `SIZE_ONCHAIN_*` | Size-ladder sweep bounds/step |

### Resident / WS
| Var | Meaning |
|---|---|
| `WS_SUB` | Resident log-subscription mode |
| `WS_TICK_MS` / `WS_TICK_SECS` | Analytic tick interval |
| `WS_TICKS` | Tick count (`0` = infinite) |
| `WS_CONFIRM_USD` | Analytic net $ threshold spawning revm confirm |
| `WS_CONFIRM_COOLDOWN_SECS` | Confirm throttle (default 0 = none) |
| `WS_FULL_VALIDATE` / `WS_FULL_VALIDATE_EVERY_TICKS` | Periodic full validation |
| `WS_ADDR_CHUNK` | Addresses per WS subscription |
| `WS_CONNECT_ATTEMPTS` / `WS_CONNECT_TIMEOUT_SECS` / `WS_SUBSCRIBE_TIMEOUT_SECS` | WS connect tuning |
| `GET_LOGS_ADDR_CHUNK` | Initial getLogs address chunk (adapts to provider cap) |
| `BG_ROUTE_LOOP` / `BG_ROUTE_INTERVAL_SECS` / `BG_ROUTE_TICKS` | Background route loop |
| `MEMPOOL_BACKRUN` / `MEMPOOL_CONCURRENCY` | Ethereum mempool backrun detector |

### revm validation / cache
| Var | Meaning |
|---|---|
| `REVM_SIM` | In-process revm validation |
| `REVM_DRAGON` | Inject DragonArbExecutor (PM-less chains) instead of ArbitrageRouter |
| `ROUTER_ARTIFACT` | Router/Dragon artifact JSON path |
| `REVM_CACHE_PATH` | Persistent-cache directory (feature required, per profile) |
| `REVM_CACHE_MAX_AGE_BLOCKS_PERSIST` / `REVM_CACHE_MAX_AGE_BLOCKS` | Snapshot/cache age limits |
| `REVM_FETCH_CHUNK` | JSON-RPC batch size for slot refetch (default 100) |
| `REVM_PARALLEL_WORKERS` / `REVM_PARALLEL_VERIFY` | Parallel fetch/verify workers |
| `REVM_BATCH_TIMEOUT_SECS` / `REVM_CALL_TIMEOUT_MS` | Validation budgets |
| `REVM_PREFETCH_CHUNK` / `REVM_PREFETCH_CONCURRENCY` / `REVM_PREFETCH_TIMEOUT_SECS` / `REVM_PREFETCH_READ_TIMEOUT_SECS` / `REVM_NO_PREFETCH` | V4 prefetch tuning |
| `REVM_NO_SLOT_ATTRIBUTION` / `REVM_V4_WHOLE_PM_EVICT` | Cache invalidation fallbacks |
| `REVM_GAS_BUFFER_PCT` | Gas estimate buffer |
| `REVM_DIAG` / `REVM_TRACE` | Diagnostics |
| `VALIDATE_BATCH` / `VALIDATE_CHUNK` | eth_call validation batching |
| `MULTICALL3_CHUNK` / `MULTICALL3_WAVE` / `MULTICALL3_TIMEOUT_MS` | Multicall3 batching |
| `V4_EXTSLOAD_CHUNK` / `V4_REFRESH_CONCURRENCY` / `V4_INCLUDE_HOOKED` / `V4_FROM_BLOCK` / `V4_BLOCK_PAGE` / `V4_SCAN_MAX_WINDOWS` / `V4_SCAN_DEADLINE_SECS` / `V4_SCAN_CONCURRENCY` | V4 refresh/discovery (Initialize scan is window-budgeted; over-budget scans only the most recent windows and warns) |
| `REFRESH_TIMEOUT_SECS` | Refresh timeout |

### Discovery tuning
| Var | Meaning |
|---|---|
| `SUBGRAPH_URL` / `V3_SUBGRAPH_URL` (+ per-DEX `*_SUBGRAPH_URL`) | Subgraph overrides |
| `BALANCER_DISCOVERY` / `BALANCER_API_URL` / `BALANCER_API_FALLBACK` / `BALANCER_TEST_RPC` | Balancer discovery |
| `CURVE_MAX_POOLS` / `SOLIDLY_MAX_POOLS` / `SLIPSTREAM_MAX_POOLS` / `SYNCSWAP_MAX_POOLS` / `MAVERICK_MAX_POOLS` / `ONCHAIN_V2_MAX_POOLS` / `ASTROPORT_MAX_POOLS` / `LB_MAX_POOLS` | Per-family pool caps |
| `MESSARI_MIN_TVL` / `SLIPSTREAM_MIN_TVL` / `V2_MIN_TVL` / `V2_MAX_TVL` / `V3_MIN_TVL` / `V3_MAX_TVL` | TVL filters |
| `LB` / `LB_BIN_RADIUS` / `LB_MIN_WINDOW_VALUE_Y` / `LB_SCAN_PAIRS` | Liquidity Book |
| `MAVERICK` / `SEED_V3_POOLS` / `V2_FACTORY` / `V3_FROM` / `EQUILIBRE_FACTORY` | Family overrides |
| `INFINITY_FROM_BLOCK` / `INFINITY_INCLUDE_HOOKED` | Pancake Infinity |
| `GECKOTERMINAL_API_BASE` / `GT_MAX_PAGES` | GeckoTerminal discovery |
| `OSMOSIS_MIN_LIQUIDITY` / `NEUTRON_LCD` / `NEUTRON_MIN_LIQUIDITY` / `ASTROPORT_QUERY_DELAY_MS` / `COSMOS_LIVE` | Cosmos |

### Liquidations
| Var | Meaning |
|---|---|
| `LIQUIDATIONS` | Enable liquidation discoveries |
| `AAVE_LIQ_SUBGRAPH` / `MORPHO_API_URL` | Borrower data sources |
| `LIQ_MAX_USERS` / `LIQ_HF_MAX` / `LIQ_API_TIMEOUT_SECS` / `LIQ_ONCHAIN_VERIFY` / `LIQ_EMIT_ABSORB_CANDIDATES` | Liquidation tuning |
| `VENUS_CANDIDATES` / `VENUS_MAX_MARKETS` | Venus |

### Execution (opt-in; never set for monitoring)
| Var | Meaning |
|---|---|
| `ARBITRAGE_ROUTER` | Deployed router (validation/submission) |
| `PRIVATE_KEY` | Signer — only with explicit operator intent |
| `SUBMIT_TX` / `SUBMIT_FROM` | Enable submission / sender |
| `FLASHBOTS_RELAY` / `FLASHBOTS_BLOCKS` / `FLASHBOTS_PROTECT` | Bundle submission |
| `GAS_LIMIT` | Submission gas limit |
| `KAIA_FLASH` / `KAIA_RPC` / `KAIA_SIMULATE_ONLY` | Kaia execution path |
| `E2E_TESTNET` / `E2E_TOLERANCE_BPS` | Testnet end-to-end execution |
| `DEBUG_CYCLES` / `DEBUG_ROUTER` / `MPO_DAG_EXPERIMENT` / `ERAVM_SMOKE` / `ERAVM_VALIDATOR_BIN` | Debug/experiments |

## Safety

Monitor-only by default. Sentinel legs (ArbitrageRouter encoding) must never
be passed to the Balancer-flash `ArbitrageExecutor` (raw calls to code-less
sentinel addresses silently no-op). Endpoint URLs are redacted to
scheme://host in logs. See `docs/ARCHITECTURE.md` for the module map.
