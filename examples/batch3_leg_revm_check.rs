//! Batch-3 execution-leg L3 proof harness (revm fork simulation).
//!
//! For one chain + DEX_ONLY venue set: run discovery, pick pools, and
//! execute a same-pool roundtrip cycle (A -> B -> A, both directions of
//! the leg) through DragonArbExecutor `executeCyclePrefunded` deployed
//! inside revm against live chain state, using the exact Rust encoder
//! (`executor::encode_dragon_cycle_calldata`). The Dragon is funded by
//! writing the ERC20 balance slot in the fork cache ("deal").
//! Simulation only — no broadcast, no real funds.
//!
//! Pass criteria per pool: the whole-cycle call succeeds, the caller
//! receives a final balance in (0, start] with roundtrip loss < 5%
//! (2x fee + impact at the chosen small size), and no intermediate-token
//! residue is left in the Dragon. The in-memory quote-composed roundtrip
//! is printed for comparison (not the gate: V3/Curve/Balancer in-memory
//! quotes are approximations).
//!
//! Balancer V2 pools (e.g. Berachain BEX `bex_v2`) have no Dragon leg:
//! those roundtrip directly through `Vault.swap` (approve + swap both
//! directions from the caller), proving the Vault leg the ArbitrageRouter
//! sentinel encoding targets.
//!
//! Usage: CHAIN=sonic DEX_ONLY=shadow_v2 RPC_URL=<url> \
//!   [PROOF_POOLS=8] cargo run --example batch3_leg_revm_check
//! Exit 0 iff at least one pool passes.

use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use alloy::sol_types::SolCall;
use arlanda::pool::{AnyPool, Pool};
use arlanda::{constants, Chain, TokenId, TradeInstruction};
use revm::context::{Context, TxEnv};
use revm::context_interface::result::{ExecutionResult, Output};
use revm::database::{AlloyDB, CacheDB};
use revm::database_interface::WrapDatabaseAsync;
use revm::primitives::{address, TxKind};
use revm::{ExecuteCommitEvm, ExecuteEvm, MainBuilder, MainContext};

sol! {
    #[sol(rpc)]
    interface IERC20Check {
        function balanceOf(address account) external view returns (uint256);
        function decimals() external view returns (uint8);
        function symbol() external view returns (string);
        function approve(address spender, uint256 amount) external returns (bool);
    }
    interface IBalancerVaultSwap {
        enum SwapKind { GIVEN_IN, GIVEN_OUT }
        struct SingleSwap {
            bytes32 poolId;
            SwapKind kind;
            address assetIn;
            address assetOut;
            uint256 amount;
            bytes userData;
        }
        struct FundManagement {
            address sender;
            bool fromInternalBalance;
            address recipient;
            bool toInternalBalance;
        }
        function swap(SingleSwap singleSwap, FundManagement funds, uint256 limit, uint256 deadline)
            external returns (uint256 amountOut);
    }
}

const CALLER: Address = address!("00000000000000000000000000000000ca11e500");
const DEPLOYER: Address = address!("00000000000000000000000000000000ad1a0da0");
const DEADLINE: u64 = 4_000_000_000;

type ForkDb = CacheDB<WrapDatabaseAsync<AlloyDB<alloy::network::Ethereum, alloy_provider::RootProvider>>>;
type ForkEvm = revm::MainnetEvm<Context<revm::context::BlockEnv, TxEnv, revm::context::CfgEnv, ForkDb>>;

fn parse_chain(s: &str) -> Chain {
    match s.to_lowercase().as_str() {
        "monad" => Chain::Monad,
        "unichain" => Chain::Unichain,
        "sonic" => Chain::Sonic,
        "scroll" => Chain::Scroll,
        "linea" => Chain::Linea,
        "ink" => Chain::Ink,
        "soneium" => Chain::Soneium,
        "mantle" => Chain::Mantle,
        "ethereum" => Chain::Ethereum,
        "arbitrum" => Chain::Arbitrum,
        "base" => Chain::Base,
        "optimism" => Chain::Optimism,
        "sepolia" => Chain::Sepolia,
        "kava" => Chain::Kava,
        "arc-mainnet" | "arc_mainnet" | "5042" => Chain::ArcMainnet,
        "hyperevm" | "999" => Chain::HyperEvm,
        "fraxtal" | "252" => Chain::Fraxtal,
        "robinhood" | "4663" => Chain::Robinhood,
        "polygon" | "137" => Chain::Polygon,
        "avalanche" | "43114" => Chain::Avalanche,
        "bsc" | "56" => Chain::Bsc,
        "plasma" => Chain::Plasma,
        "linea" => Chain::Linea,
        "scroll" => Chain::Scroll,
        "xlayer" => Chain::XLayer,
        "berachain" | "bera" | "80094" => Chain::Berachain,
        other => panic!("unsupported CHAIN {other}"),
    }
}

