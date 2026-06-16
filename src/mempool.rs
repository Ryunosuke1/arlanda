//! Ethereum mempool backrun DETECTOR (monitor-only).
//!
//! Real DEX arbitrage on an efficient chain lives in the TRANSIENT right after a
//! state-changing swap — not in the resting equilibrium a snapshot sees. This mode
//! reacts to the event that CREATES the dislocation: it watches the public pending
//! mempool, and for each pending swap it
//!   1. simulates the tx in local revm against current state (`revm_sim`),
//!   2. reads the POST-tx reserves of the pools the tx touched,
//!   3. applies them to a snapshot of the topology,
//!   4. runs the loop-solver + analytic optimal-input on that PERTURBED state,
//! and logs any net-of-gas-positive cycle as a backrun candidate. It never submits
//! (monitor-only); the atomic `[pending-tx ++ backrun]` bundle validation and the
//! Flashbots submission are the follow-up.
//!
//! The engine's own validation is deliberately NOT used here: it re-fetches real
//! (pre-tx) chain state, where the dislocation does not exist yet, so it would
//! reject every backrun. The detection signal is the off-chain analytic optimum on
//! the perturbed snapshot. MVP scope: perturbs Uniswap V2/V3 pools (the bulk of
//! Ethereum DEX liquidity); other pool families stay at their baseline state.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use alloy::primitives::{Address, U256};
use alloy::providers::{Provider, ProviderBuilder, WsConnect};

use crate::engine::{Chain, Engine};
use crate::loop_solver::{LoopSolver, LoopSolverConfig};
use crate::pool::{AnyPool, DexType};
use crate::revm_sim::RevmValidator;
use crate::tx_decomposer;

// getReserves() / slot0() / liquidity() function selectors.
const SEL_GET_RESERVES: [u8; 4] = [0x09, 0x02, 0xf1, 0xac];
const SEL_SLOT0: [u8; 4] = [0x38, 0x50, 0xc7, 0xbd];
const SEL_LIQUIDITY: [u8; 4] = [0x1a, 0x68, 0x65, 0x02];

#[derive(Clone, Copy)]
enum ReadKind {
    V2Reserves(usize),
    V3Slot0(usize),
    V3Liquidity(usize),
}

impl ReadKind {
    fn pool_index(&self) -> usize {
        match *self {
            ReadKind::V2Reserves(i) | ReadKind::V3Slot0(i) | ReadKind::V3Liquidity(i) => i,
        }
    }
}

