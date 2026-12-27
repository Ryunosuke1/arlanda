//! Transaction submission + on-chain simulation paths for the arbitrage binary.
//!
//! Extracted verbatim from `main.rs` (behaviour-preserving relocation). Owns the
//! Flashbots/Protect/public-mempool broadcast paths, the Kaia/DragonSwap
//! V4-independent executor path (`cycle_to_legs`, `find_flash_pool`,
//! `broadcast_cycles_kaia`), and the eth_call simulation/quote-refinement
//! helpers used by the diagnostics run-mode. Calldata encoding lives in
//! [`crate::bin_encoding`].

use crate::bin_encoding::*;
use arlanda::{ArlandaError, Chain, TradeInstruction, constants};
use arlanda::pool::DexType;
use arlanda::token_id::TokenId;
use alloy::primitives::{Address, U256, Bytes, TxKind};
use alloy::rpc::types::{TransactionRequest, TransactionInput, BlockId};
use alloy::sol_types::SolCall;
use alloy::providers::Provider;
use reqwest::Url;
use std::collections::HashMap;

/// Submit a merged-cycle tx for actual execution on the connected chain
/// (typically an anvil fork during testing). Uses `eth_sendTransaction` with
/// `from` set — anvil signs with its unlocked dev account; on a non-anvil RPC
/// you'd need a real wallet attached to the provider instead.
///
/// Returns the tx hash and the actual profit (decoded from receipt logs or
/// from a balance-of check the caller can do separately).
/// POST a Flashbots JSON-RPC request to the relay with the `X-Flashbots-Signature`
/// header (EIP-191 signature of keccak256(body) by the identity key).
pub(crate) async fn flashbots_post(
    client: &reqwest::Client,
    relay: &str,
    signer: &alloy::signers::local::PrivateKeySigner,
    body: &str,
) -> Result<serde_json::Value, String> {
    use alloy::signers::Signer;
    let hash = alloy::primitives::keccak256(body.as_bytes());
    let msg = format!("0x{}", alloy::hex::encode(hash));
    let sig = signer.sign_message(msg.as_bytes()).await.map_err(|e| e.to_string())?;
    let header = format!("{:?}:0x{}", signer.address(), alloy::hex::encode(sig.as_bytes()));
    let resp = client
        .post(relay)
        .header("content-type", "application/json")
        .header("X-Flashbots-Signature", header)
        .body(body.to_string())
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let txt = resp.text().await.map_err(|e| e.to_string())?;
    serde_json::from_str(&txt).map_err(|e| format!("parse error ({}): {}", e, txt))
}

/// Flashbots execution path — uses a SEPARATE provider/endpoint (the relay) from
/// the read/discovery provider. Each cycle's tx is built + signed locally (never
/// hits the public mempool), pre-simulated via `eth_callBundle` against the next
/// block (reverting cycles are filtered here and never sent — no gas, no mempool
/// exposure), then `eth_sendBundle`'d if the simulation succeeds.
/// Gated by the caller on FLASHBOTS_RELAY being set.
pub(crate) async fn broadcast_cycles_flashbots(
    report: &arlanda::RouteReport,
    router: Address,
    private_key: &str,
    read_rpc_url: &str,
    relay_url: &str,
) {
    use alloy::signers::local::PrivateKeySigner;
    use alloy::network::{EthereumWallet, NetworkTransactionBuilder};
    use alloy::providers::ProviderBuilder;
    use alloy::eips::eip2718::Encodable2718;

    let signer: PrivateKeySigner = match private_key.parse() {
        Ok(s) => s,
        Err(e) => { eprintln!("PRIVATE_KEY parse failed: {}", e); return; }
    };
    let from = signer.address();
    let wallet = EthereumWallet::from(signer.clone());

    // Read provider (separate from the relay): nonce / fees / block / chainid.
    let read_url = match Url::parse(read_rpc_url) {
        Ok(u) => u, Err(e) => { eprintln!("invalid RPC_URL: {}", e); return; }
    };
    let read_provider = ProviderBuilder::new().connect_http(read_url);

    let chain_id = match read_provider.get_chain_id().await {
        Ok(c) => c, Err(e) => { eprintln!("get_chain_id: {}", e); return; }
    };
    let base_nonce = match read_provider.get_transaction_count(from).await {
        Ok(n) => n, Err(e) => { eprintln!("get_transaction_count: {}", e); return; }
    };
    let latest = match read_provider.get_block_by_number(alloy::eips::BlockNumberOrTag::Latest).await {
        Ok(Some(b)) => b, _ => { eprintln!("no latest block"); return; }
    };
    let base_fee = latest.header.base_fee_per_gas.unwrap_or(2_000_000_000) as u128;
    let prio: u128 = 1_500_000_000;
    let max_fee = base_fee * 2 + prio;
    let target_block = latest.header.number + 1;
    let deadline = latest.header.timestamp + 86_400;

    let client = reqwest::Client::new();
    let v4_keys = build_v4_keys(&report.pools);
    let pool_info = &report.pool_info;

    println!(
        "\n--- Flashbots ({}): {} cycles, target block {} (signer {:?}) ---",
        relay_url, report.instructions.len(), target_block, from
    );

    for (i, cycle) in report.instructions.iter().enumerate() {
        let data = encode_cycle_calldata(cycle, pool_info, &v4_keys, deadline, report.profit_token, U256::ZERO);
        // Same (current) nonce for every candidate: these are competing
        // alternatives for one opportunity — only the best valid one can land,
        // the rest are mutually excluded (no gas, never executed).
        let nonce = base_nonce;
        let tx = TransactionRequest {
            from: Some(from),
            to: Some(TxKind::Call(router)),
            input: TransactionInput::new(data.into()),
            gas: Some(12_000_000),
            nonce: Some(nonce),
            chain_id: Some(chain_id),
            max_fee_per_gas: Some(max_fee),
            max_priority_fee_per_gas: Some(prio),
            ..Default::default()
        };
        let envelope = match tx.build(&wallet).await {
            Ok(e) => e,
            Err(e) => { println!("  cycle {}: build/sign failed: {}", i, e); continue; }
        };
        let raw = format!("0x{}", alloy::hex::encode(envelope.encoded_2718()));
        let block_hex = format!("0x{:x}", target_block);

        // 1) eth_callBundle — Flashbots simulation against the target block.
        let sim_body = serde_json::json!({
            "jsonrpc":"2.0","id":1,"method":"eth_callBundle",
            "params":[{"txs":[raw],"blockNumber":block_hex,"stateBlockNumber":"latest"}]
        }).to_string();
        let sim_ok = match flashbots_post(&client, relay_url, &signer, &sim_body).await {
            Ok(v) => {
                let res0 = v.get("result").and_then(|r| r.get("results")).and_then(|a| a.get(0)).cloned();
                match res0 {
                    Some(r) if r.get("error").is_some() || r.get("revert").is_some() => {
                        println!("  cycle {}: sim REVERT -> filtered ({})", i,
                            r.get("revert").or_else(|| r.get("error")).map(|x| x.to_string()).unwrap_or_default());
                        false
                    }
                    Some(_) => { println!("  cycle {}: sim OK", i); true }
                    None => { println!("  cycle {}: sim returned no result ({})", i, v); false }
                }
            }
            Err(e) => { println!("  cycle {}: eth_callBundle failed: {}", i, e); false }
        };
        if !sim_ok { continue; }

        // 2) eth_sendBundle — only the cycles that simulated OK. Sepolia has few
        // Flashbots-connected builders, so a single target block rarely lands;
        // submit the bundle for each of the next FB_BLOCKS blocks to raise the
        // odds one of them is built by a relay-connected builder.
        let fb_blocks: u64 = std::env::var("FLASHBOTS_BLOCKS").ok()
            .and_then(|s| s.parse().ok()).unwrap_or(6);
        let mut last = String::new();
        for b in target_block..target_block + fb_blocks {
            let send_body = serde_json::json!({
                "jsonrpc":"2.0","id":1,"method":"eth_sendBundle",
                "params":[{"txs":[raw],"blockNumber":format!("0x{:x}", b)}]
            }).to_string();
            match flashbots_post(&client, relay_url, &signer, &send_body).await {
                Ok(v) => last = v.get("result").map(|r| r.to_string()).unwrap_or_else(|| v.to_string()),
                Err(e) => { println!("  cycle {}: eth_sendBundle(block {}) failed: {}", i, b, e); }
            }
        }
        println!("  cycle {}: sent bundle (nonce {}, blocks {}..{}) -> {}",
            i, nonce, target_block, target_block + fb_blocks - 1, last);
    }
}

