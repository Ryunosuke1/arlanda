//! Long-running operating modes for the arbitrage binary.
//!
//! Extracted verbatim from `main.rs` (behaviour-preserving relocation). Owns the
//! WebSocket log-subscription mode (`run_ws_mode`), the background route-updater
//! loop (`run_background_mode`), and the on-chain diagnostics + optional-submit
//! dispatch (`run_onchain_diagnostics`). Encoders live in [`crate::bin_encoding`];
//! the submit/simulate helpers live in [`crate::bin_submit`].

use crate::bin_encoding::*;
use crate::bin_submit::*;
use arlanda::{Chain, Engine, TradeInstruction};
use arlanda::pool::DexType;
use arlanda::token_id::TokenId;
use alloy::primitives::{Address, U256};
use alloy::providers::Provider;

/// Confirm-validation counters for the WS resident loop (frequency is the
/// cost knob once the cooldown is gone, so it is always logged on skips and
/// numbered on every confirm).
#[derive(Default)]
struct ConfirmStats {
    started: std::sync::atomic::AtomicU64,
    completed: std::sync::atomic::AtomicU64,
    skipped_in_flight: std::sync::atomic::AtomicU64,
}

/// Repeat-ALERT suppression for the resident loop. A fossil-pool
/// distortion validates net>0 on every CONFIRM round for hours
/// (observed on Monad: 2,651 identical ALERTs in ~2h), which floods
/// the log and buries any genuinely new candidate. The same cycle
/// (ordered pool/token legs, amounts ignored) alerts at most once
/// per `ALERT_COOLDOWN_SECS` (default 3600; 0 disables) unless its
/// best_net moves by more than 10% since the last alert. Validation
/// itself is unaffected — only the ALERT line is suppressed, and the
/// CONFIRM line still reports best_net every round.
#[derive(Default)]
struct AlertDedup {
    last: std::sync::Mutex<std::collections::HashMap<Vec<(Address, TokenId, TokenId)>, (std::time::Instant, U256)>>,
}

impl AlertDedup {
    /// True when this report should emit an ALERT line.
    fn should_alert(&self, cycles: &[Vec<TradeInstruction>], best_net: U256) -> bool {
        let cooldown = std::time::Duration::from_secs(
            std::env::var("ALERT_COOLDOWN_SECS").ok()
                .and_then(|s| s.parse().ok()).unwrap_or(3600),
        );
        if cooldown.is_zero() || cycles.is_empty() { return true; }
        // Signature of the best (first, net-sorted) cycle.
        let sig: Vec<(Address, TokenId, TokenId)> = cycles[0].iter()
            .map(|l| (l.pool_id, l.token_in, l.token_out)).collect();
        let mut last = self.last.lock().unwrap();
        if let Some((at, prev_net)) = last.get(&sig) {
            let moved = best_net.max(*prev_net) * U256::from(10)
                > best_net.min(*prev_net) * U256::from(11);
            if at.elapsed() < cooldown && !moved { return false; }
        }
        last.insert(sig, (std::time::Instant::now(), best_net));
        true
    }
}

