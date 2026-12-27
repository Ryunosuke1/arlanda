//! Solana adapter simulation measurement (unit 4 proof harness).
//!
//! - Discovery: Raydium standard/CLMM + Orca + JitoSOL leg counts.
//! - Solver: LoopSolver anchored at wSOL over discovered pools; candidate
//!   count, analytic gross>0 / net-of-fee>0 counts, best cycle. Analytic
//!   gross is a model upper bound (CL single-range, API reserves for CP) —
//!   NOT a claimed opportunity without hand verification.
//! - Jupiter oracle: best single-pool quote vs Jupiter best-route quote for
//!   wSOL<->USDC and the JitoSOL leg; a pool quote above Jupiter flags
//!   stale/wrong state.
//! - Execution proof (only with SOLANA_SIM_PAYER=<base58 pubkey>): builds
//!   an Orca swap tx for that payer and runs simulateTransaction
//!   (sigVerify=false). Nothing is ever broadcast; no key is read.
//!
//! Run: cargo run --no-default-features --example solana_sim_check

use arlanda::loop_solver::{LoopSolver, LoopSolverConfig};
use arlanda::pool::AnyPool;
use arlanda::solana::discovery::{JITOSOL_MINT, USDC_MINT, WSOL_MINT};
use arlanda::solana::pool::{SolanaCurve, SolanaVenue};
use arlanda::solana::tx::{
    build_cycle_tx, build_legacy_tx, create_ata_idempotent_ix, estimate_fee_lamports,
    find_program_address, orca_swap_ix, orca_swap_v2_ix, programs, raydium_cpmm_swap_ix,
    set_compute_unit_limit_ix, stake_pool_deposit_sol_ix, sync_native_ix, system_transfer_ix,
    CycleLeg, DEFAULT_CU_LIMIT, MAX_TX_BYTES,
};
use arlanda::solana::{discover_solana, JupiterOracle, SolanaDiscoveryConfig, SolanaRpc};
use arlanda::token_id::{base58_encode, parse_pubkey, TokenId};
use arlanda::tx_decomposer::analytic_optimal_input_indexed;