/// Execute validated cycles as Flashbots Protect private transactions: each is
/// signed locally and submitted via plain `eth_sendRawTransaction` to the
/// Protect RPC (`FLASHBOTS_PROTECT`), off the public mempool. Protect builders
/// apply revert protection — a cycle that would revert is simply not included
/// (no gas) — so we fire all of them and only profitable ones can land. This is
/// the single-tx analogue of the relay bundle path; there is no self
/// pre-simulation (Protect does it at inclusion). Read RPC is kept separate for
/// nonce/fee/chainid lookups.
pub(crate) async fn broadcast_cycles_protect(
    report: &arlanda::RouteReport,
    router: Address,
    private_key: &str,
    read_rpc_url: &str,
    protect_url: &str,
) {
    use alloy::signers::local::PrivateKeySigner;
    use alloy::network::{EthereumWallet, NetworkTransactionBuilder};
    use alloy::providers::ProviderBuilder;
    use alloy::eips::eip2718::Encodable2718;

    let signer: PrivateKeySigner = match private_key.parse() {
        Ok(s) => s,
        Err(e) => { eprintln!("PRIVATE_KEY parse failed: {}", e); return; }
    };
    let from = signer.address();
    let wallet = EthereumWallet::from(signer);

    let read_url = match Url::parse(read_rpc_url) {
        Ok(u) => u, Err(e) => { eprintln!("invalid RPC_URL: {}", e); return; }
    };
    let read_provider = ProviderBuilder::new().connect_http(read_url);
    let protect = match Url::parse(protect_url) {
        Ok(u) => u, Err(e) => { eprintln!("invalid FLASHBOTS_PROTECT url: {}", e); return; }
    };
    // Plain provider on the Protect endpoint — used only for eth_sendRawTransaction.
    let protect_provider = ProviderBuilder::new().connect_http(protect);

    let chain_id = match read_provider.get_chain_id().await {
        Ok(c) => c, Err(e) => { eprintln!("get_chain_id: {}", e); return; }
    };
    let base_nonce = match read_provider.get_transaction_count(from).await {
        Ok(n) => n, Err(e) => { eprintln!("get_transaction_count: {}", e); return; }
    };
    let latest = match read_provider.get_block_by_number(alloy::eips::BlockNumberOrTag::Latest).await {
        Ok(Some(b)) => b, _ => { eprintln!("no latest block"); return; }
    };
    let base_fee = latest.header.base_fee_per_gas.unwrap_or(2_000_000_000) as u128;
    let prio: u128 = 1_500_000_000;
    let max_fee = base_fee * 2 + prio;
    let deadline = latest.header.timestamp + 86_400;

    let v4_keys = build_v4_keys(&report.pools);
    let pool_info = &report.pool_info;

    println!(
        "\n--- Flashbots Protect ({}): firing {} cycles from {:?} (base nonce {}) ---",
        protect_url, report.instructions.len(), from, base_nonce
    );
    for (i, cycle) in report.instructions.iter().enumerate() {
        let data = encode_cycle_calldata(cycle, pool_info, &v4_keys, deadline, report.profit_token, U256::ZERO);
        let nonce = base_nonce + i as u64;
        let tx = TransactionRequest {
            from: Some(from),
            to: Some(TxKind::Call(router)),
            input: TransactionInput::new(data.into()),
            gas: Some(2_000_000),
            nonce: Some(nonce),
            chain_id: Some(chain_id),
            max_fee_per_gas: Some(max_fee),
            max_priority_fee_per_gas: Some(prio),
            ..Default::default()
        };
        let envelope = match tx.build(&wallet).await {
            Ok(e) => e,
            Err(e) => { println!("  cycle {}: build/sign failed: {}", i, e); continue; }
        };
        let raw = envelope.encoded_2718();
        match protect_provider.send_raw_transaction(&raw).await {
            Ok(pending) => println!("  cycle {} (nonce {}): submitted to Protect, tx {:?}", i, nonce, *pending.tx_hash()),
            Err(e) => println!("  cycle {} (nonce {}): Protect send failed: {}", i, nonce, e),
        }
    }
    println!("Protect: submitted. Reverting cycles are dropped by builders (no gas); only profitable ones land.");
}

