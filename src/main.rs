//! Arlanda arbitrage binary entry point.
//!
//! The heavy lifting lives in focused sibling modules (all behaviour-preserving
//! extractions from what used to be a single monolithic `main.rs`):
//!   * [`bin_encoding`] — calldata encoders, swap-leg sentinels, per-route
//!     execution metadata (`PoolExec`/`SkyExec`/`V4Key`) + globals.
//!   * [`bin_submit`]   — Flashbots/Protect/public + Kaia broadcast paths and
//!     the eth_call simulation/quote-refinement helpers.
//!   * [`bin_run_modes`] — WS-subscription, background-route, and on-chain
//!     diagnostics operating modes.
//!   * [`bin_cli`] — `CHAIN` parsing and discovery wiring.
//!
//! `main()` stays thin: parse config → build engine → wire discovery → dispatch
//! to the selected run mode.

mod bin_encoding;
mod bin_submit;
mod bin_run_modes;
mod bin_cli;

use bin_cli::{parse_chain, wire_discovery};
use bin_encoding::{
    POOL_EXEC, SKY_EXEC, V3_ROUTER, V4_PM, build_pool_exec, build_sky_exec,
    resolve_arbitrage_router,
};
use bin_run_modes::{run_background_mode, run_onchain_diagnostics, run_ws_mode};
use bin_submit::{
    broadcast_cycles_flashbots, broadcast_cycles_kaia, broadcast_cycles_parallel,
    broadcast_cycles_protect,
};

