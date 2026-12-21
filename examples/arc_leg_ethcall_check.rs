//! Arc execution-leg L3 proof harness (live-client eth_call + state
//! override). Arc's native USDC (0x3600..) and EURC are system tokens:
//! their ERC20 interface is served by the Arc client itself
//! (balanceOf(USDC) = native balance / 1e12, proxy implementation slot
//! reads 0 via eth_getStorageAt), so a revm fork cannot reproduce them
//! (roundtrip reverts TRANSFER_FAILED in-revm while the same transfer
//! simulates fine on the live client). This harness therefore executes
//! the exact Rust encoder's DragonArbExecutor calldata via `eth_call`
//! against the live Arc RPC with state overrides: Dragon runtime code
//! injected at a scratch address, start token dealt via balance-slot
//! stateDiff (slot discovered by override probe) or, for native USDC,
//! via native-balance override. Simulation only — eth_call, no
//! broadcast, no real funds.
//!
//! Pass criteria per pool: eth_call succeeds, returned `out` (final
//! profit-token balance the Dragon sends the caller) is in (0, start]
//! with roundtrip loss < 5%. The in-memory quote-composed roundtrip is
//! printed as the estimate to compare against the executed delta.
//!
//! Usage: CHAIN=arc-mainnet DEX_ONLY=achswap_v2 RPC_URL=<url> \
//!   [PROOF_POOLS=8] [PROOF_AVOID_START=0x3600..] [PROOF_SINGLE=1] \
//!   cargo run --example arc_leg_ethcall_check
//! Exit 0 iff at least one pool passes.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use arlanda::pool::{AnyPool, Pool};
use arlanda::{constants, Chain, TokenId, TradeInstruction};

sol! {
    #[sol(rpc)]
    interface IERC20Check {
        function decimals() external view returns (uint8);
    }
}

const CALLER: &str = "0x00000000000000000000000000000000ca11e500";
const DRAGON: &str = "0x00000000000000000000000000000000d1a60001";
const ARC_NATIVE_USDC: &str = "0x3600000000000000000000000000000000000000";
const DEADLINE: u64 = 4_000_000_000;

async fn rpc(client: &reqwest::Client, url: &str, method: &str, params: serde_json::Value)
    -> Result<serde_json::Value, String>
{
    let body = serde_json::json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
    let v: serde_json::Value = client.post(url).json(&body).send().await
        .map_err(|e| format!("http: {}", e.without_url()))?
        .json().await.map_err(|e| format!("json: {}", e.without_url()))?;
    if let Some(err) = v.get("error") {
        return Err(format!("rpc error: {err}"));
    }
    Ok(v["result"].clone())
}

fn hex_u256(v: &serde_json::Value) -> Option<U256> {
    let s = v.as_str()?.trim_start_matches("0x");
    U256::from_str_radix(s, 16).ok()
}

/// Discover the ERC20 balance mapping slot by state-override probe:
/// override keccak(holder, slot) = probe and read balanceOf(holder).
async fn find_balance_slot(client: &reqwest::Client, url: &str, token: Address, holder: &str)
    -> Option<u64>
{
    let probe = U256::from(0xdeadbeefu64);
    for slot in 0u64..64 {
        let mut preimage = [0u8; 64];
        preimage[12..32].copy_from_slice(&alloy::hex::decode(&holder[2..]).unwrap());
        preimage[32..].copy_from_slice(&U256::from(slot).to_be_bytes::<32>());
        let key = format!("0x{}", alloy::hex::encode(alloy::primitives::keccak256(preimage)));
        let overrides = serde_json::json!({
            format!("{token:?}"): {"stateDiff": {key: format!("0x{probe:064x}")}}
        });
        let data = format!("0x70a08231{}", &holder[2..].to_lowercase().rjust(64));
        if let Ok(r) = rpc(client, url, "eth_call",
            serde_json::json!([{"to": format!("{token:?}"), "data": data}, "latest", overrides])).await
        {
            if hex_u256(&r) == Some(probe) {
                return Some(slot);
            }
        }
    }
    None
}

trait Rjust { fn rjust(&self, n: usize) -> String; }
impl Rjust for str {
    fn rjust(&self, n: usize) -> String { format!("{:0>width$}", self, width = n) }
}