fn short(mint: &[u8; 32]) -> String {
    let s = base58_encode(mint);
    format!("{}…{}", &s[..4], &s[s.len() - 4..])
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();
    let rpc = SolanaRpc::from_env();
    let cfg = SolanaDiscoveryConfig::from_env();
    println!("discovering (raydium_pages={} orca_limit={})...", cfg.raydium_pages, cfg.orca_limit);
    let (pools, stats) = discover_solana(&rpc, &cfg).await.expect("discovery");
    println!(
        "discovery: total={} raydium_standard={} raydium_clmm={} orca={} lst={} skipped_below_tvl={} skipped_no_state={} (min_tvl=${})",
        pools.len(),
        stats.raydium_standard,
        stats.raydium_clmm,
        stats.orca,
        stats.lst,
        stats.skipped_below_tvl,
        stats.skipped_no_state,
        cfg.min_tvl_usd
    );
    // Mirror the engine liquidity floor (CL active L >= 1e12) so dust-L
    // degenerate-spot pools do not fill the candidate cap with phantoms.
    let pools: Vec<AnyPool> = pools
        .into_iter()
        .filter(|p| match p {
            AnyPool::Solana(sp) => match sp.curve {
                SolanaCurve::Concentrated { liquidity, .. } => liquidity >= 1_000_000_000_000,
                _ => true,
            },
            _ => true,
        })
        .collect();
    println!("pools after CL liquidity floor: {}", pools.len());
    let solana_pools: Vec<_> = pools
        .iter()
        .filter_map(|p| match p {
            AnyPool::Solana(sp) => Some(sp),
            _ => None,
        })
        .collect();
    let mut tokens = std::collections::HashSet::new();
    for p in &solana_pools {
        tokens.insert(p.mint_a);
        tokens.insert(p.mint_b);
    }
    println!("distinct mints: {}", tokens.len());
    if let Some(lst) = solana_pools.iter().find(|p| p.venue == SolanaVenue::StakePoolLst) {
        if let SolanaCurve::Linear { rate01, cap_in_a } = lst.curve {
            println!(
                "jitosol leg: rate={:.6} JitoSOL/SOL (SOL per JitoSOL {:.6}) cap={} lamports",
                rate01,
                1.0 / rate01,
                cap_in_a
            );
        }
    }

    // ── solver measurement ──────────────────────────────────────────────
    let wsol = TokenId::solana_base58(WSOL_MINT).unwrap();
    let usdc = TokenId::solana_base58(USDC_MINT).unwrap();
    let solver_cfg = LoopSolverConfig { max_hops: 4, max_candidates: 1024, search_budget: 500_000 };
    println!("solving...");
    let sol = LoopSolver::new(&pools, wsol, solver_cfg)
        .with_additional_profit_tokens(vec![usdc])
        .solve();
    let fee_lamports = estimate_fee_lamports(DEFAULT_CU_LIMIT, 0) as f64;
    let pools_by_id: std::collections::HashMap<_, _> =
        pools.iter().map(|p| (p.metadata().id, p)).collect();
    let (mut n_gross, mut n_net) = (0usize, 0usize);
    let mut best: Option<(f64, f64, usize, Vec<String>)> = None; // gross, net, legs, desc
    let mut best_cycle: Option<(Vec<arlanda::solver::TradeInstruction>, u64)> = None;
    for (cycle, anchor) in sol.cycles.iter().zip(&sol.anchors) {
        if *anchor != wsol {
            continue;
        }
        if let Some((x, gross)) = analytic_optimal_input_indexed(cycle, &pools_by_id) {
            if gross > 0.0 {
                n_gross += 1;
            }
            let net = gross - fee_lamports;
            if net > 0.0 {
                n_net += 1;
            }
            if best.as_ref().is_none_or(|(g, _, _, _)| gross > *g) {
                let desc = cycle
                    .iter()
                    .map(|leg| {
                        let venue = pools_by_id
                            .get(&leg.pool_id)
                            .map(|p| format!("{:?}", p.metadata().dex_type))
                            .unwrap_or_default();
                        format!(
                            "{} {}->{}",
                            venue,
                            short(&leg.token_in.as_solana().unwrap()),
                            short(&leg.token_out.as_solana().unwrap())
                        )
                    })
                    .collect();
                best = Some((gross, net, cycle.len(), desc));
                best_cycle = Some((cycle.clone(), x.to::<u64>()));
            }
        }
    }
    println!(
        "solver (wSOL anchor, hops<=4): candidates={} analytic_gross>0={} net_of_base_fee>0={} (fee={} lamports)",
        sol.cycles.len(),
        n_gross,
        n_net,
        fee_lamports as u64
    );
    if let Some((cycle, x)) = &best_cycle {
        for leg in cycle {
            if let Some(AnyPool::Solana(sp)) = pools_by_id.get(&leg.pool_id) {
                println!(
                    "best cycle leg pool={} venue={:?} tvl=${:.0} fee_ppm={} curve={:?} analytic_input={}",
                    base58_encode(&sp.id), sp.venue, sp.tvl_usd, sp.fee_ppm, sp.curve, x
                );
            }
        }
    }
    if let Some((gross, net, legs, desc)) = &best {
        println!(
            "best analytic cycle: legs={} gross={:.1} lamports net={:.1} lamports [{}] (model upper bound, hand-unverified)",
            legs,
            gross,
            net,
            desc.join(" | ")
        );
    }

    // ── Jupiter oracle cross-check ──────────────────────────────────────
    let jup = JupiterOracle::from_env();
    let wsol_mint = parse_pubkey(WSOL_MINT).unwrap();
    let usdc_mint = parse_pubkey(USDC_MINT).unwrap();
    let jitosol_mint = parse_pubkey(JITOSOL_MINT).unwrap();
    for (label, in_mint, out_mint, amount) in [
        ("1 SOL -> USDC", wsol_mint, usdc_mint, 1_000_000_000u64),
        ("100 USDC -> SOL", usdc_mint, wsol_mint, 100_000_000u64),
        ("1 SOL -> JitoSOL", wsol_mint, jitosol_mint, 1_000_000_000u64),
        ("1 JitoSOL -> SOL", jitosol_mint, wsol_mint, 1_000_000_000u64),
    ] {
        // Best single discovered-pool quote for the same pair/size.
        let mut best_pool: Option<(u128, SolanaVenue)> = None;
        let mut best_pool_desc = String::new();
        for p in &solana_pools {
            let in_idx = if p.mint_a == in_mint && p.mint_b == out_mint {
                0
            } else if p.mint_b == in_mint && p.mint_a == out_mint {
                1
            } else {
                continue;
            };
            let out = p.quote_out(in_idx, amount as u128);
            if out > 0 && best_pool.is_none_or(|(b, _)| out > b) {
                best_pool = Some((out, p.venue));
                best_pool_desc = format!(
                    "pool={} tvl=${:.0} fee_ppm={} curve={:?}",
                    base58_encode(&p.id),
                    p.tvl_usd,
                    p.fee_ppm,
                    p.curve
                );
            }
        }
        match jup.quote(&in_mint, &out_mint, amount, 50).await {
            Ok(q) => {
                let ratio = best_pool
                    .map(|(b, _)| b as f64 / q.out_amount as f64)
                    .unwrap_or(f64::NAN);
                println!(
                    "oracle {label}: jupiter_out={} route={:?} best_pool_out={} venue={:?} pool/jupiter={:.6}",
                    q.out_amount,
                    q.route_labels,
                    best_pool.map(|(b, _)| b).unwrap_or(0),
                    best_pool.map(|(_, v)| v),
                    ratio
                );
                println!("  best pool: {best_pool_desc}");
            }
            Err(e) => println!("oracle {label}: jupiter quote failed: {e}"),
        }
    }

    // Hand-verification of the best analytic cycle via the Jupiter oracle:
    // chain best-route quotes leg by leg at the analytic input size. If the
    // analytic gross were real, Jupiter's route (which can only do better
    // per leg) would return more than the input. Phantom CL depth shows up
    // here as final << input + gross.
    if let Some((cycle, x)) = &best_cycle {
        let mut amount = *x;
        let mut ok = true;
        for leg in cycle {
            let in_mint = leg.token_in.as_solana().unwrap();
            let out_mint = leg.token_out.as_solana().unwrap();
            match jup.quote(&in_mint, &out_mint, amount, 50).await {
                Ok(q) => {
                    println!(
                        "oracle cycle leg {}->{}: in={} jupiter_out={} route={:?}",
                        short(&in_mint),
                        short(&out_mint),
                        amount,
                        q.out_amount,
                        q.route_labels
                    );
                    amount = q.out_amount;
                }
                Err(e) => {
                    println!("oracle cycle leg failed: {e}");
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            println!(
                "oracle cycle check: input={} final={} delta={} lamports (analytic gross was model upper bound)",
                x,
                amount,
                amount as i128 - *x as i128
            );
        }
    }

    // ── cycle tx size (encoding only, dummy payer) ──────────────────────
    if let Some(orca) = solana_pools
        .iter()
        .filter(|p| p.venue == SolanaVenue::OrcaWhirlpool)
        .max_by(|a, b| a.tvl_usd.partial_cmp(&b.tvl_usd).unwrap())
    {
        let legs = vec![
            CycleLeg { pool: orca, in_idx: 0, amount_in: 1_000_000, min_amount_out: 1 },
            CycleLeg { pool: orca, in_idx: 1, amount_in: 1_000_000, min_amount_out: 1 },
        ];
        match build_cycle_tx(&[9u8; 32], &legs, &[3u8; 32], DEFAULT_CU_LIMIT, 0, true) {
            Ok(tx) => println!(
                "cycle tx encoding: 2-leg Orca cycle = {} bytes (cap {})",
                tx.len(),
                MAX_TX_BYTES
            ),
            Err(e) => println!("cycle tx encoding failed: {e}"),
        }
    }

    // ── execution proof: simulateTransaction (never broadcast) ──────────
    let payer_s = std::env::var("SOLANA_SIM_PAYER").unwrap_or_default();
    if payer_s.trim().is_empty() {
        println!("simulate: SOLANA_SIM_PAYER unset — execution proof skipped");
        return;
    }
    // SOLANA_SIM_PAYER=poolvault: simulation-only proof using the deepest
    // Orca pool's own vaults as token accounts and the pool account as
    // authority/payer (unsigned, sigVerify=false, never broadcast). Proves
    // the swap instruction encoding executes against mainnet state without
    // needing a funded user account or ATA rent.
    if payer_s.trim() == "poolvault" {
        let pool = solana_pools
            .iter()
            .filter(|p| p.venue == SolanaVenue::OrcaWhirlpool && p.vault_a.is_some())
            .max_by(|a, b| a.tvl_usd.partial_cmp(&b.tvl_usd).unwrap())
            .expect("orca pool");
        let amount_in: u64 = 1_000_000;
        let quoted = pool.quote_out(0, amount_in as u128) as u64;
        let min_out = quoted * 95 / 100;
        println!(
            "simulate: poolvault pool={} mints {} / {} tvl=${:.0} amount_in={} quoted_out={} min_out={}",
            base58_encode(&pool.id),
            short(&pool.mint_a),
            short(&pool.mint_b),
            pool.tvl_usd,
            amount_in,
            quoted,
            min_out
        );
        let ixs = vec![
            set_compute_unit_limit_ix(DEFAULT_CU_LIMIT),
            orca_swap_v2_ix(
                pool,
                &pool.id,
                &pool.vault_a.unwrap(),
                &pool.vault_b.unwrap(),
                amount_in,
                min_out,
                true,
            )
            .expect("orca ix"),
        ];
        // Fee payer must be a system-owned account; the pool account is
        // program-owned (InvalidAccountForFee). SOLANA_SIM_FEE_PAYER pays
        // the simulated fee only — unsigned, never broadcast.
        let fee_payer = std::env::var("SOLANA_SIM_FEE_PAYER")
            .ok()
            .and_then(|s| parse_pubkey(s.trim()))
            .unwrap_or(pool.id);
        let blockhash = rpc.get_latest_blockhash().await.expect("blockhash");
        let tx = build_legacy_tx(&fee_payer, &ixs, &blockhash).expect("build tx");
        println!("simulate: tx {} bytes fee_payer={}", tx.len(), short(&fee_payer));
        match rpc.simulate_transaction(&tx).await {
            Ok(sim) => {
                println!(
                    "simulate: slot={} err={:?} units_consumed={:?}",
                    sim.slot, sim.err, sim.units_consumed
                );
                for log in sim.logs.iter().take(25) {
                    println!("  log: {log}");
                }
            }
            Err(e) => println!("simulate: RPC failed: {e}"),
        }
        // Raydium CPMM leg: input from the fee payer's existing token
        // account (USDC ATA), output to an existing vault account of the
        // output mint from another pool (distinct from this pool's vaults —
        // Anchor rejects duplicate mutable accounts, and a real swap's
        // output ATA is likewise distinct). Simulation-only.
        let fee_payer_accounts =
            rpc.get_token_accounts_by_owner(&fee_payer).await.unwrap_or_default();
        let mut cpmm_candidates: Vec<_> = solana_pools
            .iter()
            .filter(|p| {
                p.venue == SolanaVenue::RaydiumCpmm
                    && fee_payer_accounts
                        .iter()
                        .any(|(_, m, amt)| (*m == p.mint_a || *m == p.mint_b) && *amt >= 100)
            })
            .collect();
        cpmm_candidates.sort_by(|a, b| b.tvl_usd.partial_cmp(&a.tvl_usd).unwrap());
        if let Some(cpmm) = cpmm_candidates.first() {
            let mut pool = (**cpmm).clone();
            if let Ok(Some(acct)) = rpc.get_account_info(&pool.id).await {
                if let Some(state) =
                    arlanda::solana::discovery::parse_raydium_cpmm_state(&acct.data)
                {
                    pool.vault_a = Some(state.vault_a);
                    pool.vault_b = Some(state.vault_b);
                    pool.amm_config = Some(state.amm_config);
                    pool.observation = Some(state.observation);
                    pool.token_program_a = Some(state.token_program_a);
                    pool.token_program_b = Some(state.token_program_b);
                    let (input_account, _in_mint, in_balance) = fee_payer_accounts
                        .iter()
                        .find(|(_, m, amt)| (*m == pool.mint_a || *m == pool.mint_b) && *amt >= 100)
                        .map(|(a, m, amt)| (*a, *m, *amt))
                        .unwrap();
                    let a_to_b = _in_mint == pool.mint_a;
                    let out_mint = if a_to_b { pool.mint_b } else { pool.mint_a };
                    // Existing token account for the output mint: another
                    // pool's vault (not this pool's).
                    let output_account = solana_pools.iter().find_map(|p| {
                        if p.id == pool.id {
                            return None;
                        }
                        if p.mint_a == out_mint {
                            p.vault_a
                        } else if p.mint_b == out_mint {
                            p.vault_b
                        } else {
                            None
                        }
                    });
                    if let Some(output_account) = output_account {
                        let amount_in: u64 = (in_balance / 10).clamp(1, 2_000);
                        let in_idx = if a_to_b { 0 } else { 1 };
                        let quoted = pool.quote_out(in_idx, amount_in as u128) as u64;
                        let min_out = quoted * 95 / 100;
                        println!(
                            "simulate: cpmm pool={} mints {} / {} tvl=${:.0} a_to_b={} amount_in={} quoted_out={} min_out={}",
                            base58_encode(&pool.id),
                            short(&pool.mint_a),
                            short(&pool.mint_b),
                            pool.tvl_usd,
                            a_to_b,
                            amount_in,
                            quoted,
                            min_out
                        );
                        let ixs = vec![
                            set_compute_unit_limit_ix(DEFAULT_CU_LIMIT),
                            raydium_cpmm_swap_ix(
                                &pool,
                                &fee_payer,
                                &input_account,
                                &output_account,
                                amount_in,
                                min_out,
                                a_to_b,
                            )
                            .expect("cpmm ix"),
                        ];
                        let blockhash = rpc.get_latest_blockhash().await.expect("blockhash");
                        let tx = build_legacy_tx(&fee_payer, &ixs, &blockhash).expect("build tx");
                        println!("simulate: cpmm tx {} bytes", tx.len());
                        match rpc.simulate_transaction(&tx).await {
                            Ok(sim) => {
                                println!(
                                    "simulate: cpmm slot={} err={:?} units_consumed={:?}",
                                    sim.slot, sim.err, sim.units_consumed
                                );
                                for log in sim.logs.iter().take(15) {
                                    println!("  log: {log}");
                                }
                            }
                            Err(e) => println!("simulate: cpmm RPC failed: {e}"),
                        }
                    } else {
                        println!("simulate: cpmm no output token account found");
                    }
                }
            }
        }
        // Stake-pool LST mint leg: deposit 0.0001 SOL from the fee payer,
        // destination = manager fee account (existing JitoSOL account; the
        // simulation only proves the instruction executes — a real deposit
        // would target the depositor's own ATA).
        if let Some(lst) = solana_pools.iter().find(|p| p.venue == SolanaVenue::StakePoolLst) {
            let destination = lst.vault_b.unwrap();
            let payer_balance = rpc.get_balance(&fee_payer).await.unwrap_or(0);
            let deposit = payer_balance.saturating_sub(5_000);
            println!(
                "simulate: lst deposit amount={} (payer balance {})",
                deposit, payer_balance
            );
            let ixs = vec![
                set_compute_unit_limit_ix(DEFAULT_CU_LIMIT),
                stake_pool_deposit_sol_ix(lst, &fee_payer, &destination, deposit)
                    .expect("deposit ix"),
            ];
            let blockhash = rpc.get_latest_blockhash().await.expect("blockhash");
            let tx = build_legacy_tx(&fee_payer, &ixs, &blockhash).expect("build tx");
            println!("simulate: lst deposit tx {} bytes", tx.len());
            match rpc.simulate_transaction(&tx).await {
                Ok(sim) => {
                    println!(
                        "simulate: lst slot={} err={:?} units_consumed={:?}",
                        sim.slot, sim.err, sim.units_consumed
                    );
                    for log in sim.logs.iter().take(15) {
                        println!("  log: {log}");
                    }
                }
                Err(e) => println!("simulate: lst RPC failed: {e}"),
            }
        }
        return;
    }
    // SOLANA_SIM_PAYER=whale: simulation-only proof against a funded public
    // account (largest USDC holder). Unsigned (sigVerify=false), never
    // broadcast, no key involved — the standard quote-simulation setup.
    let payer = if payer_s.trim() == "whale" {
        match rpc.get_largest_token_account_owner(&usdc_mint).await {
            Ok(Some(owner)) => {
                println!(
                    "simulate: whale payer {} (funded public account, simulation-only)",
                    base58_encode(&owner)
                );
                owner
            }
            other => {
                println!("simulate: could not resolve whale payer: {other:?}");
                return;
            }
        }
    } else {
        let Some(payer) = parse_pubkey(payer_s.trim()) else {
            println!("simulate: SOLANA_SIM_PAYER is not a valid pubkey");
            return;
        };
        payer
    };
    // Devnet-only faucet: SOLANA_AIRDROP_LAMPORTS requests a devnet airdrop
    // to the payer (testnet tokens; guarded to devnet RPC URLs).
    if let Ok(lamports) = std::env::var("SOLANA_AIRDROP_LAMPORTS") {
        let rpc_url = std::env::var("SOLANA_RPC_URL").unwrap_or_default();
        if rpc_url.contains("devnet") {
            let lamports: u64 = lamports.parse().unwrap_or(0);
            let http = reqwest::Client::new();
            let body = serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "requestAirdrop",
                "params": [payer_s.trim(), lamports]
            });
            match http.post(&rpc_url).json(&body).send().await {
                Ok(resp) => println!("simulate: airdrop response: {}", resp.text().await.unwrap_or_default()),
                Err(e) => println!("simulate: airdrop failed: {e}"),
            }
            for _ in 0..30 {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                if rpc.get_balance(&payer).await.unwrap_or(0) >= lamports {
                    break;
                }
            }
        } else {
            println!("simulate: airdrop refused (RPC URL is not devnet)");
        }
    }
    let balance = rpc.get_balance(&payer).await.unwrap_or(0);
    println!("simulate: payer {} balance={} lamports", short(&payer), balance);
    for (label, mint) in [("wSOL", wsol_mint), ("USDC", usdc_mint)] {
        match rpc.get_token_accounts_by_owner_mint(&payer, &mint).await {
            Ok(accts) => println!(
                "simulate: {label} token accounts: {:?}",
                accts.iter().map(|(a, amt)| (short(a), *amt)).collect::<Vec<_>>()
            ),
            Err(e) => println!("simulate: {label} token accounts failed: {e}"),
        }
    }
    // Preferred proof: an Orca swap between two mints whose ATAs already
    // exist for the payer (no rent needed), spending a slice of the held
    // balance. Fallback: wrap SOL -> USDC if balance covers ATA rent.
    let token_accounts = rpc.get_token_accounts_by_owner(&payer).await.unwrap_or_default();
    println!(
        "simulate: {} token accounts: {:?}",
        token_accounts.len(),
        token_accounts
            .iter()
            .take(10)
            .map(|(a, m, amt)| (short(a), short(m), *amt))
            .collect::<Vec<_>>()
    );
    let ata_of = |mint: &[u8; 32]| {
        token_accounts
            .iter()
            .find(|(_, m, _)| m == mint)
            .map(|(a, _, amt)| (*a, *amt))
    };
    let mut orca_candidates: Vec<_> = solana_pools
        .iter()
        .filter(|p| p.venue == SolanaVenue::OrcaWhirlpool)
        .collect();
    orca_candidates.sort_by(|a, b| b.tvl_usd.partial_cmp(&a.tvl_usd).unwrap());
    let existing = orca_candidates.iter().find_map(|pool| {
        let (ata_a, bal_a) = ata_of(&pool.mint_a)?;
        let (ata_b, bal_b) = ata_of(&pool.mint_b)?;
        // Spend from whichever side has a balance.
        if bal_a >= 10 {
            Some((*pool, ata_a, ata_b, true, (bal_a / 10).clamp(1, 1_000_000)))
        } else if bal_b >= 10 {
            Some((*pool, ata_a, ata_b, false, (bal_b / 10).clamp(1, 1_000_000)))
        } else {
            None
        }
    });
    if let Some((pool, ata_a, ata_b, a_to_b, amount_in)) = existing {
        let in_idx = if a_to_b { 0 } else { 1 };
        let quoted = pool.quote_out(in_idx, amount_in as u128) as u64;
        let min_out = quoted * 95 / 100;
        println!(
            "simulate: existing-ATA orca pool {} tvl=${:.0} a_to_b={} amount_in={} quoted_out={} min_out={}",
            base58_encode(&pool.id),
            pool.tvl_usd,
            a_to_b,
            amount_in,
            quoted,
            min_out
        );
        let ixs = vec![
            set_compute_unit_limit_ix(DEFAULT_CU_LIMIT),
            orca_swap_ix(pool, &payer, &ata_a, &ata_b, amount_in, min_out, a_to_b).expect("orca ix"),
        ];
        let blockhash = rpc.get_latest_blockhash().await.expect("blockhash");
        let tx = build_legacy_tx(&payer, &ixs, &blockhash).expect("build tx");
        println!("simulate: tx {} bytes", tx.len());
        match rpc.simulate_transaction(&tx).await {
            Ok(sim) => {
                println!(
                    "simulate: slot={} err={:?} units_consumed={:?}",
                    sim.slot, sim.err, sim.units_consumed
                );
                for log in sim.logs.iter().take(20) {
                    println!("  log: {log}");
                }
            }
            Err(e) => println!("simulate: RPC failed: {e}"),
        }
        return;
    }
    println!("simulate: no Orca pool with both ATAs existing and a spendable balance");

    // Fallback: wrap 0.001 SOL and swap wSOL -> USDC on the deepest pool.
    // Needs rent for up to 2 ATAs (2,039,280 lamports each) + amount + fee.
    let orca = orca_candidates
        .iter()
        .find(|p| p.mint_a == wsol_mint || p.mint_b == wsol_mint);
    let Some(orca) = orca else {
        println!("simulate: no Orca wSOL pool discovered");
        return;
    };
    println!(
        "simulate: fallback orca pool {} mints {} / {} tvl=${:.0}",
        base58_encode(&orca.id),
        short(&orca.mint_a),
        short(&orca.mint_b),
        orca.tvl_usd
    );
    let amount_in: u64 = 1_000_000; // 0.001 SOL
    let rent_estimate: u64 = 2 * 2_039_280;
    let needed = rent_estimate + amount_in + estimate_fee_lamports(DEFAULT_CU_LIMIT, 0);
    if balance < needed {
        println!(
            "simulate: payer balance {} < needed {} (ATA rent est {} + amount {} + fee {}) — cannot prove execution with this payer",
            balance,
            needed,
            rent_estimate,
            amount_in,
            estimate_fee_lamports(DEFAULT_CU_LIMIT, 0)
        );
        return;
    }
    let a_to_b = orca.mint_a == wsol_mint;
    let in_idx = if a_to_b { 0 } else { 1 };
    let quoted = orca.quote_out(in_idx, amount_in as u128) as u64;
    let min_out = quoted * 99 / 100;
    let ata_a = arlanda::solana::tx::associated_token_address(&payer, &programs::token(), &orca.mint_a);
    let ata_b = arlanda::solana::tx::associated_token_address(&payer, &programs::token(), &orca.mint_b);
    let wsol_ata = if a_to_b { ata_a } else { ata_b };
    let ixs = vec![
        set_compute_unit_limit_ix(DEFAULT_CU_LIMIT),
        create_ata_idempotent_ix(&payer, &payer, &orca.mint_a, &programs::token()),
        create_ata_idempotent_ix(&payer, &payer, &orca.mint_b, &programs::token()),
        system_transfer_ix(&payer, &wsol_ata, amount_in),
        sync_native_ix(&wsol_ata),
        orca_swap_ix(orca, &payer, &ata_a, &ata_b, amount_in, min_out, a_to_b).expect("orca ix"),
    ];
    let blockhash = rpc.get_latest_blockhash().await.expect("blockhash");
    let tx = build_legacy_tx(&payer, &ixs, &blockhash).expect("build tx");
    println!(
        "simulate: tx {} bytes, amount_in={} quoted_out={} min_out={}",
        tx.len(),
        amount_in,
        quoted,
        min_out
    );
    match rpc.simulate_transaction(&tx).await {
        Ok(sim) => {
            println!(
                "simulate: slot={} err={:?} units_consumed={:?}",
                sim.slot, sim.err, sim.units_consumed
            );
            for log in sim.logs.iter().take(20) {
                println!("  log: {log}");
            }
        }
        Err(e) => println!("simulate: RPC failed: {e}"),
    }
}
