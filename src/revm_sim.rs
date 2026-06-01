//! Local EVM validation via revm — execute `router.multicall` calldata in-process
//! against a forked state, with no per-call RPC. Replaces the RPC `eth_call`
//! validation: ~hundreds of µs per cycle, thousands/sec, no RPS pressure.
//!
//! This module owns its own `alloy-provider` 2.x (revm's AlloyDB requires it) and
//! bridges to the engine's alloy 1.0 world via raw bytes only — the router is a
//! `[u8; 20]`, calldata is `Vec<u8>`, and each result is the 32-byte `multicall`
//! return (the profit) or `None` on revert. The caller rebuilds its own `U256`.
//!
//! One `evm` is built per batch and reused across all candidate calldatas, so the
//! forked state warms once (the touched pools are lazily fetched on first access
//! and cached for the rest of the batch).

use revm::{
    context::{Context, TxEnv},
    context_interface::result::{ExecutionResult, Output},
    database::{AlloyDB, Cache, CacheDB},
    database_interface::WrapDatabaseAsync,
    primitives::{address, Address, TxKind},
    ExecuteCommitEvm, ExecuteEvm, MainBuilder, MainContext,
};
use alloy_provider::ProviderBuilder;

/// Unused EOA used as the in-revm router deployer. Its `CREATE(addr, 0)` is
/// deterministic, so the injected router lands at a stable address every re-warm.
const REVM_DEPLOYER: Address = address!("00000000000000000000000000000000ad1a0da0");

/// Separate EOA that *calls* the validation multicalls. It must differ from
/// [`REVM_DEPLOYER`]: the deploy is committed (deployer nonce 0→1), so reusing
/// the deployer as caller would fail revm's nonce check ("nonce too low") and
/// every multicall would revert. This caller stays at nonce 0 (the validation
/// txs are non-committed), so its `TxEnv` default nonce always matches.
const REVM_CALLER: Address = address!("00000000000000000000000000000000ca11e500");

/// Persistent revm validator — keeps the forked state cache warm across calls so
/// only the FIRST validation pays the lazy RPC fetch; subsequent ones are pure
/// local execution (sub-second for hundreds of cycles). The warmed `Cache` is
/// reclaimed from the evm after each batch and re-injected into the next.
///
/// Event-driven diff-update: the caller passes the exact set of pools that an
/// incremental Sync/Swap log poll updated this tick; only those are evicted from
/// the warm cache (so they re-fetch at the new block) and every unchanged pool
/// stays warm. `None` ⇒ a full refresh happened ⇒ re-warm everything. Driving
/// eviction off logs (not a reserve-value diff) avoids false evictions from
/// refresh-path inconsistencies.
pub struct RevmValidator {
    rpc_url: String,
    /// Router CREATE bytecode (creation code ++ abi-encoded constructor args). The
    /// router is *deployed inside revm* via `CREATE` rather than read from a
    /// real on-chain address — so live monitoring works against a raw RPC (dRPC)
    /// with no anvil fork and no real deployment. `CREATE` runs the constructor,
    /// so the V4-PoolManager immutable is baked into the runtime code correctly.
    init_code: Vec<u8>,
    /// Address the router deployed to (set on first `CREATE`); reset to `None`
    /// whenever the warm cache is fully dropped so it re-deploys.
    deployed: Option<Address>,
    block: u64,
    warm: Option<Cache>,
}

impl RevmValidator {
    /// `init_code` is the router CREATE bytecode (creation code ++ constructor
    /// args). It is deployed inside revm on first use.
    pub fn new(rpc_url: String, init_code: Vec<u8>) -> Self {
        Self { rpc_url, init_code, deployed: None, block: 0, warm: None }
    }

    /// Validate `calldatas` against the in-revm router at `block`. `evict` is the
    /// exact set of pools to drop from the warm cache (the log-changed pools);
    /// `None` drops the whole cache (full re-warm). Returns the 32-byte
    /// `multicall` return (profit) + gas per calldata, or `None` on revert.
    pub async fn validate(
        &mut self,
        block: u64,
        evict: Option<&[Address]>,
        calldatas: &[Vec<u8>],
    ) -> Result<Vec<Option<([u8; 32], u64)>>, String> {
        // target = None ⇒ "the router" (deploy it if needed, target the deployed addr).
        let outs = self.run(block, evict, None, calldatas).await?;
        Ok(outs.into_iter().map(|o| o.and_then(|(b, gas)| {
            if b.len() >= 32 {
                let mut x = [0u8; 32];
                x.copy_from_slice(&b[b.len() - 32..]);
                Some((x, gas))
            } else { None }
        })).collect())
    }

    /// Run each calldata as a `Call` to `target` against the warm forked state,
    /// returning the full return bytes + gas per calldata (`None` on revert). Used
    /// for revm-quoting hooked V4 pools' spot (a real on-chain quoter target).
    /// `evict` applies the warm-cache eviction (pass `Some(&[])` to skip it when a
    /// prior call this tick already evicted).
    pub async fn call_outputs(
        &mut self,
        block: u64,
        evict: Option<&[Address]>,
        target: Address,
        calldatas: &[Vec<u8>],
    ) -> Result<Vec<Option<(Vec<u8>, u64)>>, String> {
        self.run(block, evict, Some(target), calldatas).await
    }