/// Fire each validated cycle as its own arbitrage tx, concurrently, from one
/// signer using sequential nonces (so the parallel sends don't collide on
/// nonce). Some txs will revert — once the first profitable one moves the
/// price, overlapping cycles are no longer profitable — which is the point:
/// we don't know up front which will land, so we fire them all and keep the
/// winners. Gated by the caller on ARBITRAGE_ROUTER + PRIVATE_KEY being set.
pub(crate) async fn broadcast_cycles_parallel(
    report: &arlanda::RouteReport,
    router: Address,
    private_key: &str,
    rpc_url: &str,
) -> bool {
    use alloy::signers::local::PrivateKeySigner;
    use alloy::network::EthereumWallet;
    use alloy::providers::ProviderBuilder;

    let e2e_testnet = std::env::var("E2E_TESTNET").as_deref() == Ok("1");
    let signer: PrivateKeySigner = match private_key.parse() {
        Ok(s) => s,
        Err(e) => { eprintln!("PRIVATE_KEY parse failed: {}", e); return false; }
    };
    let from = signer.address();
    let url = match Url::parse(rpc_url) {
        Ok(u) => u,
        Err(e) => { eprintln!("invalid RPC_URL for broadcast: {}", e); return false; }
    };
    let wprovider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(url);

    let chain_id = match wprovider.get_chain_id().await {
        Ok(id) => id,
        Err(e) => { eprintln!("get_chain_id failed: {}", e); return false; }
    };
    // E2E broadcast is testnet-only: refuse any chain id outside the
    // testnet allowlist (mainnet ids are deliberately absent).
    const TESTNET_CHAIN_IDS: [u64; 6] = [11155111, 421614, 84532, 11155420, 97, 43113];
    if e2e_testnet && !TESTNET_CHAIN_IDS.contains(&chain_id) {
        eprintln!("E2E_TESTNET requires a testnet chain id, connected to {}", chain_id);
        return false;
    }

    let tolerance_bps: u32 = match std::env::var("E2E_TOLERANCE_BPS") {
        Ok(value) => match value.parse() {
            Ok(value) if value <= 10_000 => value,
            _ => { eprintln!("E2E_TOLERANCE_BPS must be an integer from 0 to 10000"); return false; }
        },
        Err(_) => 1_000,
    };
    let selected_cycles: Vec<(usize, &Vec<TradeInstruction>)> = if e2e_testnet {
        let Some((index, cycle)) = report.instructions.iter().enumerate()
            .filter(|(_, cycle)| !cycle.is_empty())
            .max_by_key(|(_, cycle)| estimate_cycle_profit(cycle))
        else {
            eprintln!("E2E_TESTNET found no executable solver cycle");
            return false;
        };
        vec![(index, cycle)]
    } else {
        report.instructions.iter().enumerate().collect()
    };
    let estimated_profit = if e2e_testnet {
        estimate_cycle_profit(selected_cycles[0].1)
    } else {
        report.estimated_net_profit
    };
    if e2e_testnet && estimated_profit.is_zero() {
        eprintln!("E2E_TESTNET requires a positive estimated cycle profit");
        return false;
    }
    let min_profit = if e2e_testnet {
        estimated_profit.saturating_sub(tolerance_amount(estimated_profit, tolerance_bps))
    } else {
        U256::ZERO
    };

    let profit_token = match report.profit_token.as_evm() {
        Ok(token) => token,
        Err(e) => { eprintln!("broadcast requires an EVM profit token: {}", e); return false; }
    };
    let pre_balance = if e2e_testnet {
        match read_erc20_balance(&wprovider, profit_token, from).await {
            Ok(balance) => Some(balance),
            Err(e) => { eprintln!("E2E_TESTNET could not read pre-submit balance: {}", e); return false; }
        }
    } else {
        None
    };

    // Sequential nonces so the concurrent sends don't collide on nonce.
    let base_nonce = match wprovider.get_transaction_count(from).await {
        Ok(n) => n,
        Err(e) => { eprintln!("get_transaction_count failed: {}", e); return false; }
    };
    let latest = wprovider
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
        .await
        .ok()
        .flatten();
    let deadline = latest.as_ref()
        .map(|b| b.header.timestamp + 86_400)
        .unwrap_or(u64::MAX / 2);
    // Explicit EIP-1559 fees from the live base fee. We must set these (and a
    // realistic gas limit) ourselves: the RPC admits a tx only if
    // balance >= gas_limit * max_fee_per_gas + value, and alloy's default filler
    // pairs an aggressive max_fee with our 12M ceiling, which overshoots a
    // modestly-funded testnet wallet. Default 8M gas: a thin-liquidity V4 arb can
    // cross many ticks per hop — a 2-hop Sepolia cycle measured ~4.6M gas (221
    // swap logs) and reverted at a 5M cap (the inner settle `transfer` was gas-
    // starved by the 63/64 rule, surfacing as a WrappedError, not a clean OOG).
    // Leave headroom; override with GAS_LIMIT for tighter pools or low balances.
    let base_fee = latest.as_ref()
        .and_then(|b| b.header.base_fee_per_gas)
        .unwrap_or(2_000_000_000) as u128;
    let prio: u128 = 1_500_000_000;
    let max_fee = base_fee * 2 + prio;
    let gas_limit: u64 = std::env::var("GAS_LIMIT").ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8_000_000);

    let pool_info = &report.pool_info;
    let v4_keys = build_v4_keys(&report.pools);
    println!(
        "\n--- Parallel broadcast: firing {} cycles from {:?} (base nonce {}) ---",
        selected_cycles.len(), from, base_nonce
    );

    let wprovider = &wprovider;
    // Nonce by position in the selected set, NOT the original cycle index:
    // E2E selects one cycle (e.g. index 20) and base_nonce+20 leaves a nonce
    // gap the tx can never mine through.
    let futs = selected_cycles.iter().enumerate().map(|(pos, &(i, cycle))| {
        let data = encode_cycle_calldata(
            cycle, pool_info, &v4_keys, deadline, report.profit_token, min_profit,
        );
        let nonce = base_nonce + pos as u64;
        async move {
            let tx = TransactionRequest {
                from: Some(from),
                to: Some(TxKind::Call(router)),
                input: TransactionInput::new(data.into()),
                gas: Some(gas_limit),
                nonce: Some(nonce),
                max_fee_per_gas: Some(max_fee),
                max_priority_fee_per_gas: Some(prio),
                ..Default::default()
            };
            match wprovider.send_transaction(tx).await {
                Ok(pending) => {
                    let hash = *pending.tx_hash();
                    match pending.get_receipt().await {
                        Ok(rcpt) => (i, nonce, Ok((hash, rcpt.status()))),
                        Err(e) => (i, nonce, Err(format!("receipt: {}", e))),
                    }
                }
                Err(e) => (i, nonce, Err(format!("send: {}", e))),
            }
        }
    });
    let results = futures::future::join_all(futs).await;
    let mut ok = 0usize;
    let mut successful_hash = None;
    for (i, nonce, r) in results {
        match r {
            Ok((hash, true)) => {
                ok += 1;
                successful_hash = Some(hash);
                println!("  cycle {} (nonce {}): SUCCESS tx {:?}", i, nonce, hash);
            }
            Ok((hash, false)) => println!("  cycle {} (nonce {}): reverted tx {:?}", i, nonce, hash),
            Err(e) => println!("  cycle {} (nonce {}): {}", i, nonce, e),
        }
    }
    println!("Parallel broadcast: {}/{} cycles landed on-chain", ok, selected_cycles.len());
    if e2e_testnet {
        let Some(tx_hash) = successful_hash else {
            eprintln!("E2E_TESTNET transaction did not land successfully");
            return false;
        };
        let pre = pre_balance.expect("E2E pre-balance was read");
        // Public RPCs can lag the receipt: a post-submit balanceOf read
        // immediately after get_receipt returned the pre-tx balance on
        // Arbitrum Sepolia (delta 0 despite a landed, profitable tx).
        // Re-read until it moves or a few attempts pass.
        let mut post = pre;
        for attempt in 0..10 {
            match read_erc20_balance(&wprovider, profit_token, from).await {
                Ok(balance) => {
                    post = balance;
                    if post != pre { break; }
                }
                Err(e) => {
                    if attempt == 9 {
                        eprintln!("E2E_TESTNET could not read post-submit balance: {}", e);
                        return false;
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        let realized = post.saturating_sub(pre);
        let within_tolerance = profit_within_tolerance(estimated_profit, realized, tolerance_bps);
        let pools = selected_cycles[0].1.iter()
            .map(|leg| format!("{:?}", leg.pool_id))
            .collect::<Vec<_>>()
            .join(",");
        println!(
            "E2E_RESULT chain_id={} router={:?} signer={:?} pools={} tx_hash={:?} estimated_profit_wei={} balance_delta_wei={} tolerance_bps={}",
            chain_id, router, from, pools, tx_hash, estimated_profit, realized, tolerance_bps
        );
        if !within_tolerance {
            eprintln!(
                "E2E_TESTNET balance delta {} differs from estimate {} by more than {} bps",
                realized, estimated_profit, tolerance_bps
            );
            return false;
        }
    }
    true
}

fn estimate_cycle_profit(cycle: &[TradeInstruction]) -> U256 {
    match (cycle.first(), cycle.last()) {
        (Some(first), Some(last)) => last.amount_out.saturating_sub(first.amount_in),
        _ => U256::ZERO,
    }
}

fn tolerance_amount(estimate: U256, tolerance_bps: u32) -> U256 {
    let bps = U256::from(tolerance_bps);
    (estimate / U256::from(10_000u32)) * bps
        + ((estimate % U256::from(10_000u32)) * bps / U256::from(10_000u32))
}

fn profit_within_tolerance(estimate: U256, realized: U256, tolerance_bps: u32) -> bool {
    if estimate.is_zero() || tolerance_bps > 10_000 {
        return false;
    }
    let difference = if realized >= estimate {
        realized - estimate
    } else {
        estimate - realized
    };
    difference <= tolerance_amount(estimate, tolerance_bps)
}

/// Map a validated cycle to `DragonArbExecutor.Leg[]`. Each leg is tagged by
/// kind from `pool_info`, with the chain-appropriate router and (for V3) the
/// pool fee. Returns `None` if a leg isn't a pool kind the executor handles
/// (V2/V3/KLAYswap/Solidly/LB/Fluid/Infinity/Aave/Rocket). Liquidity Book legs (kind 4) are
/// the V4-independent path for LB chains without a Uniswap V4 PoolManager
/// (Avalanche/BSC/Mantle); they require the proposed Kind.LiquidityBook
/// branch (contracts/src/LiquidityBookLeg.sol) in the deployed executor.
pub(crate) fn cycle_to_legs(
    cycle: &[TradeInstruction],
    pools: &[arlanda::pool::AnyPool],
    chain: Chain,
) -> Option<Vec<IDragonArbExecutor::Leg>> {
    use arlanda::pool::AnyPool;
    let v2_router = constants::uniswap_v2_router(chain);
    let v3_router = constants::uniswap_v3_router(chain);
    let by_id: HashMap<Address, &AnyPool> = pools.iter().map(|p| (p.metadata().id, p)).collect();
    let pool_exec = arlanda::executor::build_pool_exec(pools);
    let sky_exec = arlanda::executor::build_sky_exec(pools);

    let mut legs = Vec::with_capacity(cycle.len());
    for leg in cycle {
        let pool = by_id.get(&leg.pool_id)?;
        let meta = pool.metadata();
        // EVM-only executor calldata: recover raw token addresses, fail closed.
        let token_in = leg.token_in.as_evm().ok()?;
        let token_out = leg.token_out.as_evm().ok()?;
        let kaia_leg = match meta.dex_type {
            DexType::UniswapV2 => IDragonArbExecutor::Leg {
                kind: 0, router: v2_router, tokenIn: token_in, tokenOut: token_out,
                fee: alloy::primitives::Uint::<24, 1>::ZERO, data: Bytes::new(),
            },
            DexType::UniswapV3 => IDragonArbExecutor::Leg {
                kind: 1, router: v3_router, tokenIn: token_in, tokenOut: token_out,
                fee: alloy::primitives::Uint::<24, 1>::from(meta.fee_ppm), data: Bytes::new(),
            },
            DexType::KlaySwap => {
                // KLAYswap: router = the pool (exchange) itself; tokenIn/Out are
                // the pool's ON-CHAIN tokens (0x0 for the native-KAIA side) so the
                // executor can wrap/unwrap at that boundary.
                let AnyPool::KlaySwap(ks) = pool else { return None };
                IDragonArbExecutor::Leg {
                    kind: 2,
                    router: leg.pool_id,
                    tokenIn: ks.onchain_token(token_in)?,
                    tokenOut: ks.onchain_token(token_out)?,
                    fee: alloy::primitives::Uint::<24, 1>::ZERO, data: Bytes::new(),
                }
            }
            // Solidly/Velodrome-fork (Equilibre): kind 3, router = the chain's
            // Solidly router, `fee` field carries the stable flag (0=volatile,
            // 1=stable) since the leg has no V3 fee tier.
            DexType::VelodromeV2Volatile | DexType::VelodromeV2Stable => {
                let router = constants::solidly_router(chain)?;
                let stable = matches!(meta.dex_type, DexType::VelodromeV2Stable);
                IDragonArbExecutor::Leg {
                    kind: 3,
                    router,
                    tokenIn: token_in,
                    tokenOut: token_out,
                    fee: alloy::primitives::Uint::<24, 1>::from(if stable { 1u32 } else { 0u32 }), data: Bytes::new(),
                }
            }
            // Liquidity Book (LFJ/Merchant Moe): kind 4, router = the pair's
            // LBRouter, `fee` packs binStep | (version << 16) — binStep is
            // uint16 and the LBRouter Version enum (V2_1=2, V2_2=3) fits the
            // remaining byte. Unknown factory → fail closed.
            DexType::LiquidityBook => {
                let AnyPool::LiquidityBook(lb) = pool else { return None };
                let version = arlanda::executor::lb_router_version(lb.factory)?;
                IDragonArbExecutor::Leg {
                    kind: 4,
                    router: lb.router,
                    tokenIn: token_in,
                    tokenOut: token_out,
                    fee: alloy::primitives::Uint::<24, 1>::from(
                        (lb.bin_step as u32) | ((version as u32) << 16),
                    ),
                    data: Bytes::new(),
                }
            }
            // Fluid DEX T1: kind 5, data = sentinel-20 payload (dynamic amt).
            DexType::Fluid => {
                let exec = pool_exec.get(&leg.pool_id).and_then(|e| e.fluid)?;
                let call = arlanda::executor::enc_fluid(leg.pool_id, &exec, token_in, token_out, None);
                IDragonArbExecutor::Leg {
                    kind: 5, router: leg.pool_id, tokenIn: token_in, tokenOut: token_out,
                    fee: alloy::primitives::Uint::<24, 1>::ZERO, data: call.data,
                }
            }
            // PancakeSwap Infinity CLAMM: kind 6, data = sentinel-21 payload.
            DexType::PancakeInfinity => {
                let exec = pool_exec.get(&leg.pool_id).and_then(|e| e.infinity)?;
                let call = arlanda::executor::enc_infinity(&exec, token_in, None);
                IDragonArbExecutor::Leg {
                    kind: 6, router: exec.vault, tokenIn: token_in, tokenOut: token_out,
                    fee: alloy::primitives::Uint::<24, 1>::ZERO, data: call.data,
                }
            }
            // Linear mint/redeem: Aave (7) / Rocket rETH (8) / PSM3 (16) /
            // Comet (17) / LST mint (18)
            // have Dragon branches; other linear kinds fail closed here
            // (they remain ArbitrageRouter-only). Atomic flags gate direction.
            DexType::Linear => {
                use arlanda::executor::SkyExec;
                let key = if token_in <= token_out { (token_in, token_out) } else { (token_out, token_in) };
                match sky_exec.get(&key) {
                    Some(SkyExec::Aave { pool, atoken, underlying, atomic })
                        if atomic[usize::from(token_in != *atoken)] =>
                    {
                        let call = arlanda::executor::enc_aave(*pool, *atoken, *underlying, token_in, None);
                        IDragonArbExecutor::Leg {
                            kind: 7, router: *pool, tokenIn: token_in, tokenOut: token_out,
                            fee: alloy::primitives::Uint::<24, 1>::ZERO, data: call.data,
                        }
                    }
                    Some(SkyExec::RocketReth { reth, weth, deposit_pool, atomic })
                        if atomic[usize::from(token_in != *reth)] =>
                    {
                        let call = arlanda::executor::enc_rocket_reth(*reth, *weth, *deposit_pool, token_in, None);
                        IDragonArbExecutor::Leg {
                            kind: 8, router: *deposit_pool, tokenIn: token_in, tokenOut: token_out,
                            fee: alloy::primitives::Uint::<24, 1>::ZERO, data: call.data,
                        }
                    }
                    Some(SkyExec::Psm3 { psm, token0, atomic, .. })
                        if atomic[usize::from(token_in != *token0)] =>
                    {
                        let call = arlanda::executor::enc_psm3(*psm, token_in, token_out, None);
                        IDragonArbExecutor::Leg {
                            kind: 16, router: *psm, tokenIn: token_in, tokenOut: token_out,
                            fee: alloy::primitives::Uint::<24, 1>::ZERO, data: call.data,
                        }
                    }
                    Some(SkyExec::Comet { comet, base, atomic })
                        if atomic[usize::from(token_in != *comet)] =>
                    {
                        let call = arlanda::executor::enc_comet(*comet, *base, token_in, None);
                        IDragonArbExecutor::Leg {
                            kind: 17, router: *comet, tokenIn: token_in, tokenOut: token_out,
                            fee: alloy::primitives::Uint::<24, 1>::ZERO, data: call.data,
                        }
                    }
                    Some(SkyExec::LstMint { lst, weth, minter, atomic })
                        if atomic[usize::from(token_in != *lst)] =>
                    {
                        let call = arlanda::executor::enc_lst_mint(*lst, *weth, *minter, token_in, None);
                        IDragonArbExecutor::Leg {
                            kind: 18, router: *lst, tokenIn: token_in, tokenOut: token_out,
                            fee: alloy::primitives::Uint::<24, 1>::ZERO, data: call.data,
                        }
                    }
                    Some(SkyExec::WrappedNative { wrapped, atomic })
                        if atomic[usize::from(token_in != *wrapped)] =>
                    {
                        let call = arlanda::executor::enc_wrapped_native(*wrapped, token_in, None);
                        IDragonArbExecutor::Leg {
                            kind: 20, router: *wrapped, tokenIn: token_in, tokenOut: token_out,
                            fee: alloy::primitives::Uint::<24, 1>::ZERO, data: call.data,
                        }
                    }
                    Some(SkyExec::LstStake { lst, weth, staking, mode, atomic })
                        if atomic[usize::from(token_in != *lst)] =>
                    {
                        let call = arlanda::executor::enc_lst_stake(*lst, *weth, *staking, *mode, token_in, None);
                        IDragonArbExecutor::Leg {
                            kind: 21, router: *lst, tokenIn: token_in, tokenOut: token_out,
                            fee: alloy::primitives::Uint::<24, 1>::ZERO, data: call.data,
                        }
                    }
                    _ => return None,
                }
            }
            // Algebra CL: kind 15, data = sentinel-26 payload (dynamic amt).
            DexType::Algebra => {
                let exec = pool_exec.get(&leg.pool_id).and_then(|e| e.algebra)?;
                let call = arlanda::executor::enc_algebra(&exec, token_in, token_out, None, u64::MAX);
                IDragonArbExecutor::Leg {
                    kind: 15, router: exec.router, tokenIn: token_in, tokenOut: token_out,
                    fee: alloy::primitives::Uint::<24, 1>::ZERO, data: call.data,
                }
            }
            // Metric propAMM: kind 19, data = sentinel-30 payload (dynamic amt).
            DexType::Metric => {
                let exec = pool_exec.get(&leg.pool_id).and_then(|e| e.metric)?;
                let call = arlanda::executor::enc_metric(&exec, leg.pool_id, token_in, token_out, None, u64::MAX);
                IDragonArbExecutor::Leg {
                    kind: 19, router: exec.router, tokenIn: token_in, tokenOut: token_out,
                    fee: alloy::primitives::Uint::<24, 1>::ZERO, data: call.data,
                }
            }
            _ => return None, // executor handles V2/V3/KLAYswap/Solidly/LB/Fluid/Infinity/Aave/Rocket/Algebra/Metric
        };
        legs.push(kaia_leg);
    }
    Some(legs)
}

/// Pick a DragonSwap pool to flash-borrow `need` of `profit_token` from: a pool
/// holding profit_token, NOT used in the cycle (it's reentrancy-locked during its
/// own flash callback), with >= 2x the borrow in reserve. Returns `(pool, is_v3)`
/// and PREFERS V3 (deeper liquidity — V2 pools are often too shallow to flash a
/// meaningful size). Falls back to V2 only if no V3 pool qualifies.
pub(crate) fn find_flash_pool(
    pools: &[arlanda::pool::AnyPool],
    profit_token: TokenId,
    cycle: &[TradeInstruction],
    need: U256,
) -> Option<(Address, bool)> {
    use arlanda::pool::AnyPool;
    let in_cycle: std::collections::HashSet<Address> = cycle.iter().map(|l| l.pool_id).collect();
    let need2 = need.saturating_mul(U256::from(2u64));
    let qualifies = |p: &AnyPool| -> bool {
        let m = p.metadata();
        if in_cycle.contains(&m.id) { return false; }
        let (r0, r1) = p.reserves();
        let side = if TokenId::evm(m.tokens[0]) == profit_token { Some(r0) }
            else if TokenId::evm(m.tokens[1]) == profit_token { Some(r1) } else { None };
        side.map(|r| r >= need2).unwrap_or(false)
    };
    // Prefer V3 (deeper), then V2.
    pools.iter().find(|p| matches!(p, AnyPool::UniswapV3(_)) && qualifies(p))
        .map(|p| (p.metadata().id, true))
        .or_else(|| pools.iter().find(|p| matches!(p, AnyPool::UniswapV2(_)) && qualifies(p))
            .map(|p| (p.metadata().id, false)))
}

/// All flash-pool candidates, V3 first then V2, deepest profit-token side
/// first. NOTE: V3 `reserves()` are VIRTUAL (liquidity/sqrtPrice-derived);
/// a pool whose price is out of range can report a large virtual reserve
/// while holding ZERO of the token (BSC testnet 2026-12-15: flash borrow
/// reverted TF). Callers MUST check the pool's actual ERC20 balance before
/// borrowing — see `broadcast_cycles_kaia`.
pub(crate) fn find_flash_pools(
    pools: &[arlanda::pool::AnyPool],
    profit_token: arlanda::token_id::TokenId,
    cycle: &[TradeInstruction],
    need: U256,
) -> Vec<(Address, bool)> {
    use arlanda::pool::AnyPool;
    let in_cycle: std::collections::HashSet<Address> = cycle.iter().map(|l| l.pool_id).collect();
    let need2 = need.saturating_mul(U256::from(2u64));
    let side_reserve = |p: &AnyPool| -> Option<U256> {
        let m = p.metadata();
        if in_cycle.contains(&m.id) { return None; }
        let (r0, r1) = p.reserves();
        if TokenId::evm(m.tokens[0]) == profit_token { Some(r0) }
        else if TokenId::evm(m.tokens[1]) == profit_token { Some(r1) } else { None }
    };
    let mut out: Vec<(Address, bool, U256)> = pools.iter()
        .filter_map(|p| {
            let is_v3 = matches!(p, AnyPool::UniswapV3(_));
            if !is_v3 && !matches!(p, AnyPool::UniswapV2(_)) { return None; }
            let r = side_reserve(p)?;
            (r >= need2).then(|| (p.metadata().id, is_v3, r))
        })
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)));
    out.into_iter().map(|(id, is_v3, _)| (id, is_v3)).collect()
}