#[tokio::main]
async fn main() {
    let rpc_url = std::env::var("RPC_URL").expect("RPC_URL env");
    let dex_only = std::env::var("DEX_ONLY").expect("DEX_ONLY env");
    let max_pools: usize = std::env::var("PROOF_POOLS").ok().and_then(|s| s.parse().ok()).unwrap_or(8);
    let chain = Chain::ArcMainnet;
    let config = constants::get_config(chain);
    let client = reqwest::Client::new();

    let provider = alloy::providers::ProviderBuilder::new()
        .connect_http(rpc_url.parse().expect("RPC_URL parse"));
    let want: std::collections::HashSet<&str> = dex_only.split(',').map(|s| s.trim()).collect();
    let dexes: Vec<arlanda::registry::DexEntry> =
        config.dexes.iter().filter(|d| want.contains(d.name)).copied().collect();
    assert!(!dexes.is_empty(), "DEX_ONLY matched no entries");
    let discoveries = arlanda::registry::build_discoveries(&dexes, "", chain);
    let mut pools: Vec<AnyPool> = Vec::new();
    for d in &discoveries {
        match d.discover(&provider, chain, &arlanda::DiscoveryConfig::unfiltered()).await {
            Ok(mut ps) => { println!("discovery {dex_only}: {} pools", ps.len()); pools.append(&mut ps); }
            Err(e) => println!("discovery error: {e}"),
        }
    }
    if pools.is_empty() { println!("FAIL no pools discovered"); std::process::exit(2); }
    let enumerator = arlanda::enumerator::PoolEnumerator::new(provider.clone());
    if let Err(e) = enumerator.refresh_pools(&mut pools).await {
        println!("refresh error (continuing): {e}");
    }
    let block = provider.get_block_number().await.expect("block number");
    println!("chain={chain:?} dex={dex_only} block={block} pools={}", pools.len());

    // Dragon runtime bytecode from the committed artifact.
    let raw = std::fs::read_to_string("contracts/out/DragonArbExecutor.sol/DragonArbExecutor.json")
        .expect("dragon artifact");
    let v: serde_json::Value = serde_json::from_str(&raw).expect("artifact json");
    let runtime = v["deployedBytecode"]["object"].as_str().expect("deployedBytecode").to_string();
    println!("dragon runtime {} bytes injected at {DRAGON}", (runtime.len() - 2) / 2);

    let anchors = [config.weth, config.usdc];
    let mut ordered: Vec<&AnyPool> = pools.iter().collect();
    ordered.sort_by_key(|p| {
        let toks: Vec<Address> = p.metadata().tokens.to_vec();
        if toks.iter().any(|t| anchors.contains(t)) { 0 } else { 1 }
    });

    let avoid_start: Option<Address> = std::env::var("PROOF_AVOID_START").ok()
        .and_then(|s| s.parse().ok());
    let single = std::env::var("PROOF_SINGLE").is_ok_and(|v| v == "1");
    let mut slots: std::collections::HashMap<Address, Option<u64>> = Default::default();
    let mut passes = 0;
    let mut tried = 0;
    for pool in ordered {
        if tried >= max_pools || passes >= 1 { break; }
        let meta = pool.metadata();
        let toks: Vec<Address> = meta.tokens.to_vec();
        println!("pool {:?} {:?} tokens={toks:?} fee_ppm={}", meta.id, meta.dex_type, meta.fee_ppm);
        if toks.len() < 2 { continue; }
        let start = if avoid_start.is_some_and(|a| toks.contains(&a)) {
            if toks[0] == avoid_start.unwrap() { toks[1] } else { toks[0] }
        } else if anchors.contains(&toks[1]) && !anchors.contains(&toks[0]) {
            toks[1]
        } else { toks[0] };
        let other = if toks[0] == start { toks[1] } else { toks[0] };
        if start == other { continue; }
        let dec = IERC20Check::new(start, &provider).decimals().call().await.unwrap_or(18);
        let mut chosen: Option<(U256, U256)> = None;
        for whole in [100u64, 10, 1, 0] {
            let amt = if whole == 0 {
                U256::from(10u128.pow((dec as u32).saturating_sub(4)))
            } else {
                U256::from(whole) * U256::from(10u128.pow(dec as u32)) / U256::from(100u64)
            };
            if amt.is_zero() { continue; }
            let Ok(q1) = pool.quote_swap(start, other, amt) else { continue };
            if q1.amount_out.is_zero() { continue; }
            let Ok(q2) = pool.quote_swap(other, start, q1.amount_out) else { continue };
            if q2.amount_out.is_zero() { continue; }
            if q2.amount_out * U256::from(100u64) >= amt * U256::from(97u64) {
                chosen = Some((amt, q2.amount_out));
                break;
            }
        }
        let (amount, quote_final) = chosen.unwrap_or_else(|| {
            let amt = U256::from(10u128.pow((dec as u32).saturating_sub(4)));
            println!("pool {:?}: quote gate missed, trying smallest size", meta.id);
            (amt, U256::ZERO)
        });
        tried += 1;
        let profit = if single { other } else { start };
        let mut cycle = vec![TradeInstruction {
            pool_id: meta.id, token_in: TokenId::evm(start), token_out: TokenId::evm(other),
            amount_in: amount, amount_out: U256::ZERO,
        }];
        if !single {
            cycle.push(TradeInstruction {
                pool_id: meta.id, token_in: TokenId::evm(other), token_out: TokenId::evm(start),
                amount_in: U256::ZERO, amount_out: U256::ZERO,
            });
        }
        let Some(calldata) = arlanda::executor::encode_dragon_cycle_calldata(
            &cycle, std::slice::from_ref(pool), chain, TokenId::evm(profit), DEADLINE,
        ) else {
            println!("[FAIL] pool {:?} {:?}: encoder returned None (no Dragon branch / router unknown)",
                meta.id, meta.dex_type);
            continue;
        };

        // State overrides: Dragon code + dealt start token.
        let mut dragon_override = serde_json::json!({"code": runtime});
        let mut overrides = serde_json::Map::new();
        if format!("{start:?}").eq_ignore_ascii_case(ARC_NATIVE_USDC) {
            // Native USDC: balanceOf = native / 1e12 (6-dec ERC20 view).
            let native = amount * U256::from(1_000_000_000_000u64);
            dragon_override["balance"] = serde_json::json!(format!("0x{native:x}"));
        } else {
            let slot = match slots.get(&start) {
                Some(s) => *s,
                None => {
                    let s = find_balance_slot(&client, &rpc_url, start, DRAGON).await;
                    slots.insert(start, s);
                    s
                }
            };
            let Some(slot) = slot else {
                println!("[FAIL] pool {:?}: no balance slot found for start {start:?}", meta.id);
                continue;
            };
            let mut preimage = [0u8; 64];
            preimage[12..32].copy_from_slice(&alloy::hex::decode(&DRAGON[2..]).unwrap());
            preimage[32..].copy_from_slice(&U256::from(slot).to_be_bytes::<32>());
            let key = format!("0x{}", alloy::hex::encode(alloy::primitives::keccak256(preimage)));
            overrides.insert(format!("{start:?}"),
                serde_json::json!({"stateDiff": {key: format!("0x{amount:064x}")}}));
        }
        overrides.insert(DRAGON.to_string(), dragon_override);

        let params = serde_json::json!([
            {"from": CALLER, "to": DRAGON, "data": format!("0x{}", alloy::hex::encode(&calldata)),
             "gas": "0x1c9c380"},
            "latest",
            serde_json::Value::Object(overrides),
        ]);
        match rpc(&client, &rpc_url, "eth_call", params).await {
            Ok(r) => {
                let Some(out) = hex_u256(&r) else {
                    println!("[FAIL] pool {:?}: undecodable result {r}", meta.id);
                    continue;
                };
                let loss_ok = single || out * U256::from(100u64) >= amount * U256::from(95u64);
                let ok = loss_ok && !out.is_zero();
                if ok { passes += 1; }
                let loss_bps = if single || amount.is_zero() { 0 } else {
                    ((amount - out.min(amount)) * U256::from(10_000u64) / amount).to::<u64>()
                };
                println!(
                    "[{}] pool {:?} {:?} start={start:?} other={other:?} amount={amount} quote_final={quote_final} executed_out={out} loss_bps={loss_bps}",
                    if ok { "PASS" } else { "FAIL" }, meta.id, meta.dex_type,
                );
            }
            Err(e) => {
                println!("[FAIL] pool {:?} {:?} start={start:?} other={other:?} amount={amount} quote_final={quote_final}: {e}",
                    meta.id, meta.dex_type);
            }
        }
    }
    println!("passes={passes} tried={tried}");
    std::process::exit(if passes > 0 { 0 } else { 1 });
}
