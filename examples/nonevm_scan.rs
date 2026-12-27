//! Non-EVM quote roundtrip scan (read-only simulation measurement).
//!
//! Quotes A→B→A roundtrips on the `arlanda::nonevm` adapters and prints
//! the gross ratio per size. `ratio > 1` is gross-positive *before*
//! gas/energy and hand verification — a candidate signal, never an
//! opportunity claim.
//!
//! Usage: `cargo run --example nonevm_scan`
//! Tron is opt-in (`NONEVM_TRON=1`) until its first live verification;
//! NEAR pool scan is bounded by `NONEVM_NEAR_MAX_SCAN` (default 3000).

use arlanda::nonevm::{ekubo, near_rhea, sui_cetus, tron_sunswap, Roundtrip};

fn report(r: &Roundtrip) {
    println!(
        "{:<18} {:<14} in={:<22} back={:<22} ratio={:.8} gross>0={}",
        r.venue,
        r.pair,
        r.amount_in,
        r.amount_back,
        r.ratio(),
        r.gross_positive()
    );
}

#[tokio::main]
async fn main() {
    // --- Starknet / Ekubo ---
    match ekubo::pair_top_pools(ekubo::ETH, ekubo::USDC).await {
        Ok(pools) => println!("ekubo ETH/USDC top pools: {}", pools.len()),
        Err(e) => println!("ekubo pair pools failed: {e}"),
    }
    for (label, amount, a, b) in [
        ("ETH/USDC", 10u128.pow(16), ekubo::ETH, ekubo::USDC), // 0.01 ETH
        ("ETH/USDC", 10u128.pow(17), ekubo::ETH, ekubo::USDC), // 0.1 ETH
        ("ETH/USDC", 10u128.pow(18), ekubo::ETH, ekubo::USDC), // 1 ETH
        ("USDC/USDT", 100 * 10u128.pow(6), ekubo::USDC, ekubo::USDT),
        ("USDC/USDT", 1000 * 10u128.pow(6), ekubo::USDC, ekubo::USDT),
        ("STRK/USDC", 1000 * 10u128.pow(18), ekubo::STRK, ekubo::USDC),
    ] {
        match ekubo::roundtrip(label, amount, a, b).await {
            Ok(r) => report(&r),
            Err(e) => println!("ekubo {label} {amount} failed: {e}"),
        }
    }

    // --- Sui / Cetus aggregator ---
    for sui_amount in [1u128, 10, 100] {
        let amount = sui_amount * 10u128.pow(9); // SUI has 9 decimals
        match sui_cetus::roundtrip("SUI/USDC", amount, sui_cetus::SUI, sui_cetus::USDC).await {
            Ok(r) => report(&r),
            Err(e) => println!("cetus SUI/USDC {sui_amount} SUI failed: {e}"),
        }
    }

    // --- NEAR / Rhea classic ---
    let max_scan: u64 = std::env::var("NONEVM_NEAR_MAX_SCAN")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000);
    match near_rhea::number_of_pools().await {
        Ok(n) => println!("rhea classic pools total: {n} (scanning first {max_scan})"),
        Err(e) => println!("rhea number_of_pools failed: {e}"),
    }
    match near_rhea::find_pools(near_rhea::WNEAR, near_rhea::USDC, max_scan).await {
        Ok(pools) => {
            println!("rhea wNEAR/USDC pools found: {}", pools.len());
            // Deepest pool by wNEAR reserve (24 decimals).
            let deepest = pools.iter().max_by_key(|p| {
                p.token_account_ids
                    .iter()
                    .position(|t| t == near_rhea::WNEAR)
                    .and_then(|i| p.amounts.get(i).copied())
                    .unwrap_or(0)
            });
            if let Some(p) = deepest {
                println!(
                    "rhea deepest wNEAR/USDC pool {} fee={} amounts={:?}",
                    p.pool_id, p.total_fee, p.amounts
                );
                for near_amount in [1u128, 10, 100] {
                    let amount = near_amount * 10u128.pow(24);
                    match near_rhea::roundtrip(
                        p.pool_id,
                        "wNEAR/USDC",
                        amount,
                        near_rhea::WNEAR,
                        near_rhea::USDC,
                    )
                    .await
                    {
                        Ok(r) => report(&r),
                        Err(e) => println!("rhea roundtrip {near_amount} NEAR failed: {e}"),
                    }
                }
            }
        }
        Err(e) => println!("rhea find_pools failed: {e}"),
    }

    // --- Tron / SunSwap (opt-in until first live verification) ---
    if std::env::var("NONEVM_TRON").map(|v| v == "1").unwrap_or(false) {
        for fee in [100u32, 500, 3000, 10000] {
            match tron_sunswap::v3_pool(tron_sunswap::WTRX, tron_sunswap::USDT, fee).await {
                Ok(pool) => println!("sunswap_v3 WTRX/USDT fee={fee} pool={pool:?}"),
                Err(e) => println!("sunswap_v3 getPool fee={fee} failed: {e}"),
            }
        }
        // 1000 TRX (6 decimals) -> USDT -> TRX via V2 getAmountsOut.
        let amount = 1000 * 10u128.pow(6);
        match tron_sunswap::v2_quote_exact_in(amount, tron_sunswap::WTRX, tron_sunswap::USDT).await {
            Ok(q1) => {
                println!("sunswap_v2 1000 WTRX -> {} USDT (base units)", q1.amount_out);
                match tron_sunswap::v2_quote_exact_in(
                    q1.amount_out,
                    tron_sunswap::USDT,
                    tron_sunswap::WTRX,
                )
                .await
                {
                    Ok(q2) => report(&Roundtrip {
                        venue: "sunswap_v2",
                        pair: "WTRX/USDT".to_string(),
                        amount_in: amount,
                        amount_back: q2.amount_out,
                    }),
                    Err(e) => println!("sunswap_v2 return leg failed: {e}"),
                }
            }
            Err(e) => println!("sunswap_v2 quote failed: {e}"),
        }
    } else {
        println!("tron skipped (set NONEVM_TRON=1)");
    }
}