/// Execute validated cycles on Kaia/DragonSwap via the V4-independent
/// `DragonArbExecutor`. Approves the profit token (cycle start token) to the
/// executor once, then sends one `executeCycle` per cycle sequentially. The
/// signer must already hold the start token (e.g. WKAIA). `minOut == startAmount`
/// is a no-loss floor; the executor returns the full output and reverts below it.
pub(crate) async fn broadcast_cycles_kaia(
    report: &arlanda::RouteReport,
    executor: Address,
    private_key: &str,
    rpc_url: &str,
    chain: Chain,
) {
    use alloy::signers::local::PrivateKeySigner;
    use alloy::network::EthereumWallet;
    use alloy::providers::ProviderBuilder;

    let signer: PrivateKeySigner = match private_key.parse() {
        Ok(s) => s,
        Err(e) => { eprintln!("PRIVATE_KEY parse failed: {}", e); return; }
    };
    let from = signer.address();
    let url = match Url::parse(rpc_url) {
        Ok(u) => u,
        Err(e) => { eprintln!("invalid RPC_URL for Kaia broadcast: {}", e); return; }
    };
    let wprovider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(url);

    let profit_token = report.profit_token;
    // EVM-only execution path: recover the raw profit-token address for calldata
    // targets and executor args; fail closed (abort this broadcast) on a non-EVM token.
    let profit_token_addr = match profit_token.as_evm() {
        Ok(a) => a,
        Err(e) => { eprintln!("Kaia broadcast: non-EVM profit token: {e}; aborting"); return; }
    };
    let simulate_only = std::env::var("KAIA_SIMULATE_ONLY").is_ok();
    let flash = std::env::var("KAIA_FLASH").is_ok();
    let latest = wprovider.get_block_by_number(alloy::eips::BlockNumberOrTag::Latest).await.ok().flatten();
    let deadline = latest.as_ref().map(|b| b.header.timestamp + 86_400).unwrap_or(u64::MAX / 2);
    let base_fee = latest.as_ref().and_then(|b| b.header.base_fee_per_gas).unwrap_or(50_000_000_000) as u128;
    let prio: u128 = 1_000_000_000;
    let max_fee = base_fee * 2 + prio;
    const GAS_LIMIT: u64 = 1_500_000;

    // Total start amount we need approved = sum of each cycle's leg0 input.
    let total_start: U256 = report.instructions.iter()
        .filter_map(|c| c.first().map(|l| l.amount_in))
        .fold(U256::ZERO, |a, b| a.saturating_add(b));

    println!(
        "\n--- Kaia executeCycle broadcast: {} cycles from {:?} via executor {:?} ---",
        report.instructions.len(), from, executor
    );

    // Verify the signer holds enough start token (caller-funded path only). Flash
    // mode pulls nothing from the caller, so balance/approval are not required.
    if !flash {
        match wprovider.call(TransactionRequest {
            to: Some(TxKind::Call(profit_token_addr)),
            input: TransactionInput::new(IERC20::balanceOfCall { account: from }.abi_encode().into()),
            ..Default::default()
        }).await {
            Ok(ret) => {
                let bal = U256::from_be_slice(&ret);
                println!("  start-token balance: {} (need >= {})", bal, total_start);
                if bal < total_start {
                    eprintln!("  insufficient start-token balance — wrap/fund {:?} first; aborting", profit_token);
                    return;
                }
            }
            Err(e) => { eprintln!("  balance check failed: {}; aborting", e); return; }
        }
    } else {
        println!("  flash mode: borrowing the cycle's start amount via DragonSwap flash (no upfront capital)");
    }

    let nonce = match wprovider.get_transaction_count(from).await {
        Ok(n) => n, Err(e) => { eprintln!("nonce fetch failed: {}", e); return; }
    };
    // Approve the executor for the start token. Skipped in simulate-only mode and
    // in flash mode (flash funds the cycle from the pool, pulling nothing from us).
    if !simulate_only && !flash {
        let approve_data = IERC20::approveCall { spender: executor, amount: U256::MAX }.abi_encode();
        let approve_tx = TransactionRequest {
            from: Some(from), to: Some(TxKind::Call(profit_token_addr)),
            input: TransactionInput::new(approve_data.into()),
            gas: Some(120_000), nonce: Some(nonce),
            max_fee_per_gas: Some(max_fee), max_priority_fee_per_gas: Some(prio),
            ..Default::default()
        };
        match wprovider.send_transaction(approve_tx).await {
            Ok(p) => { let _ = p.get_receipt().await; println!("  approved executor for start token"); }
            Err(e) => { eprintln!("  approve failed: {}; aborting", e); return; }
        }
    }

    // Flash mode sends no approve tx, so the first cycle tx uses `nonce` itself.
    // Caller-funded mode consumed `nonce` on the approve, so it starts at nonce+1.
    let mut next_nonce = if flash { nonce } else { nonce + 1 };
    let mut ok = 0usize;
    for (i, cycle) in report.instructions.iter().enumerate() {
        let Some(legs) = cycle_to_legs(cycle, &report.pools, chain) else {
            println!("  cycle {}: skipped (unsupported leg type)", i);
            continue;
        };
        let start_amount = cycle.first().map(|l| l.amount_in).unwrap_or(U256::ZERO);
        if start_amount.is_zero() { println!("  cycle {}: skipped (zero start)", i); continue; }
        let data = if flash {
            // Pick the first candidate whose ACTUAL profit-token balance
            // covers borrow + fee headroom (V3 virtual reserves lie).
            let mut chosen: Option<(Address, bool)> = None;
            for (pool, is_v3) in find_flash_pools(&report.pools, profit_token, cycle, start_amount) {
                let bal_tx = TransactionRequest {
                    from: Some(from), to: Some(TxKind::Call(profit_token_addr)),
                    input: TransactionInput::new(IERC20::balanceOfCall { account: pool }.abi_encode().into()),
                    ..Default::default()
                };
                if let Ok(ret) = wprovider.call(bal_tx).await {
                    let bal = U256::from_be_slice(ret.as_ref());
                    if bal >= start_amount + start_amount / U256::from(100u64) {
                        chosen = Some((pool, is_v3));
                        break;
                    }
                }
            }
            let Some((pool, is_v3)) = chosen else {
                println!("  cycle {}: skipped (no flash pool with actual {:?} balance outside the cycle)", i, profit_token);
                continue;
            };
            println!("  cycle {}: flash {} pool {:?}, borrow {}", i, if is_v3 { "V3" } else { "V2" }, pool, start_amount);
            if is_v3 {
                IDragonArbExecutor::executeCycleFlashV3Call {
                    legs,
                    flashPool: pool,
                    borrowAmount: start_amount,
                    profitToken: profit_token_addr,
                    minProfit: U256::ZERO,
                    deadline: U256::from(deadline),
                }.abi_encode()
            } else {
                IDragonArbExecutor::executeCycleFlashCall {
                    legs,
                    flashPair: pool,
                    borrowAmount: start_amount,
                    profitToken: profit_token_addr,
                    minProfit: U256::ZERO, // executor still reverts if it can't repay + profit
                    deadline: U256::from(deadline),
                }.abi_encode()
            }
        } else {
            IDragonArbExecutor::executeCycleCall {
                legs,
                startAmount: start_amount,
                profitToken: profit_token_addr,
                minOut: start_amount, // no-loss floor; executor reverts below this
                deadline: U256::from(deadline),
            }.abi_encode()
        };

        // Pre-execution simulation. Kaia has no Flashbots / private mempool, so
        // there's no builder-side revert protection: a naive send burns gas if
        // the cycle reverts (e.g. another searcher moved the pool, or our size
        // is stale). eth_call runs the EXACT executeCycle (transferFrom + every
        // swap leg + the minOut check) against current state without committing,
        // returning the realized `out` or the revert. We send the real tx only
        // when the sim succeeds. (A front-run between sim and send still just
        // trips the executor's minOut floor → revert, losing gas but no principal.)
        let sim_tx = TransactionRequest {
            from: Some(from), to: Some(TxKind::Call(executor)),
            input: TransactionInput::new(data.clone().into()),
            ..Default::default()
        };
        match wprovider.call(sim_tx).await {
            Ok(ret) => {
                if flash {
                    // executeCycleFlash has no return value; a non-reverting
                    // eth_call means the cycle repays the flash + clears minProfit.
                    println!("  cycle {}: eth_call OK (flash) — repays borrow + profit, no revert", i);
                } else {
                    let out = U256::from_be_slice(ret.as_ref());
                    println!(
                        "  cycle {}: eth_call OK — simulated out={} (start={}, net +{})",
                        i, out, start_amount, out.saturating_sub(start_amount)
                    );
                }
            }
            Err(e) => { println!("  cycle {}: eth_call reverted — skipping (no gas spent): {}", i, e); continue; }
        }
        if simulate_only {
            println!("  cycle {}: KAIA_SIMULATE_ONLY set — not broadcasting", i);
            continue;
        }

        let tx = TransactionRequest {
            from: Some(from), to: Some(TxKind::Call(executor)),
            input: TransactionInput::new(data.into()),
            gas: Some(GAS_LIMIT), nonce: Some(next_nonce),
            max_fee_per_gas: Some(max_fee), max_priority_fee_per_gas: Some(prio),
            ..Default::default()
        };
        next_nonce += 1;
        match wprovider.send_transaction(tx).await {
            Ok(pending) => {
                let hash = *pending.tx_hash();
                match pending.get_receipt().await {
                    Ok(rcpt) if rcpt.status() => { ok += 1; println!("  cycle {}: SUCCESS tx {:?}", i, hash); }
                    Ok(_) => println!("  cycle {}: reverted tx {:?}", i, hash),
                    Err(e) => println!("  cycle {}: receipt error: {}", i, e),
                }
            }
            Err(e) => println!("  cycle {}: send failed: {}", i, e),
        }
    }
    println!("Kaia executeCycle broadcast: {}/{} cycles landed", ok, report.instructions.len());
}