    /// Shared session: evict + (re)build the evm with the warm cache reinjected,
    /// resolve the target (deploying the router in-revm when `target` is `None`),
    /// run every calldata, then reclaim the warmed cache. `target == None` means
    /// "the injected router"; `Some(addr)` calls a real on-chain address.
    async fn run(
        &mut self,
        block: u64,
        evict: Option<&[Address]>,
        target: Option<Address>,
        calldatas: &[Vec<u8>],
    ) -> Result<Vec<Option<(Vec<u8>, u64)>>, String> {
        let warm_before = self.warm.as_ref().map(|c| c.accounts.len()).unwrap_or(0);
        match evict {
            None => {
                self.warm = None; // full refresh — re-warm everything
                self.deployed = None; // router was in the warm cache; re-deploy
            }
            Some(list) => {
                if let Some(cache) = &mut self.warm {
                    for id in list {
                        cache.accounts.remove(id);
                    }
                }
            }
        }
        self.block = block;
        // Retry/backoff on the state-fetch transport: the lazy fork issues one
        // blocking RPC per touched slot (thousands on a cold tick), so a single
        // 429 / timeout would otherwise abort the whole validation. The layer
        // backs off and retries instead. RPC_MAX_RETRIES / RPC_BACKOFF_MS /
        // RPC_CUPS tune it (defaults: 10 retries, 400ms, 700 CU/s).
        // RPC_URLS (csv) load-balances the lazy-fork state fetches across providers;
        // else falls back to the single rpc_url this validator was built with. Each
        // endpoint carries the retry/backoff layer.
        let urls = crate::resolve_rpc_urls(&[self.rpc_url.as_str()]);
        if urls.is_empty() {
            return Err(format!("bad RPC url: {}", self.rpc_url));
        }
        let client = crate::build_rpc_client(&urls);
        let provider = ProviderBuilder::new().connect_client(client);
        let alloy_db = WrapDatabaseAsync::new(AlloyDB::new(provider, block.into()))
            .ok_or("revm AlloyDB needs a tokio runtime")?;
        let mut cache_db = CacheDB::new(alloy_db);
        if let Some(w) = self.warm.take() {
            cache_db.cache = w; // restore the warm state from the previous batch
        }
        let mut evm = Context::mainnet().with_db(cache_db).build_mainnet();

        // Resolve the call target. `None` ⇒ deploy the router in-revm (once per
        // warm-session) and target the deployed address.
        let tgt = match target {
            Some(a) => a,
            None => {
                if self.deployed.is_none() {
                    let create = TxEnv::builder()
                        .caller(REVM_DEPLOYER)
                        .kind(TxKind::Create)
                        .data(self.init_code.clone().into())
                        .gas_limit(10_000_000)
                        .gas_price(0)
                        .build()
                        .map_err(|e| format!("router create tx build: {e:?}"))?;
                    let r = evm.transact_commit(create)
                        .map_err(|e| format!("router deploy: {e:?}"))?;
                    match r {
                        ExecutionResult::Success { output: Output::Create(_, Some(a)), .. } => {
                            tracing::info!("revm: injected router deployed at {a:?}");
                            self.deployed = Some(a);
                        }
                        other => return Err(format!("router deploy failed: {other:?}")),
                    }
                }
                self.deployed.expect("router deployed above")
            }
        };
        tracing::info!(
            "revm run: {} calls → {:?}, block {}, warm_accounts={} evicted={}",
            calldatas.len(), tgt, block, warm_before,
            evict.map(|l| l.len() as i64).unwrap_or(-1)
        );

        let mut out = Vec::with_capacity(calldatas.len());
        for data in calldatas {
            let tx = TxEnv::builder()
                .caller(REVM_CALLER)
                .kind(TxKind::Call(tgt))
                .data(data.clone().into())
                .gas_limit(15_000_000)
                .gas_price(0)
                .build()
                .map_err(|e| format!("tx build: {e:?}"))?;
            match evm.transact(tx) {
                Ok(r) => {
                    let gas = r.result.tx_gas_used();
                    match r.result {
                        ExecutionResult::Success { output: Output::Call(b), .. } => {
                            out.push(Some((b.to_vec(), gas)))
                        }
                        _ => out.push(None),
                    }
                }
                Err(_) => out.push(None),
            }
        }
        // Reclaim the (now warmer) cache for the next call.
        self.warm = Some(evm.ctx.journaled_state.database.cache);
        Ok(out)
    }
}

/// Simulate each `multicall` calldata against the router on a state fork pinned at
/// `block`, returning the 32-byte return value (profit) per calldata, or `None`
/// if that call reverted. The router's code + touched pool state are lazily
/// fetched from `rpc_url` once and cached for the whole batch.
pub async fn validate_multicalls(
    rpc_url: &str,
    block: u64,
    router: [u8; 20],
    calldatas: &[Vec<u8>],
) -> Result<Vec<Option<[u8; 32]>>, String> {
    let provider = ProviderBuilder::new()
        .connect_http(rpc_url.parse().map_err(|e| format!("bad RPC url: {e}"))?);
    let alloy_db = WrapDatabaseAsync::new(AlloyDB::new(provider, block.into()))
        .ok_or("revm AlloyDB needs a tokio runtime")?;
    let cache_db = CacheDB::new(alloy_db);
    let mut evm = Context::mainnet().with_db(cache_db).build_mainnet();

    let router = Address::from(router);
    let mut out = Vec::with_capacity(calldatas.len());
    for data in calldatas {
        let tx = TxEnv::builder()
            .kind(TxKind::Call(router))
            .data(data.clone().into())
            .gas_limit(15_000_000)
            .gas_price(0)
            .build()
            .map_err(|e| format!("tx build: {e:?}"))?;
        match evm.transact(tx) {
            Ok(r) => match r.result {
                ExecutionResult::Success { output: Output::Call(b), .. } if b.len() >= 32 => {
                    let mut buf = [0u8; 32];
                    buf.copy_from_slice(&b[b.len() - 32..]);
                    out.push(Some(buf));
                }
                _ => out.push(None), // revert / no return data
            },
            Err(_) => out.push(None),
        }
    }
    Ok(out)
}