pub async fn run_mempool_backrun<P>(
    engine: Engine<P>,
    chain: Chain,
    profit_token: crate::token_id::TokenId,
    ws_url: String,
    rpc_url: String,
) where
    P: Provider + Clone + Send + core::marker::Sync + 'static,
{
    use futures::StreamExt;

    // 1. Baseline topology (discovered + refreshed once).
    let baseline = engine.discover_and_refresh(chain, profit_token).await;
    if baseline.is_empty() {
        eprintln!("mempool: empty topology — nothing to backrun");
        return;
    }
    tracing::info!("mempool: baseline topology = {} pools", baseline.len());

    // 2. Read plan: getReserves for V2, slot0+liquidity for V3 (others not perturbed).
    let mut reads: Vec<([u8; 20], Vec<u8>)> = Vec::new();
    let mut kinds: Vec<ReadKind> = Vec::new();
    for (i, p) in baseline.iter().enumerate() {
        let addr = p.metadata().id.into_array();
        match p {
            AnyPool::UniswapV2(_) => {
                reads.push((addr, SEL_GET_RESERVES.to_vec()));
                kinds.push(ReadKind::V2Reserves(i));
            }
            AnyPool::UniswapV3(_) => {
                reads.push((addr, SEL_SLOT0.to_vec()));
                kinds.push(ReadKind::V3Slot0(i));
                reads.push((addr, SEL_LIQUIDITY.to_vec()));
                kinds.push(ReadKind::V3Liquidity(i));
            }
            _ => {}
        }
    }
    tracing::info!("mempool: {} perturbable V2/V3 read calls over the topology", kinds.len());

    // 3. Pre-filter: a pending tx is interesting only if it targets one of our
    // pools directly or a major DEX router (routed swap).
    let mut filter: HashSet<Address> = baseline.iter().map(|p| p.metadata().id).collect();
    for r in [
        "0x7a250d5630B4cF539739dF2C5dAcb4c659F2488D", // Uniswap V2 Router02
        "0xE592427A0AEce92De3Edee1F18E0157C05861564", // Uniswap V3 SwapRouter
        "0x68b3465833fb72A70ecDF485E0e4C7bD8665Fc45", // Uniswap V3 SwapRouter02
        "0x66a9893cC07D91D95644AEDD05D03f95e1dBA8Af", // UniversalRouter (current)
        "0x3fC91A3afd70395Cd496C647d5a6CC9D4B2b7FAD", // UniversalRouter (older)
    ] {
        if let Ok(a) = r.parse::<Address>() {
            filter.insert(a);
        }
    }

    // profit-token decimals for the wei conversion (WETH = 18 on Ethereum).
    let profit_decimals: i32 = baseline
        .iter()
        .find_map(|p| {
            let m = p.metadata();
            if crate::token_id::TokenId::evm(m.tokens[0]) == profit_token {
                Some(m.token0_decimals as i32)
            } else if crate::token_id::TokenId::evm(m.tokens[1]) == profit_token {
                Some(m.token1_decimals as i32)
            } else {
                None
            }
        })
        .unwrap_or(18);

    // 4. Connect WS + subscribe the full pending mempool.
    let ws = match ProviderBuilder::new().connect_ws(WsConnect::new(ws_url.clone())).await {
        Ok(p) => p,
        Err(e) => {
            eprintln!("mempool: WS connect failed at {}: {}", ws_url, e);
            return;
        }
    };
    let sub = match ws.subscribe_full_pending_transactions().await {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "mempool: subscribe_full_pending_transactions failed ({e}). The WS endpoint must \
                 stream full pending tx bodies (Alchemy / dRPC / a local node with txpool)."
            );
            return;
        }
    };

    // read-only validator: it only commits the pending tx + reads pools, so the
    // router init_code is irrelevant (pass empty).
    let validator = Arc::new(RevmValidator::new(rpc_url, Vec::new()));
    let baseline = Arc::new(baseline);
    let reads = Arc::new(reads);
    let kinds = Arc::new(kinds);
    let filter = Arc::new(filter);
    let concurrency = std::env::var("MEMPOOL_CONCURRENCY")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8);
    let sem = Arc::new(tokio::sync::Semaphore::new(concurrency));

    println!(
        "\n=== Ethereum mempool backrun detector (monitor-only) ===\n\
         watching pending txs to {} pools + 5 routers, profit_token={:?}, concurrency={}",
        baseline.len(),
        profit_token,
        concurrency
    );

    use alloy::consensus::Transaction as _;
    let mut stream = sub.into_stream();
    while let Some(tx) = stream.next().await {
        let to = match tx.to() {
            Some(a) => a,
            None => continue,
        };
        if !filter.contains(&to) {
            continue;
        }

        let from = tx.inner.signer();
        let value = tx.value();
        let input = tx.input().to_vec();
        let gas = tx.gas_limit();
        let hash = *tx.inner.tx_hash();

        // Drop (don't queue) under load — staleness kills a backrun anyway.
        let permit = match sem.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => continue,
        };

        let validator = validator.clone();
        let baseline = baseline.clone();
        let reads = reads.clone();
        let kinds = kinds.clone();
        let ws2 = ws.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let block = match ws2.get_block_number().await {
                Ok(b) => b,
                Err(_) => return,
            };
            let outs = match validator
                .simulate_tx_then_read_pools(
                    block,
                    from.into_array(),
                    to.into_array(),
                    value.to_be_bytes::<32>(),
                    input,
                    gas,
                    &reads,
                )
                .await
            {
                Ok(o) => o,
                Err(_) => return,
            };

            // Apply post-tx reads to a snapshot of the topology.
            let mut perturbed = (*baseline).clone();
            let mut changed: HashSet<Address> = HashSet::new();
            for (k, out) in kinds.iter().zip(outs.iter()) {
                let Some(bytes) = out else { continue };
                let i = k.pool_index();
                let addr = perturbed[i].metadata().id;
                match *k {
                    ReadKind::V2Reserves(_) => {
                        if bytes.len() >= 64 {
                            if let AnyPool::UniswapV2(v2) = &mut perturbed[i] {
                                v2.reserve0 = U256::from_be_slice(&bytes[0..32]);
                                v2.reserve1 = U256::from_be_slice(&bytes[32..64]);
                                v2.stale = false;
                                changed.insert(addr);
                            }
                        }
                    }
                    ReadKind::V3Slot0(_) => {
                        if bytes.len() >= 32 {
                            if let AnyPool::UniswapV3(v3) = &mut perturbed[i] {
                                // sqrtPriceX96 is the first 32-byte word (uint160, right-aligned).
                                v3.sqrt_price_x96 = U256::from_be_slice(&bytes[0..32]);
                                v3.stale = false;
                                changed.insert(addr);
                            }
                        }
                    }
                    ReadKind::V3Liquidity(_) => {
                        if bytes.len() >= 32 {
                            if let AnyPool::UniswapV3(v3) = &mut perturbed[i] {
                                if let Ok(b16) = <[u8; 16]>::try_from(&bytes[16..32]) {
                                    v3.liquidity = u128::from_be_bytes(b16);
                                }
                            }
                        }
                    }
                }
            }
            if changed.is_empty() {
                return;
            }

            // Solve on the PERTURBED (post-tx) topology — the backrun candidate.
            let sol = LoopSolver::new(&perturbed, profit_token, LoopSolverConfig::from_env()).solve();
            if sol.cycles.is_empty() {
                return;
            }

            let pool_info: HashMap<Address, (DexType, u32)> = perturbed
                .iter()
                .map(|p| {
                    let m = p.metadata();
                    let fee = if let AnyPool::UniswapV3(v3) = p { v3.fee_ppm } else { 0 };
                    (m.id, (m.dex_type, fee))
                })
                .collect();
            let gas_price: u128 = ws2.get_gas_price().await.unwrap_or(0);

            // best net-of-gas cycle on the perturbed state.
            let mut best: Option<(usize, U256, f64, u64, i128)> = None;
            for (ci, c) in sol.cycles.iter().enumerate() {
                if let Some((opt_input, profit)) = tx_decomposer::analytic_optimal_input(c, &perturbed) {
                    if profit <= 0.0 {
                        continue;
                    }
                    let g = tx_decomposer::estimate_cycle_gas(c, &pool_info);
                    let gas_cost = (g as u128).saturating_mul(gas_price) as i128;
                    let profit_wei = (profit * 10f64.powi(profit_decimals)) as i128;
                    let net = profit_wei - gas_cost;
                    if best.as_ref().map(|b| net > b.4).unwrap_or(true) {
                        best = Some((ci, opt_input, profit, g, net));
                    }
                }
            }

            if let Some((ci, opt_input, profit, g, net)) = best {
                if net > 0 {
                    let c = &sol.cycles[ci];
                    let path: Vec<String> =
                        c.iter().map(|l| format!("{:?}", l.pool_id)).collect();
                    tracing::info!(
                        "BACKRUN DETECTED trigger=0x{} (to={:?} touched={} pools): {}-hop cycle, \
                         opt_input={}, gross~{:.6} token, gas={} @ {} gwei, NET~{} wei | {}",
                        alloy::hex::encode(hash),
                        to,
                        changed.len(),
                        c.len(),
                        opt_input,
                        profit,
                        g,
                        gas_price / 1_000_000_000,
                        net,
                        path.join(" -> ")
                    );
                }
            }
        });
    }

    eprintln!("mempool: pending-tx stream ended");
}