#[allow(clippy::too_many_arguments)] // transaction submission naturally requires all routing + signing parameters
pub(crate) async fn submit_merged_cycles_tx(
    provider: &impl Provider,
    router: Address,
    from: Address,
    cycles: &[Vec<TradeInstruction>],
    pool_info: &HashMap<Address, (DexType, u32)>,
    v4_keys: &HashMap<Address, V4Key>,
    profit_token: TokenId,
    min_profit: U256,
) -> Result<alloy::primitives::TxHash, ArlandaError> {
    let block = provider
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
        .await
        .map_err(|e| ArlandaError::RpcError(format!("get_block failed: {}", e)))?
        .ok_or_else(|| ArlandaError::RpcError("block not found".into()))?;
    // Generous deadline: 24 hours from current block. V3 router checks
    // `block.timestamp <= deadline`, and on anvil the wall-clock and block-time
    // can drift apart between eth_call simulation and real tx execution.
    let deadline = block.header.timestamp + 86400;

    let data = encode_merged_cycles(cycles, pool_info, v4_keys, deadline, profit_token, min_profit)
        .ok_or_else(|| ArlandaError::InvalidState("encode_merged_cycles: no usable cycles".to_string()))?;

    let tx = TransactionRequest {
        from: Some(from),
        to: Some(TxKind::Call(router)),
        input: TransactionInput::new(data.into()),
        gas: Some(20_000_000),
        ..Default::default()
    };

    let pending = provider
        .send_transaction(tx)
        .await
        .map_err(|e| ArlandaError::RpcError(format!("send_transaction failed: {}", e)))?;
    let hash = *pending.tx_hash();
    let _receipt = pending
        .get_receipt()
        .await
        .map_err(|e| ArlandaError::RpcError(format!("get_receipt failed: {}", e)))?;
    Ok(hash)
}