/// `WS_SUB=1` mode: spawn a real-time Sync/Swap subscription that keeps the
/// engine's cached topology fresh via push, then solve on the live topology for
/// a few ticks without per-call refresh.
pub(crate) async fn run_ws_mode<P: Provider + Clone + Send + core::marker::Sync + 'static>(
    engine: Engine<P>,
    chain: Chain,
    profit_token: TokenId,
) {
    use std::sync::Arc;
    use std::time::Duration;

    // Endpoint list: WS_RPC_URLS (comma-separated) rotates on (re)connect;
    // legacy WS_RPC_URL / localhost default preserved. Connect + subscribe
    // (with failover) happens inside spawn_log_subscription, which owns the
    // list so reconnects can switch providers.
    let ws_urls = arlanda::resolve_ws_urls();
    let ticks: u64 = std::env::var("WS_TICKS").ok().and_then(|s| s.parse().ok()).unwrap_or(5);
    // Tick interval: WS_TICK_MS (sub-second capable) wins over WS_TICK_SECS.
    let tick_interval = std::env::var("WS_TICK_MS").ok().and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or_else(|| Duration::from_secs(
            std::env::var("WS_TICK_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(3),
        ));

    // Log scheme+host only: WS URLs routinely embed the API key in the path.
    let ws_hosts: Vec<String> = ws_urls
        .iter()
        .enumerate()
        .map(|(i, u)| format!("{}/{} {}", i + 1, ws_urls.len(), arlanda::redact_endpoint(u)))
        .collect();
    println!("\n=== WebSocket log-subscription mode: {} ===", ws_hosts.join(", "));

    let engine = Arc::new(engine);
    let _sub = match engine.clone().spawn_log_subscription(ws_urls, chain, profit_token).await {
        Ok(handle) => handle,
        Err(e) => { eprintln!("spawn_log_subscription failed: {}", e); return; }
    };
    println!("WS subscription spawned; topology now push-updated. Solving on live topology...");

    // Per-tick mode:
    //  - default: ANALYTIC fast-tick (~40 ms) — loop-solver + closed-form analytic
    //    on the live (push-updated) topology, NO on-chain validation. On ZKsync the
    //    Quoter validation is ~110 s/tick of serial eth_calls; the analytic is the
    //    detection signal (MEMPOOL_BACKRUN pattern). Monitor-only.
    //  - WS_FULL_VALIDATE=1: old behavior (full validated route per tick).
    //  - WS_CONFIRM_USD=<n>: in fast mode, run ONE full validation to confirm a tick
    //    whose analytic NET (gas-deducted) best clears $n (so you pay the ~110 s only on a real hit).
    let full_validate = std::env::var("WS_FULL_VALIDATE").map(|v| v == "1" || v == "true").unwrap_or(false);
    let confirm_usd: f64 = std::env::var("WS_CONFIRM_USD").ok().and_then(|s| s.parse().ok()).unwrap_or(f64::INFINITY);
    // Resident operation (WS_TICKS=0 = run until killed): analytic ticks are
    // cheap but their best-profit figure is a within-tick upper bound, so a
    // phantom can clear WS_CONFIRM_USD every tick. There is NO confirm
    // cooldown by default (user direction 2026-12-20: catch ~1-minute
    // distortions; the revm validation itself is the phantom filter).
    // WS_CONFIRM_COOLDOWN_SECS remains as an opt-in throttle. Overlap is
    // prevented instead: at most one validation (confirm or periodic full)
    // runs at a time, analytic ticks keep flowing while it runs, and
    // triggers that arrive during a validation are skipped and counted.
    // WS_FULL_VALIDATE_EVERY_TICKS additionally forces a periodic full
    // validation regardless of the analytic signal, so depth-ranked
    // candidates below the analytic winner still get validated.
    let confirm_cooldown = Duration::from_secs(
        std::env::var("WS_CONFIRM_COOLDOWN_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(0),
    );
    let full_every: u64 = std::env::var("WS_FULL_VALIDATE_EVERY_TICKS")
        .ok().and_then(|s| s.parse().ok()).unwrap_or(0);
    println!(
        "tick mode: {} (WS_FULL_VALIDATE={}, WS_CONFIRM_USD={}, confirm_cooldown={:?}, tick_interval={:?}, full_every_ticks={}, ticks={})",
        if full_validate { "FULL-VALIDATE" } else { "ANALYTIC fast-tick" },
        full_validate, if confirm_usd.is_finite() { format!("${:.2}", confirm_usd) } else { "off".into() },
        confirm_cooldown, tick_interval, full_every,
        if ticks == 0 { "infinite".to_string() } else { ticks.to_string() }
    );

    // EraVM sidecar for exact on-hit confirmation — spawned lazily on the first
    // analytic hit that clears WS_CONFIRM_USD, then reused (warm fork) across ticks.
    let eravm_bin = arlanda::eravm_client::EravmClient::default_bin();
    let mut eravm: Option<arlanda::eravm_client::EravmClient> = None;
    let mut warned_no_validator = false;

    let mut last_confirm: Option<std::time::Instant> = None;
    // One validation at a time (confirm or periodic full). Confirm runs in a
    // spawned task so analytic ticks are not blocked behind a multi-second
    // revm validation; triggers during a validation are skipped + counted.
    let validation_in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let confirm_stats = Arc::new(ConfirmStats::default());
    let alert_dedup = Arc::new(AlertDedup::default());
    let mut i: u64 = 0;
    loop {
        i += 1;
        if ticks > 0 && i > ticks { break; }
        let started = std::time::Instant::now();
        let periodic_full = full_every > 0 && i % full_every == 0;
        if (full_validate || periodic_full)
            && validation_in_flight.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            // A confirm validation is still running; do not stack a second
            // validation on the revm cache. Next periodic tick retries.
            confirm_stats.skipped_in_flight.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            println!("Tick {}: full validation skipped (validation in flight)", i);
        } else if full_validate || periodic_full {
            match engine.find_best_route_async(chain, profit_token).await {
                Ok(report) => {
                    println!(
                        "Tick {}: validated in {:?} (no refresh — WS-driven), cycles={}, est_profit={}",
                        i, started.elapsed(), report.instructions.len(), report.estimated_net_profit
                    );
                    if !report.estimated_net_profit.is_zero()
                        && alert_dedup.should_alert(&report.instructions, report.best_net_profit)
                    {
                        // Greppable resident-watch alert. This is a validated
                        // net>0 candidate, NOT yet a hand-verified opportunity:
                        // fossil/transfer-tax cycles must be excluded by hand.
                        // est_net_profit sums independently validated cycles that
                        // can share pools (not simultaneously realizable); report
                        // on best_net, the single-cycle upper bound.
                        println!(
                            "ALERT net_candidate chain={:?} profit_token={:?} cycles={} est_net_profit={} best_net={} tick={}",
                            chain, profit_token, report.instructions.len(),
                            report.estimated_net_profit, report.best_net_profit, i
                        );
                        for (ci, cycle) in report.instructions.iter().enumerate() {
                            let legs: Vec<String> = cycle.iter()
                                .map(|l| format!("{:?}:{:?}->{:?} in={} out={}",
                                    l.pool_id, l.token_in, l.token_out, l.amount_in, l.amount_out))
                                .collect();
                            println!("ALERT cycle {} legs: {}", ci, legs.join(" | "));
                        }
                    }
                }
                Err(e) => println!("Tick {}: {} (in {:?})", i, e, started.elapsed()),
            }
            validation_in_flight.store(false, std::sync::atomic::Ordering::SeqCst);
        } else {
            let t = engine.analytic_tick(chain, profit_token).await;
            // Chain-correct USD: scale by the profit token's real decimals (18 WETH,
            // 6 USDC) and a price (PROFIT_TOKEN_USD env, else $1 for ≤8-dec stable
            // bases / $3000 for 18-dec ETH-like). Without this, a USDC-base chain
            // (Arc) shows $0.00 and the confirm never fires.
            let price = std::env::var("PROFIT_TOKEN_USD").ok().and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(if t.profit_token_decimals <= 8 { 1.0 } else { 3000.0 });
            // Confirm trigger is NET of estimated gas (fees already inside
            // the analytic figure): at a $0.1 threshold, gross would fire
            // on cycles gas alone makes unprofitable.
            let scale = price / 10f64.powi(t.profit_token_decimals as i32);
            let usd = t.best_profit_wei * scale;
            let net_usd = t.best_net_profit_wei * scale;
            println!(
                "Tick {}: ANALYTIC best=${:.2} net=${:.2} (gas ${:.4} @ {} wei/gas, {}-leg) | {} cycles, {} profitable, {} net-profitable | {:?}",
                i, usd, net_usd, t.best_gas_cost_wei * scale, t.gas_price_wei,
                t.best_cycle_len, t.n_cycles, t.n_profitable, t.n_net_profitable, started.elapsed()
            );
            let cooldown_ok = last_confirm
                .map(|t0| t0.elapsed() >= confirm_cooldown)
                .unwrap_or(true);
            if net_usd >= confirm_usd && !t.best_cycle.is_empty() && cooldown_ok {
                if validation_in_flight.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let skipped = confirm_stats.skipped_in_flight
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    println!(
                        "   ↳ CONFIRM skipped (validation in flight; skipped_total={}, confirms_total={})",
                        skipped,
                        confirm_stats.started.load(std::sync::atomic::Ordering::Relaxed),
                    );
                } else if engine.has_revm_validator() {
                    // EVM chain: confirm in-process via revm, spawned so the
                    // analytic tick loop keeps sampling while validation runs
                    // (a ~1-minute distortion must not hide behind one
                    // multi-second validation). The in-flight flag bounds
                    // concurrency to one validation; revm itself is the
                    // phantom filter, so no cooldown is needed.
                    last_confirm = Some(std::time::Instant::now());
                    let n = confirm_stats.started
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    let engine_c = engine.clone();
                    let in_flight_c = validation_in_flight.clone();
                    let stats_c = confirm_stats.clone();
                    let dedup_c = alert_dedup.clone();
                    let tick_no = i;
                    tokio::spawn(async move {
                        let c0 = std::time::Instant::now();
                        match engine_c.find_best_route_async(chain, profit_token).await {
                            Ok(r) => {
                                println!(
                                    "   ↳ CONFIRM #{} (revm in-process, ${:.2}+ analytic net, tick {}): validated cycles={} est_profit={} best_net={} in {:?}",
                                    n, confirm_usd, tick_no, r.instructions.len(),
                                    r.estimated_net_profit, r.best_net_profit, c0.elapsed()
                                );
                                if !r.estimated_net_profit.is_zero()
                                    && dedup_c.should_alert(&r.instructions, r.best_net_profit)
                                {
                                    println!(
                                        "ALERT net_candidate chain={:?} profit_token={:?} cycles={} est_net_profit={} best_net={} tick={} via=confirm",
                                        chain, profit_token, r.instructions.len(),
                                        r.estimated_net_profit, r.best_net_profit, tick_no
                                    );
                                }
                            }
                            Err(e) => println!("   ↳ CONFIRM #{} (revm, tick {}): {} in {:?}", n, tick_no, e, c0.elapsed()),
                        }
                        stats_c.completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        in_flight_c.store(false, std::sync::atomic::Ordering::SeqCst);
                    });
                } else if chain != Chain::Zksync {
                    // EVM chain but no revm validator configured: CONFIRM
                    // cannot validate anything. Falling through to the EraVM
                    // sidecar here (the old behaviour) produced a misleading
                    // "sidecar spawn failed" on e.g. Unichain and silently
                    // skipped every validation. Say so once, with the fix.
                    if !warned_no_validator {
                        warned_no_validator = true;
                        eprintln!(
                            "   ↳ CONFIRM skipped: no revm validator on {:?} — analytic hits are NOT being validated. \
                             Set REVM_SIM=1 with RPC_URL set and run from the repo root \
                             (router artifact contracts/out/ArbitrageRouter.sol/ArbitrageRouter.json must resolve); \
                             check the startup log for \"REVM_SIM enabled\".",
                            chain
                        );
                    }
                    confirm_stats.completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    validation_in_flight.store(false, std::sync::atomic::Ordering::SeqCst);
                } else {
                    // ZKsync (zkEVM, no revm): confirm via the out-of-process
                    // EraVM sidecar, inline under the in-flight guard (the
                    // sidecar client is &mut and not spawnable as-is).
                    last_confirm = Some(std::time::Instant::now());
                    confirm_stats.started.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let c0 = std::time::Instant::now();
                    if eravm.is_none() {
                        match arlanda::eravm_client::EravmClient::spawn(&eravm_bin).await {
                            Ok(cl) => eravm = Some(cl),
                            Err(e) => eprintln!(
                                "   ↳ CONFIRM: eravm sidecar spawn failed ({}); set ERAVM_VALIDATOR_BIN to the built binary",
                                e
                            ),
                        }
                    }
                    if let Some(cl) = eravm.as_mut() {
                        let block = engine.current_block().await;
                        match engine.confirm_cycle_via_sidecar(&t.best_cycle, cl, block, &[]).await {
                            Some((inp, out)) => {
                                let profit = out.saturating_sub(inp);
                                let pusd = arlanda::pool::u256_to_f64(profit)
                                    / 10f64.powi(t.profit_token_decimals as i32) * price;
                                println!(
                                    "   ↳ CONFIRM (EraVM sidecar, ${:.2}+ analytic net): in={} out={} REAL profit={} base-units (~${:.2}) in {:?}",
                                    confirm_usd, inp, out, profit, pusd, c0.elapsed()
                                );
                            }
                            None => println!(
                                "   ↳ CONFIRM (EraVM sidecar): cycle reverted / unquotable in {:?}",
                                c0.elapsed()
                            ),
                        }
                    }
                    confirm_stats.completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    validation_in_flight.store(false, std::sync::atomic::Ordering::SeqCst);
                }
            }
        }
        tokio::time::sleep(tick_interval).await;
    }
    println!("WS demo finished (subscription aborted on drop).");
}