use arlanda::{Chain, Engine, constants};
use arlanda::token_id::TokenId;
use alloy::primitives::Address;
use alloy::providers::Provider;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let chain = parse_chain();
    let e2e_testnet = std::env::var("E2E_TESTNET").as_deref() == Ok("1");
    if e2e_testnet && constants::testnet_chain_id(chain).is_none() {
        eprintln!("E2E_TESTNET is restricted to testnet chains");
        std::process::exit(1);
    }
    if e2e_testnet && resolve_arbitrage_router().is_none() {
        eprintln!("E2E_TESTNET requires ARBITRAGE_ROUTER");
        std::process::exit(1);
    }
    if e2e_testnet && std::env::var("PRIVATE_KEY").map_or(true, |key| key.trim().is_empty()) {
        eprintln!("E2E_TESTNET requires a funded testnet-only PRIVATE_KEY");
        std::process::exit(1);
    }
    // Resolve the chain-aware V3 SwapRouter02 + V4 PoolManager once, before any
    // calldata is built.
    let _ = V3_ROUTER.set(constants::uniswap_v3_router(chain));
    let _ = V4_PM.set(constants::uniswap_v4_pool_manager(chain));
    let config = constants::get_config(chain);

    // Endpoint(s): RPC_URLS (csv) load-balances across providers; else RPC_URL;
    // else the chain's defaults (all of them). A retry/backoff layer rides each
    // transport and FallbackLayer routes around throttled endpoints, so a 429 on
    // discovery/refresh/get_logs doesn't stall the tick.
    let provider = {
        let urls = arlanda::resolve_rpc_urls(config.default_rpc_endpoints);
        let client = arlanda::build_rpc_client(&urls).await;
        alloy::providers::ProviderBuilder::new().connect_client(client)
    };
    // Clone provider before moving it into Engine — needed for eth_call later.
    let provider_for_tx = provider.clone();
    if e2e_testnet {
        match provider_for_tx.get_chain_id().await {
            Ok(id) if Some(id) == constants::testnet_chain_id(chain) => {}
            Ok(chain_id) => {
                eprintln!("E2E_TESTNET requires testnet chain id {:?}, connected to {}", constants::testnet_chain_id(chain), chain_id);
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("E2E_TESTNET could not verify RPC chain id: {}", e);
                std::process::exit(1);
            }
        }
    }

    // Profit (base) token identity. EVM chains key on an `Address` literal
    // (`PROFIT_TOKEN`, default `config.weth`); Cosmos chains key on a denom
    // (`PROFIT_DENOM`, default `uosmo`) so the BFS/loop-solver — which lives in
    // shared `TokenId` space — has a seed token that actually appears on the
    // chain's pools.
    let profit_token: TokenId = match chain.kind() {
        arlanda::engine::ChainKind::Cosmos => {
            // The default seed denom is the chain's native gas/base token, which
            // is the denom most likely to appear on its pools (Osmosis `uosmo`,
            // Neutron `untrn`). `PROFIT_DENOM` overrides it.
            let default_denom = match chain {
                Chain::Neutron => "untrn",
                _ => "uosmo",
            };
            TokenId::cosmos(
                &std::env::var("PROFIT_DENOM")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| default_denom.to_string()),
            )
        }
        arlanda::engine::ChainKind::Solana => {
            // Default anchor wSOL; PROFIT_MINT (base58) overrides.
            let mint = std::env::var("PROFIT_MINT")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| arlanda::solana::discovery::WSOL_MINT.to_string());
            TokenId::solana_base58(&mint).unwrap_or_else(|| {
                eprintln!("PROFIT_MINT {mint} is not a valid Solana mint; falling back to wSOL");
                TokenId::solana_base58(arlanda::solana::discovery::WSOL_MINT).unwrap()
            })
        }
        arlanda::engine::ChainKind::Evm => TokenId::evm(
            std::env::var("PROFIT_TOKEN")
                .ok()
                .and_then(|s| s.parse::<Address>().ok())
                .unwrap_or(config.weth),
        ),
    };

    let mut engine = Engine::new(provider);
    // REVM_CACHE_PATH=<dir>: optional persistent revm/topology cache
    // (`persistent-cache` feature). Use a per-profile directory.
    #[cfg(feature = "persistent-cache")]
    if let Ok(dir) = std::env::var("REVM_CACHE_PATH") {
        let max_age = std::env::var("REVM_CACHE_MAX_AGE_BLOCKS_PERSIST")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(10_000);
        engine.set_persistent_cache(
            arlanda::PersistentCacheConfig::new(dir).with_max_age_blocks(max_age),
        );
        tracing::info!("persistent cache enabled (max_age_blocks={max_age})");
    }
    wire_discovery(&mut engine, config, chain);

    // --- Lending liquidations (LIQUIDATIONS=1) ---------------------------------
    // No-principal flash-liquidation legs (`AnyPool::Liquidation`): the loop-solver
    // closes `flash(debt) -> liquidationCall -> DEX(collateral->debt) -> repay`.
    // Morpho uses its public GraphQL API and Comet reads on-chain (both work out of
    // the box); Aave/Spark need a borrower subgraph (`AAVE_LIQ_SUBGRAPH`). Tunables:
    // LIQ_MAX_USERS, LIQ_HF_MAX. NOTE: long-tail collateral legs may be dropped by the
    // discovery token allow-list — broaden it for full liquidation coverage.
    if std::env::var("LIQUIDATIONS").is_ok() {
        use arlanda::discovery::AnyDiscovery;
        use arlanda::discovery::morpho_liquidation::MorphoLiquidationDiscovery;
        use arlanda::discovery::comet_liquidation::CometLiquidationDiscovery;
        use arlanda::discovery::aave_liquidation::AaveLiquidationDiscovery;
        use arlanda::discovery::venus_liquidation::VenusLiquidationDiscovery;
        use arlanda::pools::LiquidationProtocol;
        engine.add_discovery(AnyDiscovery::MorphoLiquidation(MorphoLiquidationDiscovery::new()));
        engine.add_discovery(AnyDiscovery::CometLiquidation(CometLiquidationDiscovery::for_chain(chain)));
        // Venus — Compound-V2 fork; for_chain wires zkSync isolated pools (under-served).
        engine.add_discovery(AnyDiscovery::VenusLiquidation(VenusLiquidationDiscovery::for_chain(chain)));
        if let Ok(sub) = std::env::var("AAVE_LIQ_SUBGRAPH")
            && chain == Chain::Ethereum
                && let (Ok(pool), Ok(ap)) = (
                    "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2".parse::<Address>(),
                    "0x2f39d218133AFaB8F2B819B1066c7E434Ad94E9e".parse::<Address>(),
                ) {
                    engine.add_discovery(AnyDiscovery::AaveLiquidation(
                        AaveLiquidationDiscovery::from_addresses_provider(LiquidationProtocol::AaveV3, pool, ap, &sub)));
                }
        tracing::info!("LIQUIDATIONS=1: lending-liquidation discoveries registered (chain={:?})", chain);
    }
    // Validate candidates via one whole-cycle eth_call to a real deployed router
    // (fork/testnet). On mainnet there is no deployed router, so this is skipped
    // and revm injection (below) handles validation.
    if let Some(router) = resolve_arbitrage_router() {
        engine.set_validation_router(router);
    }
    // REVM_SIM=1: validate entirely in-process via local revm. The router is
    // DEPLOYED INSIDE revm from its artifact bytecode (no real on-chain router
    // needed), so this works against a raw RPC (e.g. dRPC) with no anvil fork.
    // Needs RPC_URL for the lazy forked-state backing.
    if std::env::var("REVM_SIM").is_ok() {
        match std::env::var("RPC_URL") {
            Ok(rpc) => {
                // REVM_DRAGON=1: PM-less chains (BSC/...) inject
                // DragonArbExecutor instead of the V4 ArbitrageRouter.
                let dragon = std::env::var("REVM_DRAGON").is_ok();
                let artifact = std::env::var("ROUTER_ARTIFACT").unwrap_or_else(|_| {
                    if dragon {
                        "contracts/out/DragonArbExecutor.sol/DragonArbExecutor.json".to_string()
                    } else {
                        "contracts/out/ArbitrageRouter.sol/ArbitrageRouter.json".to_string()
                    }
                });
                let init = if dragon {
                    arlanda::executor::dragon_init_code_from_artifact(&artifact, chain)
                } else {
                    arlanda::executor::router_init_code_from_artifact(&artifact, chain)
                };
                match init {
                    Ok(init_code) => {
                        if dragon {
                            engine.set_revm_validation_dragon(rpc, init_code);
                        } else {
                            engine.set_revm_validation(rpc, init_code);
                        }
                        tracing::info!("REVM_SIM enabled: {} injected in-revm from {artifact}",
                            if dragon { "DragonArbExecutor" } else { "router" });
                    }
                    Err(e) => tracing::warn!(
                        "REVM_SIM: cannot build router init_code ({e}) — using RPC validation"
                    ),
                }
            }
            Err(_) => tracing::warn!("REVM_SIM set but RPC_URL missing — using RPC validation"),
        }
    }

    // --- Ethereum mempool backrun detector (MEMPOOL_BACKRUN=1, monitor-only) ---
    // Reacts to pending swaps: revm-simulate the pending tx, read the touched pools'
    // post-tx reserves, solve the backrun on that perturbed snapshot. Needs a WS
    // endpoint that streams full pending tx bodies (WS_RPC_URL) + RPC_URL for the
    // revm lazy fork. Never submits.
    if std::env::var("MEMPOOL_BACKRUN").is_ok() {
        let ws_url = std::env::var("WS_RPC_URL").unwrap_or_else(|_| "ws://localhost:8545".to_string());
        let rpc_url = std::env::var("RPC_URL").unwrap_or_else(|_| config.default_rpc_endpoints[0].to_string());
        arlanda::mempool::run_mempool_backrun(engine, chain, profit_token, ws_url, rpc_url).await;
        return;
    }

    // --- WebSocket log-subscription mode (WS_SUB=1) ---
    if std::env::var("WS_SUB").is_ok() {
        run_ws_mode(engine, chain, profit_token).await;
        return;
    }

    // --- Background route updater mode (BG_ROUTE_LOOP=1) ---
    if std::env::var("BG_ROUTE_LOOP").is_ok() {
        run_background_mode(engine, chain, profit_token).await;
        return;
    }

    // --- Cosmos chains: off-chain analytic detection only -----------------------
    // The EVM routing/validation/execution path (`find_best_route` ->
    // `route_from_topology`) builds revm + executor calldata against EVM token
    // identities and asserts `chain.kind() == Evm`. Cosmos pools key on denoms
    // (`TokenId::Cosmos`) and have no executor, so we run the shared loop solver
    // analytically (closed-form GAMM) and report the candidate cycle count.
    if chain.kind() != arlanda::engine::ChainKind::Evm {
        // Cosmos + Solana: analytic detection only (no EVM executor).
        let tick = engine.analytic_tick(chain, profit_token).await;
        tracing::info!(
            "loop solver produced {} candidate cycles ({} profitable, best analytic profit {} wei)",
            tick.n_cycles, tick.n_profitable, tick.best_profit_wei
        );
        println!(
            "Analytic tick ({:?}): candidate_cycles={} profitable={} best_profit_wei={} best_input={}",
            chain,
            tick.n_cycles, tick.n_profitable, tick.best_profit_wei, tick.best_input
        );
        return;
    }

    match engine.find_best_route(chain, profit_token).await {
        Ok(report) => {
            println!("Engine route found. cycles={} estimated_profit={}", report.instructions.len(), report.estimated_net_profit);
            // Per-pool execution overrides (Sushi router, Balancer vault/poolId,
            // Curve coin0) + Sky-family token-pair exec map, set before any
            // calldata is built.
            let _ = POOL_EXEC.set(build_pool_exec(&report.pools));
            let _ = SKY_EXEC.set(build_sky_exec(&report.pools));
            for (i, cycle) in report.instructions.iter().enumerate() {
                println!("Cycle {}: steps={}", i, cycle.len());
                for step in cycle {
                    println!("  - {:?} ({} -> {}) amount_in={} amount_out={}", step.pool_id, step.token_in, step.token_out, step.amount_in, step.amount_out);
                }
            }

            // --- Kaia/DragonSwap execution (V4-independent DragonArbExecutor) ---
            // Kaia has no Uniswap V4, so the V4 flash-accounting router path below
            // doesn't apply. If the chain has a deployed DragonArbExecutor and a
            // PRIVATE_KEY signer (holding the start token, e.g. WKAIA), execute
            // each validated cycle via executeCycle and skip the V4 path.
            let kaia_executor = constants::dragon_arb_executor(chain);
            if let (Some(exec), Some(pk)) = (kaia_executor, std::env::var("PRIVATE_KEY").ok().filter(|s| !s.trim().is_empty())) {
                let rpc = std::env::var("RPC_URL").unwrap_or_else(|_| config.default_rpc_endpoints[0].to_string());
                broadcast_cycles_kaia(&report, exec, pk.trim(), &rpc, chain).await;
                return;
            }

            // --- Parallel broadcast (gated: ARBITRAGE_ROUTER + PRIVATE_KEY) ---
            // Fires each validated cycle as its own tx concurrently. No-op (and
            // safe) unless BOTH ARBITRAGE_ROUTER (deployed on the target chain)
            // and PRIVATE_KEY (funded signer) are set.
            match (resolve_arbitrage_router(), std::env::var("PRIVATE_KEY").ok()) {
                (Some(router), Some(pk)) if !pk.trim().is_empty() => {
                    let rpc = std::env::var("RPC_URL")
                        .unwrap_or_else(|_| config.default_rpc_endpoints[0].to_string());
                    let protect = std::env::var("FLASHBOTS_PROTECT").ok().filter(|s| !s.trim().is_empty());
                    let relay = std::env::var("FLASHBOTS_RELAY").ok().filter(|s| !s.trim().is_empty());
                    if let Some(p) = protect {
                        // Private tx via Flashbots Protect (eth_sendRawTransaction).
                        broadcast_cycles_protect(&report, router, pk.trim(), &rpc, p.trim()).await;
                    } else if let Some(r) = relay {
                        // Execution via Flashbots relay bundle (separate endpoint).
                        broadcast_cycles_flashbots(&report, router, pk.trim(), &rpc, r.trim()).await;
                    } else {
                        // Public-mempool broadcast.
                        let ok = broadcast_cycles_parallel(&report, router, pk.trim(), &rpc).await;
                        if e2e_testnet && !ok {
                            std::process::exit(1);
                        }
                    }
                }
                _ => {
                    println!("\nparallel broadcast skipped (set ARBITRAGE_ROUTER + PRIVATE_KEY to enable)");
                }
            }

            // Diagnostic eth_call simulations + optional submission (gated on
            // ARBITRAGE_ROUTER). Demo/inspection only — the real execution path
            // for the active chain ran above (Kaia executor or V4 broadcast).
            run_onchain_diagnostics(&provider_for_tx, &report).await;
        }
        Err(e) => {
            eprintln!("Engine flow failed: {}", e);
            if e2e_testnet {
                std::process::exit(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bin_encoding::*;
    use crate::bin_submit::*;
    use arlanda::TradeInstruction;
    use arlanda::pool::DexType;
    use alloy::primitives::{U256, Bytes};
    use alloy::sol_types::SolValue;
    use std::collections::HashMap;
    use alloy::primitives::aliases::{I24, U24, U160};
    use alloy::primitives::I256;

    fn key() -> V4Key {
        // currency0 < currency1 (V4 sorting).
        V4Key {
            currency0: "0x1111111111111111111111111111111111111111".parse().unwrap(),
            currency1: "0x2222222222222222222222222222222222222222".parse().unwrap(),
            fee: 3000,
            tick_spacing: 60,
            hooks: Address::ZERO,
        }
    }

    /// SushiSwap pools carry their own swap router (V2/V3 forks share Uniswap's
    /// DexType); Balancer pools carry the (Vault, poolId) the leg targets.
    #[test]
    fn build_pool_exec_tags_sushi_router_and_balancer_ids() {
        use arlanda::pool::AnyPool;
        use arlanda::engine::Chain;
        use alloy::primitives::B256;
        let pid_v3: Address = "0x00000000000000000000000000000000000000aa".parse().unwrap();
        let pid_v2: Address = "0x00000000000000000000000000000000000000cc".parse().unwrap();
        let pid_bal: Address = "0x00000000000000000000000000000000000000bb".parse().unwrap();
        let t0: Address = "0x1111111111111111111111111111111111111111".parse().unwrap();
        let t1: Address = "0x2222222222222222222222222222222222222222".parse().unwrap();
        let bal_pool_id = B256::repeat_byte(0x11);

        let v3 = arlanda::pools::UniswapV3Pool::new(Chain::Ethereum, pid_v3, t0, t1, 18, 18, U256::ZERO, 0, 0, 3000)
            .with_router(constants::SUSHISWAP_V3_ROUTER);
        let v2 = arlanda::pools::UniswapV2Pool::new(Chain::Ethereum, pid_v2, t0, t1, 18, 18, U256::ZERO, U256::ZERO)
            .with_router(constants::SUSHISWAP_V2_ROUTER);
        let uni = arlanda::pools::UniswapV2Pool::new(Chain::Ethereum, "0x00000000000000000000000000000000000000dd".parse().unwrap(), t0, t1, 18, 18, U256::ZERO, U256::ZERO);
        let bal = arlanda::pools::BalancerPool::new(Chain::Ethereum, constants::BALANCER_V2_VAULT, bal_pool_id, pid_bal, t0, t1, 18, 18, U256::from(1u64), U256::from(1u64), U256::from(5u64), U256::from(5u64), U256::from(3_000_000_000_000_000u128));

        let m = build_pool_exec(&[AnyPool::UniswapV3(v3), AnyPool::UniswapV2(v2), AnyPool::UniswapV2(uni.clone()), AnyPool::Balancer(bal)]);
        assert_eq!(m.get(&pid_v3).unwrap().router, Some(constants::SUSHISWAP_V3_ROUTER));
        assert_eq!(m.get(&pid_v2).unwrap().router, Some(constants::SUSHISWAP_V2_ROUTER));
        assert_eq!(m.get(&uni.id).unwrap().router, None, "plain Uniswap pool has no router override");
        let (vault, pid) = m.get(&pid_bal).unwrap().balancer.unwrap();
        assert_eq!(vault, constants::BALANCER_V2_VAULT);
        assert_eq!(pid, bal_pool_id);
    }

    /// A Balancer leg encodes the SWAP_BALANCER sentinel and the exact
    /// (vault, poolId, tokenIn, tokenOut, amountIn, deadline) tuple the contract
    /// decodes. `None` amount → dynamic (0); `Some(a)` → fixed.
    #[test]
    fn balancer_swap_call_encodes_sentinel_and_payload() {
        use alloy::primitives::B256;
        let vault = constants::BALANCER_V2_VAULT;
        let pool_id = B256::repeat_byte(0x22);
        let tin: Address = "0x1111111111111111111111111111111111111111".parse().unwrap();
        let tout: Address = "0x2222222222222222222222222222222222222222".parse().unwrap();

        let call = encode_balancer_swap_call(Some((vault, pool_id)), tin, tout, Some(U256::from(1234u64)), 99).unwrap();
        assert_eq!(call.target, swap_balancer_sentinel());
        let expected: Vec<u8> = (vault, pool_id, tin, tout, U256::from(1234u64), U256::from(99u64)).abi_encode_params();
        assert_eq!(call.data.as_ref(), expected.as_slice());

        // None => dynamic: amountIn encoded as 0.
        let dyn_call = encode_balancer_swap_call(Some((vault, pool_id)), tin, tout, None, 99).unwrap();
        let dyn_expected: Vec<u8> = (vault, pool_id, tin, tout, U256::ZERO, U256::from(99u64)).abi_encode_params();
        assert_eq!(dyn_call.data.as_ref(), dyn_expected.as_slice());

        // No (vault, poolId) → None (leg skipped, not a panic).
        assert!(encode_balancer_swap_call(None, tin, tout, None, 99).is_none());
    }

    /// Curve / ERC-4626 / wrap legs encode their sentinel + the exact tuple the
    /// contract decodes. Curve i/j are derived from coin0 and encoded as U256
    /// (byte-identical to int128 for 0/1).
    #[test]
    fn exec_legs_encode_sentinels_and_payloads() {
        let pool: Address = "0x00000000000000000000000000000000000000aa".parse().unwrap();
        let coin0: Address = "0x1111111111111111111111111111111111111111".parse().unwrap();
        let coin1: Address = "0x2222222222222222222222222222222222222222".parse().unwrap();

        // Stable Curve: idx [0,1], token_in == tok0 -> i=0, j=1.
        let c = encode_curve_swap_call(pool, coin0, [0, 1], false, coin0, Some(U256::from(7u64)));
        assert_eq!(c.target, swap_curve_sentinel());
        let exp_c: Vec<u8> = (pool, coin0, U256::ZERO, U256::from(1u64), U256::from(7u64)).abi_encode_params();
        assert_eq!(c.data.as_ref(), exp_c.as_slice());
        // Crypto Tricrypto pair idx [2,0], token_in == coin1(=tok0) -> i=2, j=0.
        let c2 = encode_curve_swap_call(pool, coin1, [2, 0], true, coin1, None);
        assert_eq!(c2.target, swap_curve_crypto_sentinel());
        let exp_c2: Vec<u8> = (pool, coin1, U256::from(2u64), U256::ZERO, U256::ZERO).abi_encode_params();
        assert_eq!(c2.data.as_ref(), exp_c2.as_slice());

        // ERC-4626: (vault, asset, tokenIn, amount).
        let e = encode_erc4626_call(coin0, coin1, coin1, Some(U256::from(5u64)));
        assert_eq!(e.target, swap_erc4626_sentinel());
        let exp_e: Vec<u8> = (coin0, coin1, coin1, U256::from(5u64)).abi_encode_params();
        assert_eq!(e.data.as_ref(), exp_e.as_slice());

        // Wrap: (wrapper, underlying, tokenIn, amount); None -> dynamic 0.
        let w = encode_wrap_call(coin0, coin1, coin0, None);
        assert_eq!(w.target, swap_wrap_sentinel());
        let exp_w: Vec<u8> = (coin0, coin1, coin0, U256::ZERO).abi_encode_params();
        assert_eq!(w.data.as_ref(), exp_w.as_slice());

        // Aave (sentinel 22): (pool, aToken, underlying, tokenIn, amount).
        let a = encode_aave_call(pool, coin0, coin1, coin1, Some(U256::from(11u64)));
        assert_eq!(a.target, swap_aave_sentinel());
        let exp_a: Vec<u8> = (pool, coin0, coin1, coin1, U256::from(11u64)).abi_encode_params();
        assert_eq!(a.data.as_ref(), exp_a.as_slice());

        // Rocket rETH (sentinel 23): (rETH, WETH, depositPool, tokenIn, amount).
        let r = encode_rocket_reth_call(coin0, coin1, pool, coin0, None);
        assert_eq!(r.target, swap_rocket_reth_sentinel());
        let exp_r: Vec<u8> = (coin0, coin1, pool, coin0, U256::ZERO).abi_encode_params();
        assert_eq!(r.data.as_ref(), exp_r.as_slice());
    }

    /// The contract decodes `_execV4Swap` data as
    /// `abi.decode(callData, (PoolKey, SwapParams, bytes))`. Verify our encoding
    /// round-trips through that exact tuple layout and carries the right values.
    #[test]
    fn v4_swap_encoding_roundtrips_zero_for_one() {
        let k = key();
        let amount_in = U256::from(1_000_000_000_000_000_000u128); // 1e18

        let call = encode_v4_swap_call(&k, k.currency0, amount_in);
        // Dispatched via target == poolManager.
        assert_eq!(call.target, constants::UNISWAP_V4_POOL_MANAGER);

        let (pk, sp, hook): (V4PoolKey, V4SwapParams, Bytes) =
            <(V4PoolKey, V4SwapParams, Bytes)>::abi_decode_params(&call.data).unwrap();

        assert_eq!(pk.currency0, k.currency0);
        assert_eq!(pk.currency1, k.currency1);
        assert_eq!(pk.fee, U24::from(3000u32));
        assert_eq!(pk.tickSpacing, I24::try_from(60).unwrap());
        assert_eq!(pk.hooks, Address::ZERO);

        // token_in == currency0 → zeroForOne, price falls → limit = MIN + 1.
        assert!(sp.zeroForOne);
        assert_eq!(sp.sqrtPriceLimitX96, U160::from(4295128740u64));
        // Exact input is signalled by a negative amountSpecified.
        assert_eq!(sp.amountSpecified, -I256::try_from(amount_in).unwrap());
        assert!(hook.is_empty());
    }

    #[test]
    fn v4_swap_encoding_one_for_zero_sets_max_limit() {
        let k = key();
        let amount_in = U256::from(500u64);

        // token_in == currency1 → !zeroForOne, price rises → limit = MAX - 1.
        let call = encode_v4_swap_call(&k, k.currency1, amount_in);
        let (_pk, sp, _hook): (V4PoolKey, V4SwapParams, Bytes) =
            <(V4PoolKey, V4SwapParams, Bytes)>::abi_decode_params(&call.data).unwrap();

        assert!(!sp.zeroForOne);
        let max_minus_one: U160 =
            "1461446703485210103287273052203988822378723970341".parse().unwrap();
        assert_eq!(sp.sqrtPriceLimitX96, max_minus_one);
        assert_eq!(sp.amountSpecified, -I256::try_from(amount_in).unwrap());
    }

    /// A cycle whose entry leg is V4 must NOT be TAKE-seeded (the V4 swap
    /// records its own input debt). A V2/V3 entry must be.
    #[test]
    fn merged_take_excludes_v4_entry_cycles() {
        let weth: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2".parse().unwrap();
        let x: Address = "0x2222222222222222222222222222222222222222".parse().unwrap();
        let v4_pool: Address = "0xAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".parse().unwrap();
        let v3_pool: Address = "0xBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB".parse().unwrap();

        let mut pool_info: HashMap<Address, (DexType, u32)> = HashMap::new();
        pool_info.insert(v4_pool, (DexType::UniswapV4, 3000));
        pool_info.insert(v3_pool, (DexType::UniswapV3, 3000));

        let v4_entry = vec![TradeInstruction {
            pool_id: v4_pool, token_in: arlanda::token_id::TokenId::evm(weth), token_out: arlanda::token_id::TokenId::evm(x),
            amount_in: U256::from(1u64), amount_out: U256::from(2u64),
        }];
        let v3_entry = vec![TradeInstruction {
            pool_id: v3_pool, token_in: arlanda::token_id::TokenId::evm(weth), token_out: arlanda::token_id::TokenId::evm(x),
            amount_in: U256::from(1u64), amount_out: U256::from(2u64),
        }];

        assert!(cycle_starts_with_v4(&v4_entry, &pool_info));
        assert!(!cycle_starts_with_v4(&v3_entry, &pool_info));
    }

    /// A KLAYswap leg must encode as kind=2, router=the pool itself, with the
    /// native-KAIA side translated from graph WKAIA back to the 0x0 sentinel.
    #[test]
    fn klayswap_leg_maps_native_kaia_to_zero() {
        use arlanda::pool::AnyPool;
        use arlanda::pools::KlaySwapPool;
        use arlanda::Chain;

        let pool_id: Address = "0x00000000000000000000000000000000000000AA".parse().unwrap();
        let ksp: Address = "0x5c74070FDeA071359b86082bd9f9b3dEaafbe32b".parse().unwrap();
        // tokenA = 0x0 (native KAIA) -> graph token is WKAIA(Kairos); tokenB = KSP.
        let pool = KlaySwapPool::new(
            Chain::KaiaKairos, pool_id, Address::ZERO, ksp, 18, 18,
            U256::from(1000u64), U256::from(2000u64), 3000,
        );
        let wkaia = arlanda::constants::get_config(Chain::KaiaKairos).weth;
        let cycle = vec![TradeInstruction {
            pool_id, token_in: arlanda::token_id::TokenId::evm(wkaia), token_out: arlanda::token_id::TokenId::evm(ksp),
            amount_in: U256::from(1u64), amount_out: U256::ZERO,
        }];
        let pools = vec![AnyPool::KlaySwap(pool)];

        let legs = cycle_to_legs(&cycle, &pools, Chain::KaiaKairos).expect("legs");
        assert_eq!(legs.len(), 1);
        assert_eq!(legs[0].kind, 2, "KLAYswap kind");
        assert_eq!(legs[0].router, pool_id, "router = the KLAYswap pool itself");
        assert_eq!(legs[0].tokenIn, Address::ZERO, "WKAIA graph token -> 0x0 native sentinel");
        assert_eq!(legs[0].tokenOut, ksp);
    }
}