/// Simulate ALL profit_token cycles merged into one multicall via `eth_call`.
pub(crate) async fn simulate_merged_cycles_onchain(
    provider: &impl Provider,
    router: Address,
    cycles: &[Vec<TradeInstruction>],
    pool_info: &HashMap<Address, (DexType, u32)>,
    v4_keys: &HashMap<Address, V4Key>,
    profit_token: TokenId,
    min_profit: U256,
) -> Result<U256, ArlandaError> {
    let router_code_len = contract_code_len(provider, router).await?;
    if router_code_len == 0 {
        return Err(ArlandaError::InvalidState(format!(
            "router {:?} has no code at the current RPC endpoint",
            router
        )));
    }

    let block = provider
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
        .await
        .map_err(|e| ArlandaError::RpcError(format!("get_block failed: {}", e)))?
        .ok_or_else(|| ArlandaError::RpcError("block not found".into()))?;
    // Generous deadline: 24 hours from current block. V3 router checks
    // `block.timestamp <= deadline`, and on anvil the wall-clock and block-time
    // can drift apart between eth_call simulation and real tx execution.
    let deadline = block.header.timestamp + 86400;

    let data = encode_merged_cycles(cycles, pool_info, v4_keys, deadline, profit_token, min_profit)
        .ok_or_else(|| ArlandaError::InvalidState("encode_merged_cycles: no usable cycles".to_string()))?;

    let tx = TransactionRequest {
        to: Some(TxKind::Call(router)),
        input: TransactionInput::new(data.into()),
        gas: Some(20_000_000),
        ..Default::default()
    };

    let result: Bytes = provider
        .call(tx).block(BlockId::latest())
        .await
        .map_err(|e| ArlandaError::RpcError(format!("eth_call failed: {}", e)))?;

    let profit: U256 = IArbitrageRouter::multicallCall::abi_decode_returns(&result)
        .map_err(|e| ArlandaError::RpcError(format!("decode returns failed: {}", e)))?;
    Ok(profit)
}

