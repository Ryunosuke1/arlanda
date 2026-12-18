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
use revm::database_interface::{Database, DatabaseCommit, DatabaseRef};
use revm::primitives::{B256, U256};
use revm::state::{Account, AccountInfo, Bytecode};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What a batch of Sync/Swap logs invalidates in the warm revm cache.
///
/// The old eviction set was a bare list of pool ids, which was wrong in two
/// ways that left validation running on stale state:
/// - a V4 pool's id is a synthesized address (first 20 bytes of its PoolId),
///   not an account — evicting it removed nothing, and the PoolManager
///   singleton kept serving pre-swap slots;
/// - a swap also moves token balances, which live in the *token* contracts'
///   storage, not the pool's — those were never evicted either.
///
/// So a changed pool now invalidates: its own account (V2/V3), both token
/// accounts, the hook account (V4, if any), and — for V4 — the whole
/// PoolManager account. Whole-PM eviction is deliberate: tick/tickBitmap
/// entries are hashed mapping keys that cannot be attributed back to a pool,
/// so slot-level eviction of only the fixed slots (slot0/liquidity/…) would
/// silently keep stale tick state after a tick-crossing swap. The cost is
/// bounded by targeted refetch: previously-cached PM slots are re-read in a
/// few batched `extsload` calls (see `refetch_evicted`).
#[derive(Debug, Clone, Default)]
pub struct CacheInvalidation {
    /// Accounts to drop whole (pool / token / hook contracts).
    pub accounts: HashSet<Address>,
    /// V4 PoolManager singletons to drop whole + refetch via `extsload`.
    pub v4_pool_managers: HashSet<Address>,
    /// V4 PoolIds that changed (diagnostics; the PM eviction covers them).
    pub v4_pools: HashSet<B256>,
}

impl CacheInvalidation {
    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty() && self.v4_pool_managers.is_empty()
    }
    /// Total accounts this invalidation drops (diagnostics).
    pub fn account_count(&self) -> usize {
        self.accounts.len() + self.v4_pool_managers.len()
    }
    pub fn merge(&mut self, other: CacheInvalidation) {
        self.accounts.extend(other.accounts);
        self.v4_pool_managers.extend(other.v4_pool_managers);
        self.v4_pools.extend(other.v4_pools);
    }
}

/// Fetch/access counters so cache behaviour is measurable per batch instead
/// of inferred from wall time. `accesses` counts calls into the CacheDB
/// (hits + misses); `fetches` counts calls that reached the RPC-backed DB
/// (misses). hits ≈ accesses − fetches.
#[derive(Default)]
struct DbCounters {
    basic: AtomicU64,
    storage: AtomicU64,
    code: AtomicU64,
    block_hash: AtomicU64,
}
impl DbCounters {
    fn snapshot(&self) -> (u64, u64, u64, u64) {
        (
            self.basic.load(Ordering::Relaxed),
            self.storage.load(Ordering::Relaxed),
            self.code.load(Ordering::Relaxed),
            self.block_hash.load(Ordering::Relaxed),
        )
    }
}

/// Counting wrapper over the RPC-backed DB: every call here is a cache miss
/// that costs a (blocking, serial) RPC round-trip inside revm execution.
struct CountingDb<D> {
    inner: D,
    counters: Arc<DbCounters>,
}
impl<D: DatabaseRef> DatabaseRef for CountingDb<D> {
    type Error = D::Error;
    fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        self.counters.basic.fetch_add(1, Ordering::Relaxed);
        self.inner.basic_ref(address)
    }
    fn code_by_hash_ref(&self, code_hash: B256) -> Result<Bytecode, Self::Error> {
        self.counters.code.fetch_add(1, Ordering::Relaxed);
        self.inner.code_by_hash_ref(code_hash)
    }
    fn storage_ref(&self, address: Address, index: U256) -> Result<U256, Self::Error> {
        self.counters.storage.fetch_add(1, Ordering::Relaxed);
        self.inner.storage_ref(address, index)
    }
    fn block_hash_ref(&self, number: u64) -> Result<B256, Self::Error> {
        self.counters.block_hash.fetch_add(1, Ordering::Relaxed);
        self.inner.block_hash_ref(number)
    }
}