fn make_evm(rpc: &str, block: u64, ts: u64, cache: Option<revm::database::Cache>) -> ForkEvm {
    let provider = alloy_provider::RootProvider::new_http(rpc.parse().expect("RPC_URL parse"));
    let alloy_db = WrapDatabaseAsync::new(AlloyDB::new(provider, block.into()))
        .expect("revm AlloyDB needs a tokio runtime");
    let mut cache_db = CacheDB::new(alloy_db);
    if let Some(c) = cache {
        cache_db.cache = c;
    }
    Context::mainnet()
        .modify_cfg_chained(|c| c.disable_nonce_check = true)
        .modify_block_chained(|b| {
            b.number = revm::primitives::U256::from(block);
            b.timestamp = revm::primitives::U256::from(ts);
            b.gas_limit = 30_000_000;
        })
        .with_db(cache_db)
        .build_mainnet()
}

fn call(evm: &mut ForkEvm, to: Address, data: Vec<u8>, commit: bool) -> Result<(Vec<u8>, u64), String> {
    let tx = TxEnv::builder()
        .caller(CALLER)
        .kind(TxKind::Call(to))
        .data(data.into())
        .gas_limit(15_000_000)
        .gas_price(0)
        .build()
        .map_err(|e| format!("tx build: {e:?}"))?;
    let mut attempt = 0;
    let result = loop {
        attempt += 1;
        let r = if commit {
            evm.transact_commit(tx.clone()).map_err(|_| "transact transport/db error".to_string())
        } else {
            evm.transact(tx.clone()).map(|r| r.result).map_err(|_| "transact transport/db error".to_string())
        };
        match r {
            Ok(res) => break res,
            Err(e) if attempt < 8 => {
                eprintln!("retry {attempt}: {e}");
                std::thread::sleep(std::time::Duration::from_secs(3));
            }
            Err(e) => return Err(e),
        }
    };
    let gas = result.tx_gas_used();
    match result {
        ExecutionResult::Success { output: Output::Call(b), .. } => Ok((b.to_vec(), gas)),
        ExecutionResult::Success { .. } => Ok((Vec::new(), gas)),
        other => Err(format!("revert/halt: {other:?}")),
    }
}

fn balance_of(evm: &mut ForkEvm, token: Address, who: Address) -> U256 {
    if token == Address::ZERO {
        // Native currency (wrapped-native leg): read the account balance
        // from the fork cache instead of an ERC20 balanceOf call.
        return evm
            .ctx
            .journaled_state
            .database
            .cache
            .accounts
            .get(&who)
            .map(|a| U256::from_be_bytes(a.info.balance.to_be_bytes::<32>()))
            .unwrap_or(U256::ZERO);
    }
    let data = IERC20Check::balanceOfCall { account: who }.abi_encode();
    let (out, _) = call(evm, token, data, false).expect("balanceOf");
    U256::from_be_slice(&out[out.len() - 32..])
}

fn deploy(evm: &mut ForkEvm, creation: &[u8]) -> Address {
    let create = TxEnv::builder()
        .caller(DEPLOYER)
        .kind(TxKind::Create)
        .data(creation.to_vec().into())
        .gas_limit(10_000_000)
        .gas_price(0)
        .build()
        .expect("create tx");
    let mut attempt = 0;
    let deployed = loop {
        attempt += 1;
        match evm.transact_commit(create.clone()) {
            Ok(r) => break r,
            Err(_) if attempt < 8 => std::thread::sleep(std::time::Duration::from_secs(3)),
            Err(_) => panic!("deploy transport/db error"),
        }
    };
    match deployed {
        ExecutionResult::Success { output: Output::Create(_, Some(a)), .. } => a,
        other => panic!("dragon deploy failed: {other:?}"),
    }
}