/// Send an **eth_call** to simulate the arbitrage cycle on-chain.
/// The router contract uses Uniswap V4 flash accounting (take/settle),
/// so no ETH value is needed.
pub(crate) async fn simulate_cycle_onchain(
    provider: &impl Provider,
    router: Address,
    cycle: &[TradeInstruction],
    pool_info: &HashMap<Address, (DexType, u32)>,
    v4_keys: &HashMap<Address, V4Key>,
    profit_token: TokenId,
    min_profit: U256,
) -> Result<U256, ArlandaError> {
    let router_code_len = contract_code_len(provider, router).await?;
    if router_code_len == 0 {
        return Err(ArlandaError::InvalidState(format!(
            "router {:?} has no code at the current RPC endpoint; use a forked or seeded chain",
            router
        )));
    }

    let block = provider
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
        .await
        .map_err(|e| ArlandaError::RpcError(format!("get_block failed: {}", e)))?
        .ok_or_else(|| ArlandaError::RpcError("block not found".into()))?;
    let block_ts: u64 = block.header.timestamp;
    let deadline = block_ts + 86400; // +1 hour
    let data = encode_cycle_calldata(cycle, pool_info, v4_keys, deadline, profit_token, min_profit);

    let tx = TransactionRequest {
        to: Some(TxKind::Call(router)),
        input: TransactionInput::new(data.into()),
        gas: Some(10_000_000),
        ..Default::default()
    };

    let result: Bytes = provider
        .call(tx).block(BlockId::latest())
        .await
        .map_err(|e| ArlandaError::RpcError(format!("eth_call failed: {}", e)))?;

    let profit: U256 = IArbitrageRouter::multicallCall::abi_decode_returns(&result)
        .map_err(|e| ArlandaError::RpcError(format!("decode returns failed: {}", e)))?;

    Ok(profit)
}