/// `BG_ROUTE_LOOP=1` mode: run the periodic background refresh loop and sample
/// the cached snapshot for a few ticks (the hot-loop read pattern).
pub(crate) async fn run_background_mode<P: Provider + Clone + Send + core::marker::Sync + 'static>(
    engine: Engine<P>,
    chain: Chain,
    profit_token: TokenId,
) {
    use std::time::Duration;
    let interval_secs: u64 = std::env::var("BG_ROUTE_INTERVAL_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
    let ticks: u64 = std::env::var("BG_ROUTE_TICKS").ok().and_then(|s| s.parse().ok()).unwrap_or(3);

    println!("\n=== Background route updater: interval={}s, observe {} ticks ===", interval_secs, ticks);

    let finder = arlanda::BackgroundRouteFinder::new(engine, chain, profit_token, Duration::from_secs(interval_secs));

    let t0 = std::time::Instant::now();
    match finder.wait_for_first(Duration::from_secs(600)).await {
        Some(snap) => println!(
            "First snapshot #{}: cycles={}, est_profit={}, arrived after {:?}",
            snap.generation, snap.report.instructions.len(), snap.report.estimated_net_profit, t0.elapsed()
        ),
        None => { println!("WARN: first snapshot didn't arrive in 300s"); return; }
    }

    // BG_ROUTE_TICKS=0 = observe forever (resident watch). Each snapshot is a
    // full validated route (polling refresh, no WS push), so this mode costs
    // one full validation per interval — WS_SUB analytic ticks are cheaper.
    let mut last_alerted_generation = 0u64;
    let mut i: u64 = 0;
    loop {
        i += 1;
        if ticks > 0 && i > ticks { break; }
        tokio::time::sleep(Duration::from_secs(interval_secs)).await;
        match finder.latest().await {
            Some(snap) => {
                println!(
                    "Tick {}: latest snapshot #{} (computed {:?} ago), cycles={}, est_profit={}",
                    i, snap.generation, snap.computed_at.elapsed(), snap.report.instructions.len(), snap.report.estimated_net_profit
                );
                if !snap.report.estimated_net_profit.is_zero()
                    && snap.generation != last_alerted_generation
                {
                    last_alerted_generation = snap.generation;
                    println!(
                        "ALERT net_candidate chain={:?} profit_token={:?} cycles={} est_net_profit={} best_net={} generation={} via=bg_route_loop",
                        chain, profit_token, snap.report.instructions.len(),
                        snap.report.estimated_net_profit, snap.report.best_net_profit, snap.generation
                    );
                }
            }
            None => println!("Tick {}: no snapshot available", i),
        }
    }
    println!("Background updater demo finished (cache dropped, task aborted).");
}

/// Demo/inspection-only on-chain simulations (gated on `ARBITRAGE_ROUTER`):
/// per-cycle eth_call profit, component-split vs all-merged comparison, optional
/// real submission (`SUBMIT_TX=1`), and the experimental MPO-DAG path. This is a
/// harness for the V4 router on Ethereum-family chains; it does not run the
/// active chain's real execution (that happens before this is called).
pub(crate) async fn run_onchain_diagnostics<P: Provider + Clone + 'static>(
    provider_for_tx: &P,
    report: &arlanda::RouteReport,
) {
            // --- Debug: print pool_info for all cycles ---
            println!("\n--- Pool Info Diagnostic ---");
            for (i, cycle) in report.instructions.iter().enumerate() {
                println!("Cycle {}: {} steps", i, cycle.len());
                for (j, step) in cycle.iter().enumerate() {
                    let (dex_type, fee_bps) = report.pool_info
                        .get(&step.pool_id).copied()
                        .unwrap_or_else(|| {
                            eprintln!("WARN: cycle {} step {} pool {:?} not in pool_info", i, j, step.pool_id);
                            (DexType::UniswapV2, 0)
                        });
                    println!("  Step {}: pool={:?} dex_type={:?} fee_bps={} tokens={}→{}", j, step.pool_id, dex_type, fee_bps, step.token_in, step.token_out);
                }
            }

            // --- On-chain simulation via eth_call ---
            if let Some(router_addr) = resolve_arbitrage_router() {
                println!("\n--- On-chain simulation (eth_call) ---");
                println!("Router contract: {:?}", router_addr);

                match contract_code_len(&provider_for_tx, router_addr).await {
                    Ok(0) => {
                        println!("WARN: router has no deployed code on the current RPC endpoint");
                        println!("WARN: if this is a blank local anvil node, fork or seed mainnet state before running eth_call");
                    }
                    Ok(len) => {
                        println!("Router code size: {} bytes", len);
                    }
                    Err(e) => {
                        println!("WARN: could not inspect router code: {}", e);
                    }
                }

                let min_profit = U256::from(1_000_000_000_000_000u128); // 0.001 ETH floor

                let pool_info = &report.pool_info;
                let v4_keys = build_v4_keys(&report.pools);
                for (i, cycle) in report.instructions.iter().enumerate() {
                    match simulate_cycle_onchain(
                        &provider_for_tx,
                        router_addr,
                        cycle,
                        pool_info,
                        &v4_keys,
                        report.profit_token,
                        min_profit,
                    )
                    .await
                    {
                        Ok(profit) => {
                            println!(
                                "Cycle {}: on-chain profit = {} (estimated = {})",
                                i, profit, report.estimated_net_profit
                            );
                            if profit > U256::ZERO {
                                println!("  => PROFITABLE! Ready for submission.");
                                // TODO: Replace eth_call with eth_sendRawTransaction:
                                //   1. Sign the tx with a local wallet
                                //   2. provider.send_transaction(tx).await?;
                                //   3. monitor receipt
                            } else {
                                println!("  => Not profitable on-chain.");
                            }
                        }
                        Err(e) => {
                            println!("Cycle {}: eth_call failed: {}", i, e);
                        }
                    }
                }

                // --- Component-split execution: ---
                // Group cycles by shared intermediate tokens; each component
                // becomes ONE tx (merged inside), but components run in
                // SEPARATE txs (independent atomicity, partial profit OK).
                // Recommended by MEV best practice: submit as flashbots bundle
                // for same-block atomicity across the independent txs.
                let components = partition_cycles_by_component(&report.instructions, report.profit_token);
                println!(
                    "\n--- Component-split simulation: {} cycles → {} component tx(s) ---",
                    report.instructions.len(),
                    components.len()
                );
                let mut total_split_profit = U256::ZERO;
                let mut successful = 0usize;
                for (i, comp) in components.iter().enumerate() {
                    let comp_cycles: Vec<Vec<TradeInstruction>> = comp
                        .iter()
                        .map(|&idx| report.instructions[idx].clone())
                        .collect();
                    match simulate_merged_cycles_onchain(
                        &provider_for_tx,
                        router_addr,
                        &comp_cycles,
                        pool_info,
                        &v4_keys,
                        report.profit_token,
                        U256::ZERO,
                    )
                    .await
                    {
                        Ok(profit) if profit > U256::ZERO => {
                            println!(
                                "  Component {} ({} cycles, indices {:?}): profit = {} ✓",
                                i, comp.len(), comp, profit
                            );
                            total_split_profit = total_split_profit.saturating_add(profit);
                            successful += 1;
                        }
                        Ok(_) => {
                            println!("  Component {} ({} cycles): not profitable", i, comp.len());
                        }
                        Err(e) => {
                            println!("  Component {} ({} cycles): revert: {}", i, comp.len(), e);
                        }
                    }
                }
                println!(
                    "Component-split total profit: {} ({}/{} components succeeded)",
                    total_split_profit, successful, components.len()
                );

                // --- All-merged execution (for comparison): one tx covers everything ---
                // High gas-efficiency when all cycles succeed, but ONE failure
                // reverts the whole thing — losing every cycle's profit.
                println!("\n--- All-merged simulation (single unlock for all cycles) ---");
                match simulate_merged_cycles_onchain(
                    &provider_for_tx,
                    router_addr,
                    &report.instructions,
                    pool_info,
                    &v4_keys,
                    report.profit_token,
                    U256::ZERO,
                )
                .await
                {
                    Ok(profit) => {
                        println!(
                            "All-merged: on-chain profit = {} (cycles merged = {})",
                            profit,
                            report.instructions.len()
                        );
                    }
                    Err(e) => {
                        println!("All-merged: eth_call failed: {}", e);
                    }
                }

                // --- Raw submission (component-split) ---
                // Set SUBMIT_TX=1 to actually send transactions (not just eth_call).
                // SUBMIT_FROM (default = anvil dev account 0xf39Fd6...) is the sender.
                // On anvil with `--auto-impersonate` or unlocked accounts, no signing
                // wallet is needed; on production RPC, attach a signer to provider.
                if std::env::var("SUBMIT_TX").is_ok() {
                    let from: Address = std::env::var("SUBMIT_FROM")
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or_else(|| {
                            "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266".parse().unwrap()
                        });

                    println!("\n--- Raw submission: component-split → {} txs from {} ---",
                        components.len(), from);

                    // EVM-only balance read: recover the raw profit-token address.
                    let profit_token_addr = match report.profit_token.as_evm() {
                        Ok(a) => a,
                        Err(e) => { eprintln!("Raw submission: non-EVM profit token: {e}; aborting"); return; }
                    };

                    // Read pre-submission profit_token balance to measure profit precisely.
                    let pre_balance = match read_erc20_balance(&provider_for_tx, profit_token_addr, from).await {
                        Ok(b) => b,
                        Err(e) => {
                            println!("pre-submission balance read failed: {}", e);
                            U256::ZERO
                        }
                    };
                    println!("Pre-submission balance({}) = {}", report.profit_token, pre_balance);

                    let mut total_submitted = 0usize;
                    let mut total_succeeded = 0usize;
                    for (i, comp) in components.iter().enumerate() {
                        let comp_cycles: Vec<Vec<TradeInstruction>> = comp
                            .iter()
                            .map(|&idx| report.instructions[idx].clone())
                            .collect();
                        total_submitted += 1;
                        match submit_merged_cycles_tx(
                            &provider_for_tx,
                            router_addr,
                            from,
                            &comp_cycles,
                            pool_info,
                            &v4_keys,
                            report.profit_token,
                            U256::ZERO,
                        )
                        .await
                        {
                            Ok(hash) => {
                                println!("  Component {} ({} cycles): submitted tx {:?}", i, comp.len(), hash);
                                total_succeeded += 1;
                            }
                            Err(e) => {
                                println!("  Component {} ({} cycles): submission failed: {}", i, comp.len(), e);
                            }
                        }
                    }

                    // Post-submission balance — actual profit landed in `from`.
                    let post_balance = match read_erc20_balance(&provider_for_tx, profit_token_addr, from).await {
                        Ok(b) => b,
                        Err(_) => U256::ZERO,
                    };
                    let net = post_balance.saturating_sub(pre_balance);
                    println!(
                        "Post-submission balance({}) = {} (delta = +{})",
                        report.profit_token, post_balance, net
                    );
                    println!(
                        "Submission summary: {}/{} component txs succeeded, realized profit = {} wei",
                        total_succeeded, total_submitted, net
                    );
                } else {
                    println!("\n[skip] Set SUBMIT_TX=1 to actually submit (current mode is eth_call simulation only)");
                }

                // --- MPO direct execution (experimental) ---
                // Encode ALL raw per-pool δ instructions as one multicall.
                // STRUCTURAL LIMITATION on V4-only: V4 PoolManager doesn't hold
                // arbitrary altcoins, so non-WETH TAKEs would need other flash
                // sources (Balancer Vault / AAVE). Without them, dropping
                // unfilllable-input swaps breaks the WETH-producing chain and
                // CycleUnprofitable is the expected outcome. The component-split
                // path above is the practical V4-only equivalent.
                //
                // Set MPO_DAG_EXPERIMENT=1 to still simulate (mostly for
                // observing how many instructions can be scheduled).
                if std::env::var("MPO_DAG_EXPERIMENT").is_ok() {
                    println!(
                        "\n--- MPO direct simulation (experimental) — raw={} cycle-legs={} ---",
                        report.raw_mpo_instructions.len(),
                        report.instructions.iter().map(|c| c.len()).sum::<usize>()
                    );
                    match simulate_mpo_dag_onchain(
                        provider_for_tx,
                        router_addr,
                        &report.raw_mpo_instructions,
                        &report.pools,
                        pool_info,
                        report.profit_token,
                        U256::ZERO,
                    )
                    .await
                    {
                        Ok(profit) => println!("MPO DAG: profit = {}", profit),
                        Err(e) => println!(
                            "MPO DAG: eth_call failed (expected on V4-only — see component-split above): {}",
                            e
                        ),
                    }
                } else {
                    tracing::debug!(
                        "Skipping MPO DAG simulation (set MPO_DAG_EXPERIMENT=1 to enable)"
                    );
                }
            } else {
                println!("\nTip: Set ARBITRAGE_ROUTER=<contract_address> to simulate on-chain via eth_call");
            }
}

