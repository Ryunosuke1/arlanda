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
use revm::inspector::{Inspector, InspectEvm};
use revm::interpreter::{CallInputs, CallOutcome, InstructionResult, Interpreter, InterpreterTypes};
use alloy_provider::ProviderBuilder;
use std::time::{Duration, Instant};

/// Per-call wall-clock budget for one revm `transact` (env
/// `REVM_CALL_TIMEOUT_MS`, default 10s, `0` disables). A single validation /
/// spot-quote call that runs longer is halted and reported as `None`
/// (skipped) instead of stalling the whole batch — observed on Unichain,
/// where the 42-call hooked-V4 spot pass never finished (900s scan timeout)
/// while the process sat in serial cold state fetches. Note the deadline is
/// only checked between EVM steps: a single blocking state fetch inside one
/// instruction is bounded by the transport timeout (`RPC_TIMEOUT_SECS`),
/// not by this.
fn revm_call_timeout() -> Option<Duration> {
    parse_call_timeout(std::env::var("REVM_CALL_TIMEOUT_MS").ok().as_deref())
}

fn parse_call_timeout(raw: Option<&str>) -> Option<Duration> {
    match raw {
        None => Some(Duration::from_millis(10_000)),
        Some(s) => match s.trim().parse::<u64>() {
            Ok(0) => None,
            Ok(ms) => Some(Duration::from_millis(ms)),
            Err(_) => Some(Duration::from_millis(10_000)),
        },
    }
}

/// Diagnostic + deadline inspector: records the INNERMOST sub-call that
/// reverted (target address and revert output; only when `enabled`, i.e.
/// REVM_TRACE) and halts execution once the per-call deadline passes
/// (checked every 1024 steps so the clock read stays amortized).
#[derive(Default)]
struct RevertTracer {
    enabled: bool,
    /// (target, caller, calldata prefix, revert output) of the innermost
    /// reverting sub-call — selector/args identify e.g. a WETH
    /// `transfer` (settle) vs `transferFrom` (swap-router pull).
    origin: Option<(Address, Address, Vec<u8>, Vec<u8>)>,
    deadline: Option<Instant>,
    steps: u64,
    timed_out: bool,
}
impl RevertTracer {
    fn arm(&mut self, timeout: Option<Duration>) {
        self.deadline = timeout.map(|d| Instant::now() + d);
        self.steps = 0;
        self.timed_out = false;
        self.origin = None;
    }
}
impl<CTX: revm::context_interface::ContextTr, INTR: InterpreterTypes> Inspector<CTX, INTR> for RevertTracer {
    fn step(&mut self, interp: &mut Interpreter<INTR>, _ctx: &mut CTX) {
        if let Some(deadline) = self.deadline {
            self.steps += 1;
            if self.steps % 1024 == 0 && Instant::now() >= deadline {
                self.timed_out = true;
                interp.halt(InstructionResult::OutOfGas);
            }
        }
    }
    fn call_end(&mut self, ctx: &mut CTX, inputs: &CallInputs, outcome: &mut CallOutcome) {
        if self.enabled && self.origin.is_none() && outcome.result.result.is_revert() {
            let input = inputs.input.bytes(ctx);
            self.origin = Some((
                inputs.target_address,
                inputs.caller,
                input[..input.len().min(100)].to_vec(),
                outcome.output().to_vec(),
            ));
        }
    }
}

alloy::sol! {
    #[sol(rpc)]
    interface IExtsload {
        function extsload(bytes32[] calldata slots) external view returns (bytes32[] memory);
    }
}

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
    /// V4 prefetch hint: `(PoolManager, pool_ids)`. When set, a COLD `run()`
    /// batch-reads each pool's fixed state slots from the PoolManager via
    /// `extsload` and seeds the cache, so the swap simulations don't each block on
    /// serial per-slot RPC fetches. Set by the engine before a V4-heavy batch.
    v4_prefetch: Option<(Address, Vec<revm::primitives::B256>)>,
}

impl RevmValidator {
    /// `init_code` is the router CREATE bytecode (creation code ++ constructor
    /// args). It is deployed inside revm on first use.
    pub fn new(rpc_url: String, init_code: Vec<u8>) -> Self {
        Self { rpc_url, init_code, deployed: None, block: 0, warm: None, v4_prefetch: None }
    }