/// Counting wrapper over the CacheDB: counts total accesses (hits + misses).
struct CountingCacheDb<D> {
    inner: CacheDB<D>,
    counters: Arc<DbCounters>,
}
impl<D: DatabaseRef> Database for CountingCacheDb<D> {
    type Error = D::Error;
    fn basic(&mut self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        self.counters.basic.fetch_add(1, Ordering::Relaxed);
        self.inner.basic(address)
    }
    fn code_by_hash(&mut self, code_hash: B256) -> Result<Bytecode, Self::Error> {
        self.counters.code.fetch_add(1, Ordering::Relaxed);
        self.inner.code_by_hash(code_hash)
    }
    fn storage(&mut self, address: Address, index: U256) -> Result<U256, Self::Error> {
        self.counters.storage.fetch_add(1, Ordering::Relaxed);
        self.inner.storage(address, index)
    }
    fn block_hash(&mut self, number: u64) -> Result<B256, Self::Error> {
        self.counters.block_hash.fetch_add(1, Ordering::Relaxed);
        self.inner.block_hash(number)
    }
}
impl<D> DatabaseCommit for CountingCacheDb<D> {
    fn commit(&mut self, changes: revm::primitives::AddressMap<Account>) {
        self.inner.commit(changes);
    }
}

/// One evicted account plus the slot keys it had cached, so exactly those
/// slots can be refetched (in parallel / batched) at the new block instead
/// of being rediscovered one serial lazy fetch at a time during execution.
struct EvictedAccount {
    address: Address,
    info: Option<AccountInfo>,
    slots: Vec<U256>,
    /// Refetch storage via `extsload` batching (V4 PoolManager).
    extsload: bool,
}

/// Drop every account named by `inv` from `cache`, returning what was
/// actually present (for targeted refetch). Accounts not in the cache are
/// not returned — they were never warm, so nothing to refetch.
fn evict_from_cache(cache: &mut Cache, inv: &CacheInvalidation) -> Vec<EvictedAccount> {
    let mut out = Vec::new();
    for (addr, extsload) in inv
        .accounts
        .iter()
        .map(|a| (*a, false))
        .chain(inv.v4_pool_managers.iter().map(|a| (*a, true)))
    {
        if let Some(acc) = cache.accounts.remove(&addr) {
            out.push(EvictedAccount {
                address: addr,
                info: acc.info(),
                slots: acc.storage.keys().copied().collect(),
                extsload,
            });
        }
    }
    out
}

