//! Live (read-only) probe for the Metric propAMM leg: run discovery
//! (metadata API or factory enumeration, on-chain verified), then compare
//! the exact local bin-walk quote against the on-chain quoter eth_call in
//! both directions for the first few live pools. No transactions.
//! Usage: RPC_URL=<url> CHAIN=base|bsc|ethereum|robinhood|arbitrum|
//!   polygon|avalanche|hyperevm|monad|xlayer|elysium \
//!   cargo run --example metric_live_check

use alloy::primitives::U256;
use alloy::providers::ProviderBuilder;
use arlanda::constants;
use arlanda::discovery::metric::MetricDiscovery;
use arlanda::discovery::PoolDiscovery;
use arlanda::engine::Chain;
use arlanda::pool::{AnyPool, Pool};

#[tokio::main]
async fn main() {
    let rpc = std::env::var("RPC_URL").expect("RPC_URL env");
    let chain_name = std::env::var("CHAIN").unwrap_or_else(|_| "base".into());
    let (chain, api_chain_id) = match chain_name.as_str() {
        "ethereum" => (Chain::Ethereum, Some(1)),
        "bsc" => (Chain::Bsc, Some(56)),
        "base" => (Chain::Base, Some(8453)),
        "robinhood" => (Chain::Robinhood, Some(4663)),
        "arbitrum" => (Chain::Arbitrum, None),
        "polygon" => (Chain::Polygon, None),
        "avalanche" => (Chain::Avalanche, None),
        "hyperevm" => (Chain::HyperEvm, None),
        "monad" => (Chain::Monad, None),
        "xlayer" => (Chain::XLayer, None),
        "elysium" => (Chain::Elysium, None),
        other => panic!("unknown CHAIN {other}"),
    };
    let provider = ProviderBuilder::new().connect_http(rpc.parse().expect("RPC_URL parse"));
    let discovery = MetricDiscovery::new(
        constants::METRIC_FACTORY,
        constants::METRIC_QUOTER,
        constants::METRIC_SIMPLE_ROUTER,
        constants::METRIC_DATA_PROVIDER,
        api_chain_id,
    );
    let pools = discovery
        .discover(&provider, chain)
        .await
        .expect("metric discovery");
    let live: Vec<_> = pools
        .iter()
        .filter_map(|p| match p {
            AnyPool::Metric(m) if !m.stale => Some(m),
            _ => None,
        })
        .collect();
    println!(
        "== {chain_name}: {} pools verified, {} live",
        pools.len(),
        live.len()
    );
    let mut live = live;
    live.sort_by(|a, b| {
        let value = |p: &arlanda::pools::MetricPool| {
            let (t0, t1) = p.total_balances();
            t0 * p.reference + t1
        };
        value(b).partial_cmp(&value(a)).unwrap_or(std::cmp::Ordering::Equal)
    });
    for pool in live.iter().take(5) {
        let (bal0, bal1) = pool.total_balances();
        println!(
            "pool {:?} tokens {:?}/{:?} dec {}/{} bins {}..{} ref {:.6} bid {:.6} ask {:.6} balances {:.4}/{:.4}",
            pool.id,
            pool.tokens[0],
            pool.tokens[1],
            pool.token0_decimals,
            pool.token1_decimals,
            pool.lowest_bin,
            pool.highest_bin,
            pool.reference,
            pool.bid,
            pool.ask,
            bal0,
            bal1,
        );
        // 0.01 whole token0 and 10 whole token1, local vs quoter.
        for (token_in, token_out, amount_in) in [
            (
                pool.tokens[0],
                pool.tokens[1],
                U256::from(10u128.pow(pool.token0_decimals as u32) / 100),
            ),
            (
                pool.tokens[1],
                pool.tokens[0],
                U256::from(10u128.pow(pool.token1_decimals as u32) * 10),
            ),
        ] {
            let local = pool.quote_swap(token_in, token_out, amount_in);
            let exact = pool
                .eth_call_quote(&provider, token_in, token_out, amount_in)
                .await;
            match (local, exact) {
                (Ok(l), Ok(e)) => {
                    let lf = arlanda::pool::u256_to_f64(l.amount_out);
                    let ef = arlanda::pool::u256_to_f64(e.amount_out);
                    let rel = if ef > 0.0 { (lf / ef - 1.0) * 100.0 } else { 0.0 };
                    println!(
                        "  in {amount_in} ({token_in:?}) local {} quoter {} rel {rel:+.5}%",
                        l.amount_out, e.amount_out
                    );
                }
                (l, e) => println!("  in {amount_in} ({token_in:?}) local {l:?} quoter {e:?}"),
            }
        }
    }
}