    /// Provide the V4 PoolManager + the PoolIds the next batch will touch, so a
    /// COLD `run()` can warm their fixed state slots in a few batched `extsload`
    /// calls instead of thousands of serial lazy fetches. Cleared after one use.
    pub fn set_v4_prefetch(&mut self, pool_manager: Address, pool_ids: Vec<revm::primitives::B256>) {
        self.v4_prefetch = if pool_ids.is_empty() { None } else { Some((pool_manager, pool_ids)) };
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

    /// DragonArbExecutor validation: like `validate`, but before each call
    /// the fork cache is dealt exactly `amounts[i]` of `token` to the
    /// deployed executor (its prefunded entry consumes full balances, so
    /// the dealt amount IS the cycle input; return = input + profit).
    pub async fn validate_dragon(
        &mut self,
        block: u64,
        evict: Option<&[Address]>,
        calldatas: &[Vec<u8>],
        token: Address,
        amounts: &[[u8; 32]],
    ) -> Result<Vec<Option<([u8; 32], u64)>>, String> {
        let outs = self.run_dealt(block, evict, None, calldatas, Some((token, amounts))).await?;
        Ok(outs.into_iter().map(|o| o.and_then(|(b, gas)| {
            if b.len() >= 32 {
                let mut x = [0u8; 32];
                x.copy_from_slice(&b[b.len() - 32..]);
                Some((x, gas))
            } else { None }
        })).collect())
    }

    /// Simulate a (pending) tx against the forked state at `block`, then read each
    /// `(pool, calldata)` in `reads` in the POST-tx state — but only for pools the
    /// tx actually touched (present in the cache after the commit). Returns outputs
    /// parallel to `reads` (`None` = pool untouched or the read reverted). Cold per
    /// call (no warm cache): a single swap touches only a handful of accounts, so
    /// the lazy fork fetches just those. Addresses cross the alloy/revm boundary as
    /// raw `[u8; 20]` and the value as big-endian `[u8; 32]`, matching this module's
    /// bytes-only bridge. Used by the mempool backrun detector (read-only; the
    /// router is never deployed here, so `init_code` is irrelevant).
    #[allow(clippy::too_many_arguments)] // simulation entry point needs all EVM context parameters
    pub async fn simulate_tx_then_read_pools(
        &self,
        block: u64,
        tx_from: [u8; 20],
        tx_to: [u8; 20],
        tx_value_be: [u8; 32],
        tx_input: Vec<u8>,
        tx_gas: u64,
        reads: &[([u8; 20], Vec<u8>)],
    ) -> Result<Vec<Option<Vec<u8>>>, String> {
        use revm::primitives::U256;
        let urls = crate::resolve_rpc_urls(&[self.rpc_url.as_str()]);
        if urls.is_empty() {
            return Err(format!("bad RPC url: {}", crate::redact_endpoint(&self.rpc_url)));
        }
        let client = crate::build_rpc_client(&urls).await;
        let provider = ProviderBuilder::new().connect_client(client);
        let alloy_db = WrapDatabaseAsync::new(AlloyDB::new(provider, block.into()))
            .ok_or("revm AlloyDB needs a tokio runtime")?;
        let cache_db = CacheDB::new(alloy_db);
        // Arbitrary mempool txs aren't next-nonce (others may be queued ahead);
        // disable the nonce check so the swap simulates. gas_price(0) against the
        // default zero base fee covers the fee side (as in the validation path).
        let mut evm = Context::mainnet()
            .modify_cfg_chained(|c| {
                c.disable_nonce_check = true;
            })
            .with_db(cache_db)
            .build_mainnet();

        // 1. Commit the pending tx (mutates the touched pools' state in the fork).
        let ptx = TxEnv::builder()
            .caller(Address::from(tx_from))
            .kind(TxKind::Call(Address::from(tx_to)))
            .value(U256::from_be_bytes(tx_value_be))
            .data(tx_input.into())
            .gas_limit(tx_gas.clamp(200_000, 30_000_000))
            .gas_price(0)
            .build()
            .map_err(|e| format!("pending tx build: {e:?}"))?;
        match evm.transact_commit(ptx) {
            Ok(ExecutionResult::Success { .. }) => {}
            // A reverted/halted pending tx changes no state ⇒ no backrun.
            Ok(_) => return Ok(vec![None; reads.len()]),
            Err(e) => return Err(format!("pending tx sim: {e:?}")),
        }

        // 2. Which of our pools did the tx touch? (present in the post-commit cache)
        let touched: std::collections::HashSet<Address> =
            evm.ctx.journaled_state.database.cache.accounts.keys().copied().collect();

        // 3. Read post-tx state for touched pools only.
        let mut out: Vec<Option<Vec<u8>>> = Vec::with_capacity(reads.len());
        for (pool, calldata) in reads {
            let addr = Address::from(*pool);
            if !touched.contains(&addr) {
                out.push(None);
                continue;
            }
            let tx = TxEnv::builder()
                .caller(REVM_CALLER)
                .kind(TxKind::Call(addr))
                .data(calldata.clone().into())
                .gas_limit(3_000_000)
                .gas_price(0)
                .build()
                .map_err(|e| format!("read tx build: {e:?}"))?;
            match evm.transact(tx) {
                Ok(r) => match r.result {
                    ExecutionResult::Success { output: Output::Call(b), .. } if !b.is_empty() => {
                        out.push(Some(b.to_vec()))
                    }
                    _ => out.push(None),
                },
                Err(_) => out.push(None),
            }
        }
        Ok(out)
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
        self.run_dealt(block, evict, target, calldatas, None).await
    }

    async fn run_dealt(
        &mut self,
        block: u64,
        evict: Option<&[Address]>,
        target: Option<Address>,
        calldatas: &[Vec<u8>],
        deal: Option<(Address, &[[u8; 32]])>,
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
            return Err(format!("bad RPC url: {}", crate::redact_endpoint(&self.rpc_url)));
        }
        let client = crate::build_rpc_client(&urls).await;
        let provider = ProviderBuilder::new().connect_client(client);
        let prefetch_provider = provider.clone();
        let alloy_db = WrapDatabaseAsync::new(AlloyDB::new(provider, block.into()))
            .ok_or("revm AlloyDB needs a tokio runtime")?;
        let mut cache_db = CacheDB::new(alloy_db);
        if let Some(w) = self.warm.take() {
            cache_db.cache = w; // restore the warm state from the previous batch
        }

        // V4 PREFETCH (cold pass only): the lazy AlloyDB fetches one touched slot
        // per blocking RPC, fully serialized — thousands of round-trips on a cold
        // V4-heavy tick (the ~895-pool hook spot pass). Instead, batch-read each
        // pool's fixed state slots (slot0, feeGrowthGlobal0/1, liquidity) from the
        // PoolManager via `extsload` in a few calls and seed them, so the swap
        // simulations run warm. `REVM_NO_PREFETCH` disables it.
        if warm_before == 0 && std::env::var("REVM_NO_PREFETCH").is_err()
            && let Some((pm, pool_ids)) = self.v4_prefetch.clone() {
                match prefetch_v4_pool_slots(&prefetch_provider, block, pm, &pool_ids).await {
                    Some((code, balance, nonce, kv)) => {
                        let bytecode = revm::bytecode::Bytecode::new_raw(code.into());
                        // code_hash must be computed from bytecode after construction;
                        // using a struct literal would require computing the hash inline,
                        // making the order of evaluation harder to audit.
                        #[allow(clippy::field_reassign_with_default)]
                        let info = {
                            let mut i = revm::state::AccountInfo::default();
                            i.balance = balance;
                            i.nonce = nonce;
                            i.code_hash = bytecode.hash_slow();
                            i.code = Some(bytecode);
                            i
                        };
                        cache_db.insert_account_info(pm, info);
                        for (slot, val) in &kv {
                            let _ = cache_db.insert_account_storage(pm, *slot, *val);
                        }
                        tracing::info!(
                            "revm V4 prefetch: warmed {} state slots across {} pools (PoolManager {:?})",
                            kv.len(), pool_ids.len(), pm
                        );
                    }
                    None => tracing::warn!("revm V4 prefetch: extsload returned nothing — falling back to lazy"),
                }
            }
        self.v4_prefetch = None; // single-use hint

        // Build with a revert tracer (records the innermost reverting sub-call's
        // target+output when REVM_TRACE is set, to pinpoint the empty `0x` revert).
        let trace_on = std::env::var("REVM_TRACE").is_ok() && target.is_none();
        let call_timeout = revm_call_timeout();
        // Optional whole-batch budget (env REVM_BATCH_TIMEOUT_SECS, 0/unset =
        // off): once exceeded, remaining calls are skipped as `None` so a
        // cold-fetch-heavy batch cannot stall the scan indefinitely.
        let batch_budget: Option<Duration> = std::env::var("REVM_BATCH_TIMEOUT_SECS").ok()
            .and_then(|s| s.trim().parse::<u64>().ok()).filter(|&s| s > 0)
            .map(Duration::from_secs);
        let mut evm = Context::mainnet().with_db(cache_db)
            .build_mainnet_with_inspector(RevertTracer { enabled: trace_on, ..Default::default() });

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

        // Only diagnose the ROUTER multicall path (target=None); the spot pass
        // (target=Some quoter) reverts-to-return by design, which isn't a fault.
        let diag = std::env::var("REVM_DIAG").is_ok() && target.is_none();
        let mut diag_left = 5i32;
        // Dragon deal: discover the ERC20 balance mapping slot by trial
        // (probe write + balanceOf), then re-deal the exact input amount
        // before every call (calls are non-committed, so pool state is
        // untouched; the dealt slot lives in the cache DB).
        let deal_slot: Option<revm::primitives::U256> = match deal {
            Some((token, _)) => {
                let probe = revm::primitives::U256::from(0xdeadbeefu64);
                let mut found = None;
                for slot in 0u64..256 {
                    let mut preimage = [0u8; 64];
                    preimage[12..32].copy_from_slice(tgt.as_slice());
                    preimage[32..].copy_from_slice(&revm::primitives::U256::from(slot).to_be_bytes::<32>());
                    let key = alloy::primitives::keccak256(preimage);
                    let slot_key = revm::primitives::U256::from_be_bytes(key.0);
                    let _ = evm.ctx.journaled_state.database
                        .insert_account_storage(token, slot_key, probe);
                    // balanceOf(tgt)
                    let mut cd = vec![0x70, 0xa0, 0x82, 0x31];
                    cd.extend_from_slice(&[0u8; 12]);
                    cd.extend_from_slice(tgt.as_slice());
                    let tx = TxEnv::builder().caller(REVM_CALLER)
                        .kind(TxKind::Call(token)).data(cd.into())
                        .gas_limit(1_000_000).gas_price(0).build()
                        .map_err(|e| format!("deal probe tx: {e:?}"))?;
                    evm.inspector.arm(call_timeout);
                    if let Ok(r) = evm.inspect_tx(tx) {
                        if let ExecutionResult::Success { output: Output::Call(b), .. } = r.result {
                            if b.len() >= 32
                                && revm::primitives::U256::from_be_slice(&b[b.len()-32..]) == probe {
                                found = Some(slot_key);
                                break;
                            }
                        }
                    }
                }
                match found {
                    Some(k) => Some(k),
                    None => return Err(format!("deal: balance slot not found for {token:?}")),
                }
            }
            None => None,
        };
        let mut out = Vec::with_capacity(calldatas.len());
        let batch_start = Instant::now();
        let mut timed_out_calls = 0usize;
        let mut budget_skipped = 0usize;
        for (call_idx, data) in calldatas.iter().enumerate() {
            if let Some(budget) = batch_budget
                && batch_start.elapsed() >= budget {
                    budget_skipped = calldatas.len() - call_idx;
                    tracing::warn!(
                        "revm batch budget {:?} exceeded at call {}/{} → skipping {} remaining call(s) as None",
                        budget, call_idx, calldatas.len(), budget_skipped
                    );
                    out.resize(calldatas.len(), None);
                    break;
                }
            if let (Some((token, amounts)), Some(slot_key)) = (deal, deal_slot) {
                let amt = amounts.get(call_idx).copied().unwrap_or([0u8; 32]);
                let _ = evm.ctx.journaled_state.database.insert_account_storage(
                    token, slot_key, revm::primitives::U256::from_be_bytes(amt));
            }
            let tx = TxEnv::builder()
                .caller(REVM_CALLER)
                .kind(TxKind::Call(tgt))
                .data(data.clone().into())
                .gas_limit(15_000_000)
                .gas_price(0)
                .build()
                .map_err(|e| format!("tx build: {e:?}"))?;
            evm.inspector.arm(call_timeout);
            let call_start = Instant::now();
            let res = evm.inspect_tx(tx);
            let call_elapsed = call_start.elapsed();
            if evm.inspector.timed_out {
                timed_out_calls += 1;
                tracing::warn!(
                    "revm call {}/{} → {:?} exceeded per-call timeout {:?} (elapsed {:?}); skipped as None",
                    call_idx, calldatas.len(), tgt,
                    call_timeout.unwrap_or_default(), call_elapsed
                );
            } else if call_elapsed >= Duration::from_secs(2) {
                tracing::info!(
                    "revm slow call {}/{} → {:?} took {:?} (batch elapsed {:?})",
                    call_idx, calldatas.len(), tgt, call_elapsed, batch_start.elapsed()
                );
            }
            if call_idx > 0 && call_idx % 256 == 0 {
                tracing::info!(
                    "revm progress {}/{} calls, batch elapsed {:?}, timed_out={}",
                    call_idx, calldatas.len(), batch_start.elapsed(), timed_out_calls
                );
            }
            if evm.inspector.timed_out {
                // The halt may have hit an inner frame the caller caught;
                // the result is not trustworthy either way.
                out.push(None);
                continue;
            }
            match res {
                Ok(r) => {
                    let gas = r.result.tx_gas_used();
                    match r.result {
                        ExecutionResult::Success { output: Output::Call(b), .. } => {
                            out.push(Some((b.to_vec(), gas)))
                        }
                        other => {
                            if diag && diag_left > 0 {
                                diag_left -= 1;
                                match &other {
                                    ExecutionResult::Revert { output, .. } => tracing::warn!(
                                        "REVM_DIAG revert output=0x{}", alloy::hex::encode(output)
                                    ),
                                    ExecutionResult::Halt { reason, .. } => tracing::warn!(
                                        "REVM_DIAG halt {:?}", reason
                                    ),
                                    _ => {}
                                }
                                // Innermost reverting sub-call (the origin of an
                                // otherwise-empty top-level revert).
                                if let Some((tgt_addr, caller, input, outp)) = evm.inspector.origin.take() {
                                    tracing::warn!(
                                        "REVM_TRACE deepest-revert target={:?} caller={:?} input=0x{} output=0x{}",
                                        tgt_addr, caller,
                                        alloy::hex::encode(&input),
                                        alloy::hex::encode(&outp)
                                    );
                                }
                            }
                            out.push(None)
                        }
                    }
                }
                Err(e) => {
                    if diag && diag_left > 0 { diag_left -= 1; tracing::warn!("REVM_DIAG transact err: {e:?}"); }
                    out.push(None)
                }
            }
        }
        if timed_out_calls > 0 || budget_skipped > 0 {
            tracing::warn!(
                "revm run finished with {} timed-out call(s), {} budget-skipped, batch elapsed {:?}",
                timed_out_calls, budget_skipped, batch_start.elapsed()
            );
        }
        // Reclaim the (now warmer) cache for the next call.
        self.warm = Some(evm.ctx.journaled_state.database.cache);
        Ok(out)
    }
}