/// Refine raw MPO instructions by replacing each `amount_out` with the actual
/// on-chain quote from V3 QuoterV2 (or V2 router's `getAmountsOut`). Without
/// this, the in-memory MPO outputs are over-optimistic and the running balance
/// simulation in `encode_mpo_dag` cascades errors into mid-chain STF reverts.
///
/// Parallelised with `futures::stream::buffer_unordered` so all N quotes run
/// concurrently on the provider's connection pool — turns a 100-instruction
/// refinement from ~100s (serial) into ~3-5s on a local fork.
pub(crate) async fn refine_mpo_amounts<P: Provider + Clone + 'static>(
    raw: &[TradeInstruction],
    pools: &[arlanda::pool::AnyPool],
    provider: &P,
) -> Vec<TradeInstruction> {
    use futures::stream::{self, StreamExt};

    let pool_idx: HashMap<Address, &arlanda::pool::AnyPool> = pools
        .iter()
        .map(|p| (p.metadata().id, p))
        .collect();

    let futures = raw.iter().map(|inst| {
        let provider = provider.clone();
        let pool = pool_idx.get(&inst.pool_id).copied();
        let inst = inst.clone();
        async move {
            let mut new_inst = inst.clone();
            // EVM-only consumer: recover raw token addresses; skip refinement on a
            // non-EVM leg (keeps the original amount — fail closed, no bad quote).
            if let (Some(pool), Ok(token_in), Ok(token_out)) =
                (pool, inst.token_in.as_evm(), inst.token_out.as_evm())
            {
                match pool.eth_call_quote(&provider, token_in, token_out, inst.amount_in).await {
                    Ok(q) if q.amount_out > U256::ZERO => {
                        new_inst.amount_out = q.amount_out;
                    }
                    _ => {}
                }
            }
            new_inst
        }
    });

    // 8 concurrent in-flight RPC calls. Anvil forks fetch state from the
    // upstream RPC on-demand, and the upstream (Alchemy free tier here) rate-
    // limits at ~5-10 concurrent. Higher concurrency causes HTTP 429.
    stream::iter(futures).buffer_unordered(8).collect::<Vec<_>>().await
}

/// Simulate the full MPO DAG (all raw per-pool δ instructions in one unlock())
/// via `eth_call`. Returns the profit reported by the router. Errors include
/// the router's `CycleUnprofitable`, `V2SwapFailed`, `V3SwapFailed`, or
/// `InsufficientProfit` revert data — those are the most useful diagnostics.
pub(crate) async fn simulate_mpo_dag_onchain<P: Provider + Clone + 'static>(
    provider: &P,
    router: Address,
    raw_instructions: &[TradeInstruction],
    pools: &[arlanda::pool::AnyPool],
    pool_info: &HashMap<Address, (DexType, u32)>,
    profit_token: TokenId,
    min_profit: U256,
) -> Result<U256, ArlandaError> {
    let router_code_len = contract_code_len(provider, router).await?;
    if router_code_len == 0 {
        return Err(ArlandaError::InvalidState(format!(
            "router {:?} has no code at the current RPC endpoint",
            router
        )));
    }

    let block = provider
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
        .await
        .map_err(|e| ArlandaError::RpcError(format!("get_block failed: {}", e)))?
        .ok_or_else(|| ArlandaError::RpcError("block not found".into()))?;
    let block_ts: u64 = block.header.timestamp;
    let deadline = block_ts + 86400;

    // Refine amounts via on-chain quotes so the running-balance scheduler in
    // encode_mpo_dag uses realistic numbers (not the in-memory optimistic ones).
    let refined = refine_mpo_amounts(raw_instructions, pools, provider).await;
    tracing::info!("refine_mpo_amounts: refined {} instructions via on-chain quotes", refined.len());

    let v4_keys = build_v4_keys(pools);
    let data = encode_mpo_dag(&refined, pool_info, &v4_keys, deadline, profit_token, min_profit)
        .ok_or_else(|| ArlandaError::InvalidState("encode_mpo_dag failed (empty/unschedulable instructions)".to_string()))?;

    let tx = TransactionRequest {
        to: Some(TxKind::Call(router)),
        input: TransactionInput::new(data.into()),
        gas: Some(30_000_000), // larger budget — DAG may have many legs
        ..Default::default()
    };

    let result: Bytes = provider
        .call(tx).block(BlockId::latest())
        .await
        .map_err(|e| ArlandaError::RpcError(format!("eth_call failed: {}", e)))?;

    let profit: U256 = IArbitrageRouter::multicallCall::abi_decode_returns(&result)
        .map_err(|e| ArlandaError::RpcError(format!("decode returns failed: {}", e)))?;

    Ok(profit)
}