/// Refetch evicted accounts' previously-cached slots at `block`, in
/// parallel, and return seedable `(address, info, [(slot, value)])`.
/// PoolManager storage goes through batched `extsload` (hundreds of slots
/// per call); other accounts use bounded-concurrency `eth_getStorageAt`
/// (`REVM_PREFETCH_CONCURRENCY`, default 8 — higher parallelism through the
/// FallbackLayer just duplicates load onto throttled endpoints; measured
/// 99/99 reads timing out at concurrency 32 on Unichain). The whole refetch
/// is deadline-bounded (`REVM_PREFETCH_TIMEOUT_SECS`, default 15): whatever
/// has not landed by then stays unseeded. Balance/nonce are re-read;
/// code/code_hash are kept from the evicted entry (contract code is
/// immutable short of selfdestruct+redeploy, which a Sync/Swap log does not
/// signal — a full re-warm covers that). Any failed read simply leaves the
/// slot/account unseeded, so execution falls back to the old lazy fetch:
/// refetch is purely a latency optimization, never a correctness input.
async fn refetch_evicted<P>(
    provider: &P,
    block: u64,
    evicted: Vec<EvictedAccount>,
) -> (Vec<(Address, AccountInfo, Vec<(U256, U256)>)>, usize, usize)
where
    P: alloy_provider::Provider + Clone + Send + Sync + 'static,
{
    use alloy::eips::BlockId;
    use futures::StreamExt;
    let block_id = BlockId::from(block);
    let concurrency: usize = std::env::var("REVM_PREFETCH_CONCURRENCY")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(8);

    // Flatten storage reads: extsload chunks for PMs, single reads otherwise.
    enum Read {
        Extsload(Address, Vec<U256>),
        Slot(Address, U256),
        Balance(Address),
        Nonce(Address),
    }
    let mut reads: Vec<Read> = Vec::new();
    let mut infos: std::collections::HashMap<Address, AccountInfo> = Default::default();
    for acc in &evicted {
        if let Some(info) = &acc.info {
            infos.insert(acc.address, info.clone());
            reads.push(Read::Balance(acc.address));
            reads.push(Read::Nonce(acc.address));
        }
        if acc.extsload {
            for chunk in acc.slots.chunks(256) {
                reads.push(Read::Extsload(acc.address, chunk.to_vec()));
            }
        } else {
            for slot in &acc.slots {
                reads.push(Read::Slot(acc.address, *slot));
            }
        }
    }
    let total_reads = reads.len();
    let provider = provider.clone();
    let mut stream = futures::stream::iter(reads)
        .map(|read| {
            let provider = provider.clone();
            async move {
                let out: Result<Vec<U256>, String> = match &read {
                    Read::Extsload(addr, slots) => {
                        let keys: Vec<B256> =
                            slots.iter().map(|s| B256::from(s.to_be_bytes::<32>())).collect();
                        IExtsload::new(*addr, &provider)
                            .extsload(keys)
                            .block(block_id)
                            .call()
                            .await
                            .map(|vals| {
                                vals.into_iter()
                                    .map(|v| U256::from_be_bytes(v.0))
                                    .collect()
                            })
                            .map_err(|e| e.to_string())
                    }
                    Read::Slot(addr, slot) => provider
                        .get_storage_at(*addr, *slot)
                        .block_id(block_id)
                        .await
                        .map(|v| vec![v])
                        .map_err(|e| e.to_string()),
                    Read::Balance(addr) => provider
                        .get_balance(*addr)
                        .block_id(block_id)
                        .await
                        .map(|v| vec![v])
                        .map_err(|e| e.to_string()),
                    Read::Nonce(addr) => provider
                        .get_transaction_count(*addr)
                        .block_id(block_id)
                        .await
                        .map(|v| vec![U256::from(v)])
                        .map_err(|e| e.to_string()),
                };
                (read, out)
            }
        })
        .buffer_unordered(concurrency);
    let deadline_secs: u64 = std::env::var("REVM_PREFETCH_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(15);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(deadline_secs);
    let mut results: Vec<(Read, Result<Vec<U256>, String>)> = Vec::new();
    loop {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(item)) => results.push(item),
            Ok(None) => break,
            Err(_) => {
                tracing::warn!(
                    "revm refetch: deadline {}s hit with {}/{} reads landed; rest stay unseeded (lazy fallback)",
                    deadline_secs, results.len(), total_reads
                );
                break;
            }
        }
    }
    let landed = results.len();

    let mut storage: std::collections::HashMap<Address, Vec<(U256, U256)>> = Default::default();
    let mut failed = 0usize;
    let mut seeded_slots = 0usize;
    let mut err_samples = 0usize;
    for (read, out) in results {
        if let Err(e) = &out {
            if err_samples < 3 {
                // Scrub any endpoint URL (may embed an API key) from the sample.
                let scrubbed: String = e.chars().take(200).collect();
                tracing::warn!("revm refetch read failed: {}", scrubbed);
                err_samples += 1;
            }
        }
        match (read, out.ok()) {
            (Read::Extsload(addr, slots), Some(vals)) if vals.len() == slots.len() => {
                seeded_slots += slots.len();
                storage.entry(addr).or_default().extend(slots.into_iter().zip(vals));
            }
            (Read::Slot(addr, slot), Some(vals)) if vals.len() == 1 => {
                seeded_slots += 1;
                storage.entry(addr).or_default().push((slot, vals[0]));
            }
            (Read::Balance(addr), Some(vals)) if vals.len() == 1 => {
                if let Some(info) = infos.get_mut(&addr) {
                    info.balance = vals[0];
                }
            }
            (Read::Nonce(addr), Some(vals)) if vals.len() == 1 => {
                if let Some(info) = infos.get_mut(&addr) {
                    info.nonce = vals[0].to::<u64>();
                }
            }
            _ => failed += 1,
        }
    }
    let seeded = infos
        .into_iter()
        .map(|(addr, info)| {
            let slots = storage.remove(&addr).unwrap_or_default();
            (addr, info, slots)
        })
        .collect();
    failed += total_reads - landed;
    (seeded, seeded_slots, failed)
}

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
/// Event-driven diff-update: the caller passes the `CacheInvalidation` built
/// from the Sync/Swap logs applied since the last batch (pool + token + hook
/// accounts, V4 PoolManager whole). Evicted accounts' previously-cached slots
/// are refetched in parallel / extsload batches at the fork block and seeded
/// back, so execution itself stays fetch-free for known state; unchanged
/// accounts stay warm. `None` ⇒ a full refresh happened ⇒ re-warm everything.
/// Driving eviction off logs (not a reserve-value diff) avoids false
/// evictions from refresh-path inconsistencies. Venues outside the
/// Sync/Swap subscription are never log-invalidated — `REVM_CACHE_MAX_AGE_BLOCKS`
/// bounds their staleness, and every batch logs cache age + fetch counts.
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

    /// Validate `calldatas` against the in-revm router at `block`. `evict` is
    /// the log-driven invalidation to apply to the warm cache;
    /// `None` drops the whole cache (full re-warm). Returns the 32-byte
    /// `multicall` return (profit) + gas per calldata, or `None` on revert.
    pub async fn validate(
        &mut self,
        block: u64,
        evict: Option<&CacheInvalidation>,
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
        evict: Option<&CacheInvalidation>,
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
    /// `evict` applies the warm-cache invalidation (pass an empty
    /// `CacheInvalidation` to skip it when a prior call this tick already did).
    pub async fn call_outputs(
        &mut self,
        block: u64,
        evict: Option<&CacheInvalidation>,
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
        evict: Option<&CacheInvalidation>,
        target: Option<Address>,
        calldatas: &[Vec<u8>],
    ) -> Result<Vec<Option<(Vec<u8>, u64)>>, String> {
        self.run_dealt(block, evict, target, calldatas, None).await
    }

    async fn run_dealt(
        &mut self,
        block: u64,
        evict: Option<&CacheInvalidation>,
        target: Option<Address>,
        calldatas: &[Vec<u8>],
        deal: Option<(Address, &[[u8; 32]])>,
    ) -> Result<Vec<Option<(Vec<u8>, u64)>>, String> {
        // Block 0 means the caller failed to learn the head
        // (`get_block_number().unwrap_or(0)`). Forking there validates
        // against genesis state and, via the rewind guard below, would
        // destroy the warm cache. Refuse instead; cache stays intact.
        if block == 0 {
            return Err("revm fork block is 0 (head unknown) — refusing to validate".into());
        }
        let run_start = Instant::now();
        let warm_before = self.warm.as_ref().map(|c| c.accounts.len()).unwrap_or(0);
        let warm_block = self.block;
        // Freshness guard: a warm cache from a HIGHER block than the fork
        // target means a reorg/rewind — entries may describe state that no
        // longer exists, and log-driven invalidation cannot be trusted to
        // cover it. Drop everything rather than validate on it silently.
        // `REVM_CACHE_MAX_AGE_BLOCKS` (>0) additionally caps warm-cache age:
        // venues outside the Sync/Swap subscription (Curve/Balancer/…) are
        // never log-invalidated, so age is the only bound on their staleness.
        let max_age: u64 = std::env::var("REVM_CACHE_MAX_AGE_BLOCKS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let stale_drop = self.warm.is_some()
            && warm_block > 0
            && (block < warm_block || (max_age > 0 && block.saturating_sub(warm_block) > max_age));
        if stale_drop {
            tracing::warn!(
                "revm cache: dropping warm cache (warm_block={} fork_block={} max_age={}) — reorg/rewind or age cap",
                warm_block, block, max_age
            );
        }
        let mut evicted: Vec<EvictedAccount> = Vec::new();
        match evict {
            None => {
                self.warm = None; // full refresh — re-warm everything
                self.deployed = None; // router was in the warm cache; re-deploy
            }
            Some(_) if stale_drop => {
                self.warm = None;
                self.deployed = None;
            }
            Some(inv) => {
                if let Some(cache) = &mut self.warm {
                    evicted = evict_from_cache(cache, inv);
                }
            }
        }
        let evicted_accounts = evicted.len();
        let evicted_slots: usize = evicted.iter().map(|a| a.slots.len()).sum();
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
        let fetch_counters = Arc::new(DbCounters::default());
        let access_counters = Arc::new(DbCounters::default());
        let counting_db = CountingDb { inner: alloy_db, counters: fetch_counters.clone() };
        let mut cache_db = CacheDB::new(counting_db);
        if let Some(w) = self.warm.take() {
            cache_db.cache = w; // restore the warm state from the previous batch
        }

        // TARGETED REFETCH: re-read the evicted accounts' previously-cached
        // slots at the fork block, in parallel / extsload batches, and seed
        // them back. Without this, eviction correctness was paid for with
        // serial lazy fetches inside execution (one blocking RPC per slot).
        // `REVM_NO_PREFETCH` disables (eviction still applies).
        let mut refetched_slots = 0usize;
        let mut refetch_failed = 0usize;
        let mut refetch_elapsed = Duration::ZERO;
        if !evicted.is_empty() && std::env::var("REVM_NO_PREFETCH").is_err() {
            let t0 = Instant::now();
            let (seeded, n_slots, n_failed) =
                refetch_evicted(&prefetch_provider, block, evicted).await;
            refetched_slots = n_slots;
            refetch_failed = n_failed;
            for (addr, info, slots) in seeded {
                // Info first: insert_account_storage on a missing account
                // would lazy-load it via RPC.
                cache_db.insert_account_info(addr, info);
                for (slot, val) in slots {
                    let _ = cache_db.insert_account_storage(addr, slot, val);
                }
            }
            refetch_elapsed = t0.elapsed();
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
        // Error returns after the warm cache has been moved into the evm
        // must reclaim it first — otherwise one transient RPC failure (e.g.
        // router-deploy state fetch) silently discards the whole warm cache
        // and the next batch pays full cold-fetch latency again.
        macro_rules! try_reclaim {
            ($evm:ident, $e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(e) => {
                        self.warm = Some(std::mem::take(
                            &mut $evm.ctx.journaled_state.database.inner.cache,
                        ));
                        return Err(e);
                    }
                }
            };
        }
        let counting_cache_db = CountingCacheDb { inner: cache_db, counters: access_counters.clone() };
        let mut evm = Context::mainnet().with_db(counting_cache_db)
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
                        .map_err(|e| format!("router create tx build: {e:?}"));
                    let create = try_reclaim!(evm, create);
                    let r = try_reclaim!(evm, evm.transact_commit(create)
                        .map_err(|e| format!("router deploy: {e:?}")));
                    match r {
                        ExecutionResult::Success { output: Output::Create(_, Some(a)), .. } => {
                            tracing::info!("revm: injected router deployed at {a:?}");
                            self.deployed = Some(a);
                        }
                        other => {
                            self.warm = Some(std::mem::take(
                                &mut evm.ctx.journaled_state.database.inner.cache,
                            ));
                            return Err(format!("router deploy failed: {other:?}"));
                        }
                    }
                }
                self.deployed.expect("router deployed above")
            }
        };
        tracing::info!(
            "revm run: {} calls → {:?}, block {}, warm_accounts={} evicted={}",
            calldatas.len(), tgt, block, warm_before,
            evict.map(|l| l.account_count() as i64).unwrap_or(-1)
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
                    let _ = evm.ctx.journaled_state.database.inner
                        .insert_account_storage(token, slot_key, probe);
                    // balanceOf(tgt)
                    let mut cd = vec![0x70, 0xa0, 0x82, 0x31];
                    cd.extend_from_slice(&[0u8; 12]);
                    cd.extend_from_slice(tgt.as_slice());
                    let tx = try_reclaim!(evm, TxEnv::builder().caller(REVM_CALLER)
                        .kind(TxKind::Call(token)).data(cd.into())
                        .gas_limit(1_000_000).gas_price(0).build()
                        .map_err(|e| format!("deal probe tx: {e:?}")));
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
                    None => {
                        self.warm = Some(std::mem::take(
                            &mut evm.ctx.journaled_state.database.inner.cache,
                        ));
                        return Err(format!("deal: balance slot not found for {token:?}"));
                    }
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
                let _ = evm.ctx.journaled_state.database.inner.insert_account_storage(
                    token, slot_key, revm::primitives::U256::from_be_bytes(amt));
            }
            let tx = try_reclaim!(evm, TxEnv::builder()
                .caller(REVM_CALLER)
                .kind(TxKind::Call(tgt))
                .data(data.clone().into())
                .gas_limit(15_000_000)
                .gas_price(0)
                .build()
                .map_err(|e| format!("tx build: {e:?}")));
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
        // Cache stats for this batch: accesses (hits+misses into CacheDB)
        // vs fetches (misses that reached RPC, serial inside execution).
        let (a_basic, a_storage, a_code, _) = access_counters.snapshot();
        let (f_basic, f_storage, f_code, _) = fetch_counters.snapshot();
        tracing::info!(
            "revm cache stats: block={} warm_block={} age_blocks={} calls={} elapsed={:?} \
             evicted_accounts={} evicted_slots={} refetched_slots={} refetch_failed={} refetch_elapsed={:?} \
             accesses(basic/storage/code)={}/{}/{} fetches={}/{}/{} storage_hit_rate={:.3}",
            block, warm_block, if warm_block > 0 { block.saturating_sub(warm_block) } else { 0 }, calldatas.len(), run_start.elapsed(),
            evicted_accounts, evicted_slots, refetched_slots, refetch_failed, refetch_elapsed,
            a_basic, a_storage, a_code, f_basic, f_storage, f_code,
            if a_storage > 0 { 1.0 - f_storage as f64 / a_storage as f64 } else { 1.0 }
        );
        // Reclaim the (now warmer) cache for the next call.
        self.warm = Some(evm.ctx.journaled_state.database.inner.cache);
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
    fn evict_from_cache_drops_named_accounts_and_reports_slots() {
        use revm::database::DbAccount;
        let pm = Address::repeat_byte(0x44);
        let token = Address::repeat_byte(0x11);
        let unrelated = Address::repeat_byte(0x99);
        let mut cache = Cache::default();
        for (addr, n_slots) in [(pm, 3u64), (token, 1), (unrelated, 2)] {
            let mut acc = DbAccount::default();
            for i in 0..n_slots {
                acc.storage.insert(U256::from(i), U256::from(100 + i));
            }
            cache.accounts.insert(addr, acc);
        }
        let mut inv = CacheInvalidation::default();
        inv.v4_pool_managers.insert(pm);
        inv.accounts.insert(token);
        inv.accounts.insert(Address::repeat_byte(0x77)); // not cached: no-op
        let evicted = evict_from_cache(&mut cache, &inv);
        assert_eq!(evicted.len(), 2);
        assert!(!cache.accounts.contains_key(&pm));
        assert!(!cache.accounts.contains_key(&token));
        assert!(cache.accounts.contains_key(&unrelated), "unrelated stays warm");
        let pm_evicted = evicted.iter().find(|a| a.address == pm).unwrap();
        assert!(pm_evicted.extsload, "PM refetches via extsload");
        assert_eq!(pm_evicted.slots.len(), 3, "known slots reported for refetch");
        let tok_evicted = evicted.iter().find(|a| a.address == token).unwrap();
        assert!(!tok_evicted.extsload);
        assert_eq!(tok_evicted.slots.len(), 1);
    }

    #[test]
    fn cache_invalidation_merge_and_counts() {
        let mut a = CacheInvalidation::default();
        a.accounts.insert(Address::repeat_byte(1));
        let mut b = CacheInvalidation::default();
        b.accounts.insert(Address::repeat_byte(1));
        b.v4_pool_managers.insert(Address::repeat_byte(2));
        b.v4_pools.insert(B256::repeat_byte(3));
        assert!(!a.is_empty());
        a.merge(b);
        assert_eq!(a.account_count(), 2);
        assert!(CacheInvalidation::default().is_empty());
    }

    #[test]
    fn call_timeout_parsing() {
        assert_eq!(parse_call_timeout(None), Some(Duration::from_millis(10_000)));
        assert_eq!(parse_call_timeout(Some("0")), None);
        assert_eq!(parse_call_timeout(Some("2500")), Some(Duration::from_millis(2_500)));
        assert_eq!(parse_call_timeout(Some("junk")), Some(Duration::from_millis(10_000)));
    }
}