/// Deal `amount` of `token` to `who` by writing the ERC20 balance mapping
/// slot (discovered by trial; fork-local only). Returns false if no slot
/// in 0..256 matches (e.g. rebasing/share-based tokens).
fn deal(
    evm: &mut ForkEvm,
    token: Address,
    who: Address,
    amount: U256,
    slots: &mut std::collections::HashMap<Address, revm::primitives::U256>,
) -> bool {
    let write = |evm: &mut ForkEvm, slot_key: revm::primitives::U256, v: U256| {
        for attempt in 0..8 {
            match evm.ctx.journaled_state.database.insert_account_storage(
                token, slot_key, revm::primitives::U256::from_be_bytes(v.to_be_bytes::<32>()),
            ) {
                Ok(()) => return,
                Err(_) if attempt < 7 => std::thread::sleep(std::time::Duration::from_secs(3)),
                Err(_) => panic!("insert storage transport/db error"),
            }
        }
    };
    if let Some(&slot_key) = slots.get(&token) {
        write(evm, slot_key, amount);
    } else {
        let probe = U256::from(0xdeadbeefu64);
        let mut found = false;
        for slot in 0u64..256 {
            let mut preimage = [0u8; 64];
            preimage[12..32].copy_from_slice(who.as_slice());
            preimage[32..].copy_from_slice(&U256::from(slot).to_be_bytes::<32>());
            let key = alloy::primitives::keccak256(preimage);
            let slot_key = revm::primitives::U256::from_be_bytes(key.0);
            write(evm, slot_key, probe);
            if balance_of(evm, token, who) == probe {
                slots.insert(token, slot_key);
                write(evm, slot_key, amount);
                found = true;
                break;
            }
        }
        if !found {
            return false;
        }
    }
    balance_of(evm, token, who) == amount
}