/// Batch-read the fixed Uniswap V4 pool state slots for every `pool_id` from the
/// PoolManager and return them as `(code, balance, nonce, [(slot, value)])` ready
/// to seed into revm's cache for the PoolManager account.
///
/// V4 stores each pool's `Pool.State` in the PoolManager at
/// `base = keccak256(poolId ++ uint256(POOLS_SLOT))` with `POOLS_SLOT = 6`
/// (StateLibrary). The fixed (always-accessed-by-a-swap) members are:
///   base+0 = slot0 (sqrtPriceX96 | tick | protocolFee | lpFee)
///   base+1 = feeGrowthGlobal0X128
///   base+2 = feeGrowthGlobal1X128
///   base+3 = liquidity
/// (The `ticks`/`tickBitmap` nested mappings at base+4/+5 are data-dependent and
/// left to lazy fetch — a tiny spot probe rarely crosses a tick.) Slots are read
/// in bounded chunks via `extsload(bytes32[])` — a handful of calls for hundreds
/// of pools, vs thousands of serial lazy `eth_getStorageAt`. Verified on Unichain:
/// the derived slots reproduce StateView's getSlot0/getLiquidity exactly.
async fn prefetch_v4_pool_slots<P>(
    provider: &P,
    block: u64,
    pool_manager: Address,
    pool_ids: &[revm::primitives::B256],
) -> Option<(Vec<u8>, revm::primitives::U256, u64, Vec<(revm::primitives::U256, revm::primitives::U256)>)>
where
    P: alloy_provider::Provider + Clone + Send + Sync + 'static,
{
    use alloy::eips::BlockId;
    use revm::primitives::{keccak256, B256, U256};

    const POOLS_SLOT: u64 = 6;
    // Chunk so a single `extsload(bytes32[])` stays well under RPC response limits.
    let chunk_pools: usize = std::env::var("REVM_PREFETCH_CHUNK").ok()
        .and_then(|s| s.parse().ok()).filter(|&n| n > 0).unwrap_or(150);
    let block_id = BlockId::from(block);
    let provider = provider.clone();

    // Build the 4 fixed slots per pool, tracking the parallel slot list for seeding.
    let slot6 = U256::from(POOLS_SLOT).to_be_bytes::<32>();
    let mut all_slots: Vec<B256> = Vec::with_capacity(pool_ids.len() * 4);
    for pid in pool_ids {
        let mut buf = [0u8; 64];
        buf[..32].copy_from_slice(pid.as_slice());
        buf[32..].copy_from_slice(&slot6);
        let base = U256::from_be_bytes(keccak256(buf).0);
        for off in 0u64..4 {
            all_slots.push(B256::from((base + U256::from(off)).to_be_bytes::<32>()));
        }
    }

    // extsload in bounded chunks (chunk_pools pools → chunk_pools*4 slots/call).
    let mut kv: Vec<(U256, U256)> = Vec::with_capacity(all_slots.len());
    let mut got_any = false;
    for chunk in all_slots.chunks(chunk_pools * 4) {
        let ext = IExtsload::new(pool_manager, &provider);
        match ext.extsload(chunk.to_vec()).block(block_id).call().await {
            Ok(values) => {
                got_any = true;
                for (slot, val) in chunk.iter().zip(values) {
                    kv.push((
                        U256::from_be_bytes(slot.0),
                        U256::from_be_bytes(val.0),
                    ));
                }
            }
            Err(e) => {
                tracing::warn!("revm V4 prefetch extsload chunk failed: {e}");
            }
        }
    }
    if !got_any {
        return None;
    }

    // PoolManager account info (code/balance/nonce) — one fetch each; without it
    // the storage inserts would lazy-load the account.
    let code = provider.get_code_at(pool_manager).block_id(block_id).await.ok()
        .map(|b| b.to_vec()).unwrap_or_default();
    let balance = provider.get_balance(pool_manager).block_id(block_id).await.unwrap_or(U256::ZERO);
    let nonce = provider.get_transaction_count(pool_manager).block_id(block_id).await.unwrap_or(0);

    Some((code, balance, nonce, kv))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_timeout_parsing() {
        assert_eq!(parse_call_timeout(None), Some(Duration::from_millis(10_000)));
        assert_eq!(parse_call_timeout(Some("0")), None);
        assert_eq!(parse_call_timeout(Some("2500")), Some(Duration::from_millis(2_500)));
        assert_eq!(parse_call_timeout(Some("junk")), Some(Duration::from_millis(10_000)));
    }
}