#[tokio::main]
async fn main() {
    let _ = tracing_subscriber::fmt::try_init();
    let chain = parse_chain(&std::env::var("CHAIN").expect("CHAIN env"));
    let rpc = std::env::var("RPC_URL").expect("RPC_URL env");
    let dex_only = std::env::var("DEX_ONLY").expect("DEX_ONLY env");
    let max_pools: usize = std::env::var("PROOF_POOLS").ok().and_then(|s| s.parse().ok()).unwrap_or(8);
    let config = constants::get_config(chain);

    let provider = alloy::providers::ProviderBuilder::new()
        .connect_http(rpc.parse().expect("RPC_URL parse"));

    // Discovery for the requested venue(s) only.
    let want: std::collections::HashSet<&str> = dex_only.split(',').map(|s| s.trim()).collect();
    let dexes: Vec<arlanda::registry::DexEntry> =
        config.dexes.iter().filter(|d| want.contains(d.name)).copied().collect();
    assert!(!dexes.is_empty(), "DEX_ONLY matched no entries on {chain:?}");
    let discoveries = arlanda::registry::build_discoveries(&dexes, "", chain);
    let mut pools: Vec<AnyPool> = Vec::new();
    for d in &discoveries {
        match d.discover(&provider, chain, &arlanda::DiscoveryConfig::unfiltered()).await {
            Ok(mut ps) => {
                println!("discovery {}: {} pools", dex_only, ps.len());
                pools.append(&mut ps);
            }
            Err(e) => println!("discovery error: {e}"),
        }
    }
    if pools.is_empty() {
        println!("FAIL no pools discovered");
        std::process::exit(2);
    }

    // Refresh pool state (discovery alone leaves reserves at 0 for
    // V2/V3/Curve/Balancer; Solidly carries reserves from discovery).
    let enumerator = arlanda::enumerator::PoolEnumerator::new(provider.clone());
    if let Err(e) = enumerator.refresh_pools(&mut pools).await {
        println!("refresh error (continuing): {e}");
    }

    let block = provider.get_block_number().await.expect("block number");
    let ts = provider.get_block_by_number(block.into()).await.expect("block rpc")
        .expect("block exists").header.timestamp;
    println!("chain={chain:?} dex={dex_only} block={block} pools={}", pools.len());

    // Candidate pools: prefer ones touching wrapped-native / USDC, then
    // the rest. Linear pools are [aToken, underlying]: start from the
    // underlying (mint then redeem).
    let anchors = [config.weth, config.usdc];
    let mut ordered: Vec<&AnyPool> = pools.iter().collect();
    ordered.sort_by_key(|p| {
        let toks: Vec<Address> = p.metadata().tokens.to_vec();
        if toks.iter().any(|t| anchors.contains(t)) { 0 } else { 1 }
    });

    let creation = arlanda::executor::dragon_init_code_from_artifact(
        "contracts/out/DragonArbExecutor.sol/DragonArbExecutor.json", chain,
    ).expect("dragon artifact");

    let mut slots: std::collections::HashMap<Address, revm::primitives::U256> = Default::default();
    let (base_cache, dragon) = {
        let mut evm = make_evm(&rpc, block, ts, None);
        let dragon = deploy(&mut evm, &creation);
        (evm.ctx.journaled_state.database.cache.clone(), dragon)
    };
    println!("dragon={dragon:?}");

    let mut passes = 0;
    let mut tried = 0;
    // PROOF_POOL_ID=<address>: only that pool. PROOF_ALL=1: keep going
    // after a pass (prove several legs in one run).
    let only_pool: Option<Address> = std::env::var("PROOF_POOL_ID").ok()
        .and_then(|s| s.parse().ok());
    let proof_all = std::env::var("PROOF_ALL").is_ok_and(|v| v == "1");
    for pool in ordered {
        if tried >= max_pools || (passes >= 1 && !proof_all) {
            break;
        }
        if let Some(id) = only_pool {
            if pool.metadata().id != id {
                continue;
            }
        }
        let meta = pool.metadata();
        let toks: Vec<Address> = meta.tokens.to_vec();
        println!("pool {:?} {:?} tokens={toks:?} fee_ppm={}", meta.id, meta.dex_type, meta.fee_ppm);
        if toks.len() < 2 {
            continue;
        }
        // Start token: PROOF_START override if the pool contains it
        // (e.g. Arc native USDC 0x3600.. cannot be dealt via a balance
        // slot, so start from the other side), else anchor if present,
        // else tokens[1] for linear (underlying), else tokens[0].
        let proof_start: Option<Address> = std::env::var("PROOF_START").ok()
            .and_then(|s| s.parse().ok());
        // PROOF_AVOID_START: never start from this token (Arc native USDC
        // 0x3600.. has no deal-able balance slot); flip to the other side.
        let avoid_start: Option<Address> = std::env::var("PROOF_AVOID_START").ok()
            .and_then(|s| s.parse().ok());
        let is_linear = matches!(pool, AnyPool::Linear(_));
        let start = if let Some(ps) = proof_start.filter(|ps| toks.contains(ps)) {
            ps
        } else if avoid_start.is_some_and(|a| toks.contains(&a)) {
            if toks[0] == avoid_start.unwrap() { toks[1] } else { toks[0] }
        } else if is_linear {
            toks[1]
        } else if anchors.contains(&toks[1]) && !anchors.contains(&toks[0]) {
            toks[1]
        } else {
            toks[0]
        };
        let other = if toks[0] == start { toks[1] } else { toks[0] };
        if start == other {
            continue;
        }
        let dec = IERC20Check::new(start, &provider).decimals().call().await.unwrap_or(18);
        // Size ladder: quote-composed roundtrip loss < 3% at the size.
        let mut chosen: Option<(U256, U256)> = None;
        for whole in [100u64, 10, 1, 0] {
            // whole/100 units; whole==0 -> 0.0001 units (thin pools).
            let amt = if whole == 0 {
                U256::from(10u128.pow((dec as u32).saturating_sub(4)))
            } else {
                U256::from(whole) * U256::from(10u128.pow(dec as u32)) / U256::from(100u64)
            };
            if amt.is_zero() {
                continue;
            }
            let q1 = pool.quote_swap(start, other, amt);
            let Ok(q1) = q1 else { continue };
            if q1.amount_out.is_zero() {
                continue;
            }
            let Ok(q2) = pool.quote_swap(other, start, q1.amount_out) else { continue };
            if q2.amount_out.is_zero() {
                continue;
            }
            // loss < 3% (linear mint/redeem should be ~0)
            if q2.amount_out * U256::from(100u64) >= amt * U256::from(97u64) {
                chosen = Some((amt, q2.amount_out));
                break;
            }
        }
        // Quote is an approximation (Curve NG in-memory model can be
        // off); execution is the proof. Fall back to the smallest size
        // and let the executed-loss gate decide.
        let (amount, quote_final) = chosen.unwrap_or_else(|| {
            let amt = U256::from(10u128.pow((dec as u32).saturating_sub(4)));
            println!("pool {:?} {:?}: quote gate missed, trying smallest size", meta.id, meta.dex_type);
            (amt, U256::ZERO)
        });
        tried += 1;

        // PROOF_SINGLE=1: one leg only (start -> other, profit = other),
        // for isolating which leg of a roundtrip reverts.
        let single = std::env::var("PROOF_SINGLE").is_ok_and(|v| v == "1");
        let profit = if single { other } else { start };
        let mut cycle = vec![
            TradeInstruction { pool_id: meta.id, token_in: TokenId::evm(start), token_out: TokenId::evm(other), amount_in: amount, amount_out: U256::ZERO },
        ];
        if !single {
            cycle.push(TradeInstruction { pool_id: meta.id, token_in: TokenId::evm(other), token_out: TokenId::evm(start), amount_in: U256::ZERO, amount_out: U256::ZERO });
        }
        // Balancer V2: no Dragon leg — roundtrip via Vault.swap directly.
        if let AnyPool::Balancer(b) = pool {
            if b.v3_router.is_some() {
                println!("[FAIL] pool {:?}: Balancer V3 leg not covered by this harness", meta.id);
                continue;
            }
            let mut evm = make_evm(&rpc, block, ts, Some(base_cache.clone()));
            if !deal(&mut evm, start, CALLER, amount, &mut slots) {
                println!("[FAIL] pool {:?}: deal failed for start token {start:?}", meta.id);
                continue;
            }
            if slots.contains_key(&other) {
                let _ = deal(&mut evm, other, CALLER, U256::ZERO, &mut slots);
            }
            let swap = |evm: &mut ForkEvm, asset_in: Address, asset_out: Address, amt: U256|
                -> Result<(U256, u64), String> {
                let approve = IERC20Check::approveCall { spender: b.vault, amount: U256::MAX }.abi_encode();
                call(evm, asset_in, approve, true)?;
                let data = IBalancerVaultSwap::swapCall {
                    singleSwap: IBalancerVaultSwap::SingleSwap {
                        poolId: b.pool_id,
                        kind: IBalancerVaultSwap::SwapKind::GIVEN_IN,
                        assetIn: asset_in,
                        assetOut: asset_out,
                        amount: amt,
                        userData: Default::default(),
                    },
                    funds: IBalancerVaultSwap::FundManagement {
                        sender: CALLER,
                        fromInternalBalance: false,
                        recipient: CALLER,
                        toInternalBalance: false,
                    },
                    limit: U256::ZERO,
                    deadline: U256::from(DEADLINE),
                }.abi_encode();
                let (out, gas) = call(evm, b.vault, data, true)?;
                Ok((U256::from_be_slice(&out[out.len() - 32..]), gas))
            };
            match swap(&mut evm, start, other, amount) {
                Ok((out1, gas1)) => match swap(&mut evm, other, start, out1) {
                    Ok((got, gas2)) => {
                        let residue = balance_of(&mut evm, other, CALLER);
                        let ok = got * U256::from(100u64) >= amount * U256::from(95u64)
                            && got <= amount && residue.is_zero() && !got.is_zero();
                        if ok { passes += 1; }
                        println!(
                            "[{}] pool {:?} Balancer vault={:?} start={start:?} other={other:?} amount={amount} quote_final={quote_final} leg1_out={out1} executed_final={got} residue_other={residue} gas={}",
                            if ok { "PASS" } else { "FAIL" }, meta.id, b.vault, gas1 + gas2,
                        );
                    }
                    Err(e) => println!("[FAIL] pool {:?} Balancer leg2: {e}", meta.id),
                },
                Err(e) => println!("[FAIL] pool {:?} Balancer leg1 amount={amount} quote_final={quote_final}: {e}", meta.id),
            }
            continue;
        }
        let Some(calldata) = arlanda::executor::encode_dragon_cycle_calldata(
            &cycle, std::slice::from_ref(pool), chain, TokenId::evm(profit), DEADLINE,
        ) else {
            println!("[FAIL] pool {:?} {:?}: encoder returned None (no Dragon branch / router unknown)", meta.id, meta.dex_type);
            continue;
        };

        let mut evm = make_evm(&rpc, block, ts, Some(base_cache.clone()));
        if !deal(&mut evm, start, dragon, amount, &mut slots) {
            println!("[FAIL] pool {:?}: deal failed for start token {start:?}", meta.id);
            continue;
        }
        // Fresh Dragon per pool, so `other` residue starts at 0; only
        // re-zero when the balance slot is already known (probing an
        // unknown token costs 256 slot trials and never matches for
        // native-balance tokens like Arc USDC 0x3600..).
        if slots.contains_key(&other) {
            let _ = deal(&mut evm, other, dragon, U256::ZERO, &mut slots);
        }
        let caller_before = balance_of(&mut evm, profit, CALLER);
        match call(&mut evm, dragon, calldata, true) {
            Ok((_, gas)) => {
                let caller_after = balance_of(&mut evm, profit, CALLER);
                let got = caller_after - caller_before;
                let residue = balance_of(&mut evm, if single { start } else { other }, dragon);
                // got may exceed amount slightly for linear mint/redeem
                // (interest accrual between supply and withdraw).
                let loss_ok = single || got * U256::from(100u64) >= amount * U256::from(95u64);
                let ok = loss_ok && residue.is_zero() && !got.is_zero();
                if ok {
                    passes += 1;
                }
                println!(
                    "[{}] pool {:?} {:?} start={start:?} other={other:?} amount={amount} quote_final={quote_final} executed_final={got} residue_other={residue} gas={gas}",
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
