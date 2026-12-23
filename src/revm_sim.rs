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
/// accounts, the hook account (V4, if any), and — for V4 — only the
/// PoolManager slots attributable to that pool (slot-attribution tracking,
/// below). Whole-PM eviction (the first version of this) dropped ~20k
/// prefetched slots per batch on Unichain and refetch dominated validation.
///
/// Slot attribution is two-layered, because neither layer alone is complete:
/// 1. **Derivation** (StateLibrary layout, verified against v4-core):
///    `base = keccak256(poolId ++ uint256(6))`; base+0..3 = slot0 /
///    feeGrowthGlobal0/1 / liquidity; ticks mapping at base+4
///    (`keccak256(int256(tick) ++ base+4)`, 3 words); tickBitmap at base+5
///    (`keccak256(int256(word) ++ base+5)`); positions at base+6
///    (`keccak256(positionKey ++ base+6)`, 3 words). A swap mutates
///    base+0..3 plus feeGrowthOutside of crossed ticks; modifyLiquidity
///    mutates base+3, both bound ticks, their bitmap words and the
///    position; donate mutates base+1/+2. Those slot sets are derivable
///    from the event payload alone.
/// 2. **Access attribution**: the inspector records every SLOAD/SSTORE the
///    PoolManager executes inside a `swap`/`modifyLiquidity`/`donate` call
///    frame (PoolKey parsed from calldata → poolId), so slots derivation
///    cannot name (protocolFeesAccrued, ERC6909 claims, future layout
///    additions) are still attributed to the pool whose operation touched
///    them in simulation. Attribution accumulates across batches in the
///    validator; a pool never simulated yet relies on layer 1 only, which
///    covers every slot that affects swap output (see correctness note in
///    `v4_change_slots`).
///
/// Fallback: if derivation cannot bound the slot set (unknown tick spacing,
/// absurd tick-crossing range) or `REVM_V4_WHOLE_PM_EVICT=1`, the whole
/// PoolManager is dropped as before — bounded and rare, never silent
/// (counted in cache stats as `whole_pm_evictions`).
#[derive(Debug, Clone, Default)]
pub struct CacheInvalidation {
    /// Accounts to drop whole (pool / token / hook contracts).
    pub accounts: HashSet<Address>,
    /// V4 PoolManager singletons to drop whole + refetch via `extsload`
    /// (fallback only; normally empty — see `v4_changes`).
    pub v4_pool_managers: HashSet<Address>,
    /// V4 PoolIds that changed (diagnostics).
    pub v4_pools: HashSet<B256>,
    /// Scoped V4 pool changes: evict only attributable PM slots.
    pub v4_changes: Vec<V4PoolChange>,
}

/// One V4 pool state change observed via PoolManager logs, carrying enough
/// payload to derive the mutated storage slots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4PoolChange {
    pub pool_manager: Address,
    pub pool_id: B256,
    pub tick_spacing: i32,
    pub kind: V4ChangeKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum V4ChangeKind {
    /// Tick moved `old_tick` → `new_tick` (topology tick before/after the
    /// log; crossed-tick set is the inclusive spacing multiples between).
    Swap { old_tick: i32, new_tick: i32 },
    ModifyLiquidity { tick_lower: i32, tick_upper: i32, sender: Address, salt: B256 },
    Donate,
}

impl CacheInvalidation {
    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty() && self.v4_pool_managers.is_empty() && self.v4_changes.is_empty()
    }
    /// Total accounts this invalidation drops (diagnostics). Scoped V4
    /// changes count their PoolManager once per distinct PM.
    pub fn account_count(&self) -> usize {
        let scoped_pms: HashSet<Address> = self.v4_changes.iter().map(|c| c.pool_manager).collect();
        self.accounts.len()
            + self.v4_pool_managers.len()
            + scoped_pms.difference(&self.v4_pool_managers).count()
    }
    pub fn merge(&mut self, other: CacheInvalidation) {
        self.accounts.extend(other.accounts);
        self.v4_pool_managers.extend(other.v4_pool_managers);
        self.v4_pools.extend(other.v4_pools);
        self.v4_changes.extend(other.v4_changes);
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

// ---- V4 slot derivation (StateLibrary layout, v4-core) ----
// POOLS_SLOT=6, TICKS_OFFSET=4, TICK_BITMAP_OFFSET=5, POSITIONS_OFFSET=6.
// Mapping slot = keccak256(key_word ++ mapping_slot_word), keys sign-extended
// to 32 bytes for signed ints (abi.encodePacked(int256(x), slot) in
// StateLibrary — note the int is widened to int256 first, so the packed
// preimage is two full words).

fn keccak2(a: &[u8; 32], b: &[u8; 32]) -> U256 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(a);
    buf[32..].copy_from_slice(b);
    U256::from_be_bytes(revm::primitives::keccak256(buf).0)
}

fn i256_word(v: i32) -> [u8; 32] {
    let mut w = if v < 0 { [0xffu8; 32] } else { [0u8; 32] };
    w[28..].copy_from_slice(&v.to_be_bytes());
    w
}

/// `pools[poolId]` base slot in the PoolManager.
fn v4_pool_state_base(pool_id: B256) -> U256 {
    keccak2(&pool_id.0, &U256::from(6u64).to_be_bytes::<32>())
}

/// `pools[poolId].ticks[tick]` first word (TickInfo is 3 words).
fn v4_tick_info_slot(base: U256, tick: i32) -> U256 {
    keccak2(&i256_word(tick), &(base + U256::from(4u64)).to_be_bytes::<32>())
}

/// `pools[poolId].tickBitmap[word]`; word = (tick / tickSpacing) >> 8
/// (arithmetic, TickBitmap.position in v4-core).
fn v4_tick_bitmap_slot(base: U256, tick: i32, tick_spacing: i32) -> U256 {
    let compressed = tick.div_euclid(tick_spacing);
    let word = compressed >> 8;
    keccak2(&i256_word(word), &(base + U256::from(5u64)).to_be_bytes::<32>())
}

/// `pools[poolId].positions[positionKey]` first word (Position.State is
/// 3 words). positionKey = keccak256(abi.encodePacked(owner, tickLower,
/// tickUpper, salt)) — packed: 20 + 3 + 3 + 32 bytes (Position.sol).
fn v4_position_slot(base: U256, sender: Address, tick_lower: i32, tick_upper: i32, salt: B256) -> U256 {
    let mut packed = [0u8; 58];
    packed[..20].copy_from_slice(sender.as_slice());
    packed[20..23].copy_from_slice(&tick_lower.to_be_bytes()[1..]);
    packed[23..26].copy_from_slice(&tick_upper.to_be_bytes()[1..]);
    packed[26..].copy_from_slice(&salt.0);
    let key = revm::primitives::keccak256(packed);
    keccak2(&key.0, &(base + U256::from(6u64)).to_be_bytes::<32>())
}

/// Cap on derived crossed-tick count per swap; beyond it derivation is not
/// trustworthy/cheap enough and the caller falls back to whole-PM eviction.
const MAX_CROSSED_TICKS: i64 = 8192;

/// Slots a V4 change may have mutated, by derivation. `None` ⇒ cannot bound
/// (caller falls back to whole-PM eviction).
///
/// Correctness scope: this names every Pool.State slot the operation writes
/// that can affect a future swap simulation's output. A swap additionally
/// writes protocolFeesAccrued[currency] and possibly ERC6909 claim balances
/// of the unlock caller — neither is read to compute swap output amounts
/// (accrued fees are accounting only; third-party claims are not touched by
/// our router), and access attribution (layer 2) evicts them anyway once
/// the pool has been simulated. Bitmap/positions/other pools are not
/// written by a swap. ModifyLiquidity/Donate are subscribed alongside Swap
/// precisely so their writes do not rely on incidental whole-PM refresh.
fn v4_change_slots(change: &V4PoolChange) -> Option<HashSet<U256>> {
    let base = v4_pool_state_base(change.pool_id);
    let mut slots: HashSet<U256> = (0u64..4).map(|o| base + U256::from(o)).collect();
    match &change.kind {
        V4ChangeKind::Swap { old_tick, new_tick } => {
            let spacing = change.tick_spacing;
            if spacing <= 0 {
                return None;
            }
            let (lo, hi) = (*old_tick.min(new_tick) as i64, *old_tick.max(new_tick) as i64);
            // Initialized ticks are spacing multiples; feeGrowthOutside
            // flips for each crossed one. Inclusive range is a superset of
            // the strict crossing set (endpoints may not flip — evicting
            // them is harmless).
            // First spacing multiple >= lo (ceil for possibly-negative lo).
            let first = lo.div_euclid(spacing as i64) * spacing as i64
                + if lo.rem_euclid(spacing as i64) == 0 { 0 } else { spacing as i64 };
            let count = (hi - first) / spacing as i64 + 1;
            if count > MAX_CROSSED_TICKS {
                return None;
            }
            let mut t = first;
            while t <= hi {
                let s = v4_tick_info_slot(base, t as i32);
                slots.insert(s);
                slots.insert(s + U256::from(1u64));
                slots.insert(s + U256::from(2u64));
                t += spacing as i64;
            }
        }
        V4ChangeKind::ModifyLiquidity { tick_lower, tick_upper, sender, salt } => {
            if change.tick_spacing <= 0 {
                return None;
            }
            for tick in [*tick_lower, *tick_upper] {
                let s = v4_tick_info_slot(base, tick);
                slots.insert(s);
                slots.insert(s + U256::from(1u64));
                slots.insert(s + U256::from(2u64));
                slots.insert(v4_tick_bitmap_slot(base, tick, change.tick_spacing));
            }
            let p = v4_position_slot(base, *sender, *tick_lower, *tick_upper, *salt);
            slots.insert(p);
            slots.insert(p + U256::from(1u64));
            slots.insert(p + U256::from(2u64));
        }
        V4ChangeKind::Donate => {}
    }
    Some(slots)
}

/// Outcome counters for one eviction pass (cache-stats instrumentation).
#[derive(Default, Debug)]
struct EvictionStats {
    whole_accounts: usize,
    whole_pm_evictions: usize,
    scoped_pm_changes: usize,
    scoped_slots_evicted: usize,
    pm_slots_retained: usize,
}

/// Slot-attribution index: poolId → (account, slot) pairs observed being
/// SLOAD/SSTOREd by the PoolManager inside that pool's operation frame
/// during simulation. Accumulated across batches by the validator.
type SlotAttribution = std::collections::HashMap<B256, HashSet<(Address, U256)>>;

/// Drop everything named by `inv` from `cache`, returning what was actually
/// present (for targeted refetch). Whole accounts are removed; scoped V4
/// changes remove only derived + access-attributed slots from the
/// PoolManager account, leaving other pools' slots warm. Accounts/slots not
/// in the cache are not returned — they were never warm.
fn evict_from_cache(
    cache: &mut Cache,
    inv: &CacheInvalidation,
    attribution: &SlotAttribution,
) -> (Vec<EvictedAccount>, EvictionStats) {
    let mut out = Vec::new();
    let mut stats = EvictionStats::default();
    let whole_pm_env = std::env::var("REVM_V4_WHOLE_PM_EVICT").map(|v| v == "1").unwrap_or(false);

    // Scoped V4 changes first: collect per-PM slot sets, or mark whole-PM
    // fallback when derivation cannot bound a change.
    let mut scoped: std::collections::HashMap<Address, HashSet<U256>> = Default::default();
    let mut whole_pms: HashSet<Address> = inv.v4_pool_managers.clone();
    for change in &inv.v4_changes {
        if whole_pm_env {
            whole_pms.insert(change.pool_manager);
            continue;
        }
        match v4_change_slots(change) {
            Some(mut slots) => {
                if let Some(attributed) = attribution.get(&change.pool_id) {
                    slots.extend(
                        attributed
                            .iter()
                            .filter(|(addr, _)| *addr == change.pool_manager)
                            .map(|(_, slot)| *slot),
                    );
                }
                scoped.entry(change.pool_manager).or_default().extend(slots);
                stats.scoped_pm_changes += 1;
            }
            None => {
                whole_pms.insert(change.pool_manager);
            }
        }
    }

    for addr in &inv.accounts {
        if whole_pms.contains(addr) || scoped.contains_key(addr) {
            continue; // handled below as PM (never both in practice)
        }
        if let Some(acc) = cache.accounts.remove(addr) {
            stats.whole_accounts += 1;
            out.push(EvictedAccount {
                address: *addr,
                info: acc.info(),
                slots: acc.storage.keys().copied().collect(),
                extsload: false,
            });
        }
    }
    for pm in &whole_pms {
        if let Some(acc) = cache.accounts.remove(pm) {
            stats.whole_pm_evictions += 1;
            out.push(EvictedAccount {
                address: *pm,
                info: acc.info(),
                slots: acc.storage.keys().copied().collect(),
                extsload: true,
            });
        }
    }
    for (pm, slots) in scoped {
        if whole_pms.contains(&pm) {
            continue; // whole eviction already covered it
        }
        if let Some(acc) = cache.accounts.get_mut(&pm) {
            let mut evicted_slots = Vec::new();
            for slot in &slots {
                if acc.storage.remove(slot).is_some() {
                    evicted_slots.push(*slot);
                }
            }
            stats.scoped_slots_evicted += evicted_slots.len();
            stats.pm_slots_retained += acc.storage.len();
            if !evicted_slots.is_empty() {
                out.push(EvictedAccount {
                    address: pm,
                    // Retained account: info clone so refetch also refreshes
                    // balance/nonce (native-currency swaps move PM balance).
                    info: acc.info(),
                    slots: evicted_slots,
                    extsload: true,
                });
            }
        }
    }
    (out, stats)
}

/// General (non-extsload) refetch reads per JSON-RPC batch request
/// (`REVM_FETCH_CHUNK`, default 100; `1` disables batching = legacy
/// one-request-per-read). Multicall3 cannot read another contract's
/// storage, so slot/balance/nonce reads batch at the JSON-RPC layer
/// instead: one HTTP round-trip per chunk rather than per read.
/// Providers that reject batches (measured: drpc HTTP 400, official
/// Unichain 413) fall back to individual reads for that chunk.
fn fetch_chunk() -> usize {
    parse_fetch_chunk(std::env::var("REVM_FETCH_CHUNK").ok().as_deref())
}

fn parse_fetch_chunk(raw: Option<&str>) -> usize {
    match raw {
        None => 100,
        Some(s) => s.trim().parse::<usize>().unwrap_or(100).clamp(1, 1000),
    }
}

/// One refetch read. `Extsload` is already an on-chain batch; the rest
/// are single JSON-RPC methods grouped into batch requests by chunk.
enum Read {
    Extsload(Address, Vec<U256>),
    Slot(Address, U256),
    Balance(Address),
    Nonce(Address),
}

impl Read {
    /// JSON-RPC method + params for the general (batchable) reads.
    fn rpc_params(&self, block: u64) -> Option<(&'static str, serde_json::Value)> {
        let block_hex = format!("0x{block:x}");
        match self {
            Read::Extsload(..) => None,
            Read::Slot(addr, slot) => Some((
                "eth_getStorageAt",
                serde_json::json!([format!("{addr:#x}"), format!("0x{slot:x}"), block_hex]),
            )),
            Read::Balance(addr) => Some((
                "eth_getBalance",
                serde_json::json!([format!("{addr:#x}"), block_hex]),
            )),
            Read::Nonce(addr) => Some((
                "eth_getTransactionCount",
                serde_json::json!([format!("{addr:#x}"), block_hex]),
            )),
        }
    }
}

fn parse_hex_u256(v: &serde_json::Value) -> Result<U256, String> {
    let s = v.as_str().ok_or_else(|| format!("non-string rpc result: {v}"))?;
    let hex = s.strip_prefix("0x").unwrap_or(s);
    if hex.is_empty() {
        return Ok(U256::ZERO);
    }
    U256::from_str_radix(hex, 16).map_err(|e| e.to_string())
}

/// Execute one read individually (extsload, batch-disabled, or fallback).
async fn execute_read<P>(
    provider: &P,
    read: &Read,
    block_id: alloy::eips::BlockId,
) -> Result<Vec<U256>, String>
where
    P: alloy_provider::Provider + Clone + Send + Sync + 'static,
{
    match read {
        Read::Extsload(addr, slots) => {
            let keys: Vec<B256> =
                slots.iter().map(|s| B256::from(s.to_be_bytes::<32>())).collect();
            IExtsload::new(*addr, provider)
                .extsload(keys)
                .block(block_id)
                .call()
                .await
                .map(|vals| vals.into_iter().map(|v| U256::from_be_bytes(v.0)).collect())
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
    }
}

/// Execute a group of reads: a lone extsload / single read goes direct;
/// 2+ general reads go as one JSON-RPC batch request. Any batch-level
/// failure (provider rejects batches, transport error) falls back to
/// individual reads so a batch-hostile endpoint degrades to the old
/// behaviour instead of losing the whole chunk.
async fn execute_group<P>(
    provider: &P,
    group: Vec<Read>,
    block: u64,
    block_id: alloy::eips::BlockId,
) -> Vec<(Read, Result<Vec<U256>, String>)>
where
    P: alloy_provider::Provider + Clone + Send + Sync + 'static,
{
    if group.len() < 2 || group.iter().any(|r| r.rpc_params(block).is_none()) {
        let mut out = Vec::with_capacity(group.len());
        for read in group {
            let res = execute_read(provider, &read, block_id).await;
            out.push((read, res));
        }
        return out;
    }
    let mut batch = alloy_rpc_client::BatchRequest::new(provider.client());
    let mut waiters = Vec::with_capacity(group.len());
    for read in &group {
        let (method, params) = read.rpc_params(block).expect("general read");
        match batch.add_call::<serde_json::Value, serde_json::Value>(method, &params) {
            Ok(w) => waiters.push(w),
            Err(e) => {
                tracing::debug!("revm refetch batch build failed ({e}); individual fallback");
                let mut out = Vec::with_capacity(group.len());
                for read in group {
                    let res = execute_read(provider, &read, block_id).await;
                    out.push((read, res));
                }
                return out;
            }
        }
    }
    match batch.await {
        Ok(()) => {
            let mut out = Vec::with_capacity(group.len());
            for (read, waiter) in group.into_iter().zip(waiters) {
                let res = waiter
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|v| parse_hex_u256(&v).map(|x| vec![x]));
                out.push((read, res));
            }
            out
        }
        Err(e) => {
            tracing::debug!(
                "revm refetch batch of {} rejected ({e}); individual fallback",
                group.len()
            );
            let mut out = Vec::with_capacity(group.len());
            for read in group {
                let res = execute_read(provider, &read, block_id).await;
                out.push((read, res));
            }
            out
        }
    }
}

/// Refetch evicted accounts' previously-cached slots at `block`, in
/// parallel, and return seedable `(address, info, [(slot, value)])`.
/// PoolManager storage goes through batched `extsload` (hundreds of slots
/// per call); other accounts' slot/balance/nonce reads go through
/// JSON-RPC batch requests of `REVM_FETCH_CHUNK` reads (default 100),
/// with bounded chunk concurrency (`REVM_PREFETCH_CONCURRENCY`, default
/// 8 — higher parallelism through the FallbackLayer just duplicates
/// load onto throttled endpoints; measured 99/99 reads timing out at
/// concurrency 32 on Unichain). The whole refetch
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
        // A restored persistent-cache snapshot refetches thousands of
        // slots; at the default 8 that cannot land inside the deadline.
        .unwrap_or(if evicted.len() > 200 { 32 } else { 8 });

    // Flatten storage reads: extsload chunks for PMs, single reads otherwise.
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
    // Per-read timeout (`REVM_PREFETCH_READ_TIMEOUT_SECS`, default 10,
    // 0 disables): without it one hung read (transport timeout is 20s,
    // retry layer can stretch it further) occupies a concurrency slot
    // for the whole refetch deadline and starves the rest — the failure
    // mode behind refetch landing 0/N reads on Unichain. A timed-out
    // read just stays unseeded (lazy fallback), like any failed read.
    let read_timeout: Option<Duration> = match std::env::var("REVM_PREFETCH_READ_TIMEOUT_SECS") {
        Ok(s) => match s.trim().parse::<u64>() {
            Ok(0) => None,
            Ok(n) => Some(Duration::from_secs(n)),
            Err(_) => Some(Duration::from_secs(10)),
        },
        Err(_) => Some(Duration::from_secs(10)),
    };
    // Group general reads into JSON-RPC batch chunks; extsload reads are
    // already batched on-chain and stay single items.
    let chunk_size = fetch_chunk();
    let mut groups: Vec<Vec<Read>> = Vec::new();
    let mut general: Vec<Read> = Vec::new();
    for read in reads {
        match read {
            Read::Extsload(..) => groups.push(vec![read]),
            _ => general.push(read),
        }
    }
    let general_chunks = general.len().div_ceil(chunk_size);
    while !general.is_empty() {
        let take = chunk_size.min(general.len());
        groups.push(general.drain(..take).collect());
    }
    if total_reads > 0 {
        tracing::debug!(
            "revm refetch: {} reads in {} groups (fetch_chunk={}, general_chunks={})",
            total_reads, groups.len(), chunk_size, general_chunks
        );
    }
    let provider = provider.clone();
    let mut stream = futures::stream::iter(groups)
        .map(|group| {
            let provider = provider.clone();
            async move {
                let fut = execute_group(&provider, group, block, block_id);
                match read_timeout {
                    Some(t) => match tokio::time::timeout(t, fut).await {
                        Ok(out) => out,
                        // Group is consumed by the timed-out future; the
                        // reads stay unseeded (lazy fallback), counted
                        // via total_reads - landed.
                        Err(_) => Vec::new(),
                    },
                    None => fut.await,
                }
            }
        })
        .buffer_unordered(concurrency)
        .flat_map(futures::stream::iter);
    let deadline_secs: u64 = std::env::var("REVM_PREFETCH_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n| n > 0)
        // Scale with read count (persistent-cache restore): ~500 reads/s
        // at concurrency 32 on a 60ms endpoint, capped at 120s.
        .unwrap_or_else(|| (15 + (total_reads as u64) / 500).min(120));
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

/// Parallel validation workers (env `REVM_PARALLEL_WORKERS`, default 16,
/// clamped 1..=32; 1 = legacy serial path). Each worker runs its share of
/// the batch's non-committed calls against its own clone of the seeded
/// warm cache, so cold state fetches — one blocking RPC per miss inside
/// execution — proceed concurrently across workers instead of serially.
/// Correctness: every worker's AlloyDB is pinned to the same fork block,
/// calls are non-committed (no state carries between calls in the serial
/// path either, apart from the cache itself), and worker caches are
/// merged back by union afterwards (same block ⇒ same slot values; the
/// one synthetic value, the Dragon deal balance slot, is excluded from
/// the merge). Results are therefore identical to the serial path modulo
/// per-call timeout / batch-budget cutoffs, which are wall-clock based in
/// both paths. The cost is duplicated fetches for accounts shared across
/// workers (e.g. WETH) — bounded by the worker count and visible in the
/// fetch counters. Concurrency against the RPC endpoint is bounded by
/// the worker count (one in-flight fetch per worker), which is the
/// rate-limit knob: raise it only as far as the endpoint tolerates.
fn parallel_workers() -> usize {
    parse_parallel_workers(std::env::var("REVM_PARALLEL_WORKERS").ok().as_deref())
}

fn parse_parallel_workers(raw: Option<&str>) -> usize {
    match raw {
        None => 16,
        Some(s) => s.trim().parse::<usize>().unwrap_or(16).clamp(1, 32),
    }
}

/// Union-merge a worker cache into `dst`. Slot values agree by
/// construction (same fork block); `exclude` drops the synthetic Dragon
/// deal balance slot, whose value differs per call by design.
fn merge_cache(dst: &mut Cache, src: Cache, exclude: Option<(Address, U256)>) {
    for (addr, acc) in src.accounts {
        match dst.accounts.entry(addr) {
            revm::primitives::hash_map::Entry::Vacant(e) => {
                let mut acc = acc;
                if let Some((ex_addr, ex_slot)) = exclude
                    && addr == ex_addr
                {
                    acc.storage.remove(&ex_slot);
                }
                e.insert(acc);
            }
            revm::primitives::hash_map::Entry::Occupied(mut e) => {
                let dst_acc = e.get_mut();
                // Prefer a real account over a NotExisting/default
                // placeholder (storage-only entry).
                let dst_placeholder = dst_acc.info().is_none_or(|i| {
                    i.balance.is_zero() && i.nonce == 0
                        && (i.code_hash.is_zero()
                            || i.code_hash == revm::primitives::KECCAK_EMPTY)
                });
                if dst_placeholder && acc.info().is_some() {
                    dst_acc.info = acc.info.clone();
                    dst_acc.account_state = acc.account_state;
                }
                for (slot, val) in acc.storage {
                    if exclude == Some((addr, slot)) {
                        continue;
                    }
                    dst_acc.storage.insert(slot, val);
                }
            }
        }
    }
    dst.contracts.extend(src.contracts);
    dst.block_hashes.extend(src.block_hashes);
    dst.logs.extend(src.logs);
}

/// Shared fetch cache under the parallel workers' CacheDBs. Without it
/// each worker re-fetches the same cold slots (measured 6,038 storage
/// fetches for one Unichain batch at 8 workers vs ~1-2k serial), eating
/// most of the parallelism win. A miss here checks the shared cache
/// first; only a shared miss reaches RPC (counted in `fetch_counters`)
/// and is inserted for the other workers. Concurrent misses on the same
/// slot may both fetch (no single-flight) — bounded by worker count and
/// harmless: same fork block, same value. Seeded with the batch's base
/// cache, so it also serves as the merged result cache.
struct SharedFetchDb<D> {
    inner: D,
    shared: Arc<std::sync::Mutex<Cache>>,
    fetch_counters: Arc<DbCounters>,
}
impl<D: DatabaseRef> DatabaseRef for SharedFetchDb<D> {
    type Error = D::Error;
    fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        if let Some(info) = self
            .shared
            .lock()
            .expect("shared cache lock poisoned")
            .accounts
            .get(&address)
            .and_then(|acc| acc.info())
        {
            return Ok(Some(info));
        }
        self.fetch_counters.basic.fetch_add(1, Ordering::Relaxed);
        let info = self.inner.basic_ref(address)?;
        if let Some(info) = &info {
            let mut shared = self.shared.lock().expect("shared cache lock poisoned");
            // NotExisting placeholder (like storage_ref): `or_default()`
            // would create an account whose info() is Some(default) —
            // empty code hash, zero balance — so the real info below
            // would never be stored and later basic_ref hits would serve
            // the placeholder, making contract accounts look like EOAs.
            let acc = shared
                .accounts
                .entry(address)
                .or_insert_with(revm::database::DbAccount::new_not_existing);
            if acc.info().is_none() {
                acc.info = info.clone();
                acc.account_state = revm::database::AccountState::None;
            }
            if let Some(code) = &info.code {
                shared.contracts.insert(info.code_hash, code.clone());
            }
        }
        Ok(info)
    }
    fn code_by_hash_ref(&self, code_hash: B256) -> Result<Bytecode, Self::Error> {
        if let Some(code) = self
            .shared
            .lock()
            .expect("shared cache lock poisoned")
            .contracts
            .get(&code_hash)
            .cloned()
        {
            return Ok(code);
        }
        self.fetch_counters.code.fetch_add(1, Ordering::Relaxed);
        let code = self.inner.code_by_hash_ref(code_hash)?;
        self.shared
            .lock()
            .expect("shared cache lock poisoned")
            .contracts
            .insert(code_hash, code.clone());
        Ok(code)
    }
    fn storage_ref(&self, address: Address, index: U256) -> Result<U256, Self::Error> {
        if let Some(val) = self
            .shared
            .lock()
            .expect("shared cache lock poisoned")
            .accounts
            .get(&address)
            .and_then(|acc| acc.storage.get(&index).copied())
        {
            return Ok(val);
        }
        self.fetch_counters.storage.fetch_add(1, Ordering::Relaxed);
        let val = self.inner.storage_ref(address, index)?;
        self.shared
            .lock()
            .expect("shared cache lock poisoned")
            .accounts
            .entry(address)
            // NotExisting placeholder if basic was never fetched: info()
            // stays None so a later basic_ref still goes to RPC instead
            // of serving default (zero) account info.
            .or_insert_with(revm::database::DbAccount::new_not_existing)
            .storage
            .insert(index, val);
        Ok(val)
    }
    fn block_hash_ref(&self, number: u64) -> Result<B256, Self::Error> {
        self.fetch_counters.block_hash.fetch_add(1, Ordering::Relaxed);
        self.inner.block_hash_ref(number)
    }
}

struct WorkerOutcome {
    results: Vec<(usize, Option<(Vec<u8>, u64)>)>,
    cache: Cache,
    attributed: SlotAttribution,
    timed_out: usize,
    budget_skipped: usize,
}

/// Run one worker's share of a validation batch on a blocking thread.
/// See [`parallel_workers`] for the correctness argument.
#[allow(clippy::too_many_arguments)]
fn run_worker<P>(
    provider: P,
    block: u64,
    shared: Arc<std::sync::Mutex<Cache>>,
    tgt: Address,
    jobs: Vec<(usize, Vec<u8>, Option<[u8; 32]>)>,
    deal: Option<(Address, U256)>,
    call_timeout: Option<Duration>,
    budget_deadline: Option<Instant>,
    attribution_enabled: bool,
    fetch_counters: Arc<DbCounters>,
    access_counters: Arc<DbCounters>,
) -> Result<WorkerOutcome, String>
where
    P: alloy_provider::Provider + Clone + Send + Sync + 'static,
{
    #[cfg(feature = "evm2-validator")]
    if std::env::var("EVM2_VALIDATOR").is_ok_and(|v| v == "1") {
        let _ = (&call_timeout, attribution_enabled, &access_counters);
        return evm2_path::run_worker_evm2(
            provider, block, shared, tgt, jobs, deal, budget_deadline, fetch_counters,
        );
    }
    let alloy_db = WrapDatabaseAsync::new(AlloyDB::new(provider, block.into()))
        .ok_or("revm AlloyDB needs a tokio runtime")?;
    let shared_db = SharedFetchDb { inner: alloy_db, shared, fetch_counters };
    let cache_db = CacheDB::new(shared_db);
    let counting_cache_db = CountingCacheDb { inner: cache_db, counters: access_counters };
    let mut evm = Context::mainnet()
        .with_db(counting_cache_db)
        .build_mainnet_with_inspector(RevertTracer {
            enabled: std::env::var("REVM_PARALLEL_VERIFY").is_ok(),
            attribution_enabled,
            ..Default::default()
        });
    let mut results = Vec::with_capacity(jobs.len());
    let mut timed_out = 0usize;
    let mut budget_skipped = 0usize;
    for (idx, data, amount) in jobs {
        if let Some(deadline) = budget_deadline
            && Instant::now() >= deadline
        {
            budget_skipped += 1;
            results.push((idx, None));
            continue;
        }
        if let (Some((token, slot_key)), Some(amt)) = (deal, amount) {
            let _ = evm.ctx.journaled_state.database.inner.insert_account_storage(
                token,
                slot_key,
                U256::from_be_bytes(amt),
            );
        }
        let tx = TxEnv::builder()
            .caller(REVM_CALLER)
            .kind(TxKind::Call(tgt))
            .data(data.into())
            .gas_limit(15_000_000)
            .gas_price(0)
            .build()
            .map_err(|e| format!("tx build: {e:?}"))?;
        evm.inspector.arm(call_timeout);
        let res = evm.inspect_tx(tx);
        if evm.inspector.timed_out {
            timed_out += 1;
            results.push((idx, None));
            continue;
        }
        let out = match res {
            Ok(r) => {
                let gas = r.result.tx_gas_used();
                match r.result {
                    ExecutionResult::Success { output: Output::Call(b), .. } => {
                        if std::env::var("EVM2_DIAG").is_ok() {
                            tracing::warn!("revm diag: idx={} success gas={}", idx, gas);
                        }
                        Some((b.to_vec(), gas))
                    }
                    _ => None,
                }
            }
            Err(_) => None,
        };
        results.push((idx, out));
    }
    Ok(WorkerOutcome {
        results,
        cache: evm.ctx.journaled_state.database.inner.cache,
        attributed: std::mem::take(&mut evm.inspector.attributed),
        timed_out,
        budget_skipped,
    })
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
    /// Slot-attribution recording (default on; `REVM_NO_SLOT_ATTRIBUTION`
    /// disables). `frames` is the call stack; each entry is
    /// `Some((pool_id, pool_manager))` for a PM swap/modify/donate frame.
    /// `current` caches the innermost such frame so `step` stays O(1).
    attribution_enabled: bool,
    frames: Vec<Option<(B256, Address)>>,
    current: Option<(B256, Address)>,
    attributed: SlotAttribution,
}
impl RevertTracer {
    fn arm(&mut self, timeout: Option<Duration>) {
        self.deadline = timeout.map(|d| Instant::now() + d);
        self.steps = 0;
        self.timed_out = false;
        self.origin = None;
        self.frames.clear();
        self.current = None;
    }
    fn refresh_current(&mut self) {
        self.current = self.frames.iter().rev().find_map(|f| *f);
    }
}

/// Parse a PoolManager swap/modifyLiquidity/donate calldata's PoolKey and
/// return its poolId. All three take PoolKey as first argument:
/// `(address,address,uint24,int24,address)` = 5 words after the selector.
fn parse_v4_pool_id(input: &[u8]) -> Option<B256> {
    if input.len() < 4 + 160 {
        return None;
    }
    let selector = &input[..4];
    let known = [
        "swap((address,address,uint24,int24,address),(bool,int256,uint160),bytes)",
        "modifyLiquidity((address,address,uint24,int24,address),(int24,int24,int256,bytes32),bytes)",
        "donate((address,address,uint24,int24,address),uint256,uint256,bytes)",
    ]
    .iter()
    .any(|sig| revm::primitives::keccak256(sig.as_bytes()).0[..4] == *selector);
    if !known {
        return None;
    }
    let word = |i: usize| &input[4 + i * 32..4 + (i + 1) * 32];
    let c0 = Address::from_slice(&word(0)[12..]);
    let c1 = Address::from_slice(&word(1)[12..]);
    let fee = u32::from_be_bytes([0, word(2)[29], word(2)[30], word(2)[31]]);
    let spacing_raw = i32::from_be_bytes([0, word(3)[29], word(3)[30], word(3)[31]]);
    let tick_spacing = if word(3)[29] & 0x80 != 0 { spacing_raw - (1 << 24) } else { spacing_raw };
    let hooks = Address::from_slice(&word(4)[12..]);
    Some(crate::pools::uniswap_v4::compute_pool_id(c0, c1, fee, tick_spacing, hooks))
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
        // Slot attribution: SLOAD (0x54) / SSTORE (0x55) executed by the
        // PoolManager inside a pool operation frame. Stack top is the slot
        // key for both. Only PM-target slots are recorded — token/hook
        // accounts are whole-evicted anyway.
        if self.attribution_enabled
            && let Some((pool_id, pm)) = self.current
            && revm::interpreter::interpreter_types::InputsTr::target_address(&interp.input) == pm
        {
            let opcode = revm::interpreter::interpreter_types::Jumps::opcode(&interp.bytecode);
            if (opcode == 0x54 || opcode == 0x55)
                && let Some(slot) = revm::interpreter::interpreter_types::StackTr::data(&interp.stack).last()
            {
                self.attributed.entry(pool_id).or_default().insert((pm, *slot));
            }
        }
    }
    fn call(
        &mut self,
        ctx: &mut CTX,
        inputs: &mut CallInputs,
    ) -> Option<CallOutcome> {
        if self.attribution_enabled {
            let frame = parse_v4_pool_id(&inputs.input.bytes(ctx))
                .map(|pool_id| (pool_id, inputs.target_address));
            self.frames.push(frame);
            self.refresh_current();
        }
        None
    }
    fn call_end(&mut self, ctx: &mut CTX, inputs: &CallInputs, outcome: &mut CallOutcome) {
        if self.attribution_enabled {
            self.frames.pop();
            self.refresh_current();
        }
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
    fn create(
        &mut self,
        _ctx: &mut CTX,
        _inputs: &mut revm::interpreter::CreateInputs,
    ) -> Option<revm::interpreter::CreateOutcome> {
        if self.attribution_enabled {
            self.frames.push(None);
        }
        None
    }
    fn create_end(
        &mut self,
        _ctx: &mut CTX,
        _inputs: &revm::interpreter::CreateInputs,
        _outcome: &mut revm::interpreter::CreateOutcome,
    ) {
        if self.attribution_enabled {
            self.frames.pop();
            self.refresh_current();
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

/// On-disk snapshot format (`persistent-cache` feature). Hex strings
/// throughout so the format does not depend on revm/alloy serde impls.
#[cfg(feature = "persistent-cache")]
const SNAPSHOT_VERSION: u32 = 1;

#[cfg(feature = "persistent-cache")]
#[derive(serde::Serialize, serde::Deserialize)]
struct RevmSnapshot {
    version: u32,
    block: u64,
    block_hash: String,
    deployed: Option<String>,
    accounts: Vec<SnapshotAccount>,
    /// code_hash -> raw bytecode hex (immutable, trusted on restore).
    contracts: Vec<(String, String)>,
    slot_attribution: Vec<(String, Vec<(String, String)>)>,
}

#[cfg(feature = "persistent-cache")]
#[derive(serde::Serialize, serde::Deserialize)]
struct SnapshotAccount {
    address: String,
    balance: String,
    nonce: u64,
    code_hash: String,
    /// Refetch via extsload batching (V4 PoolManager-sized accounts).
    extsload: bool,
    /// (slot, value) hex pairs. Values are NOT trusted on restore — every
    /// slot is refetched at the fork block; only the slot set is reused.
    storage: Vec<(String, String)>,
}

#[cfg(feature = "persistent-cache")]
impl RevmSnapshot {
    fn from_cache(
        cache: &Cache,
        block: u64,
        block_hash: B256,
        deployed: Option<Address>,
        slot_attribution: &SlotAttribution,
    ) -> Self {
        use crate::persistent_cache::hex;
        Self {
            version: SNAPSHOT_VERSION,
            block,
            block_hash: hex(block_hash.as_slice()),
            deployed: deployed.map(|a| hex(a.as_slice())),
            accounts: cache
                .accounts
                .iter()
                .filter(|(_, acc)| acc.info().is_some())
                .map(|(addr, acc)| SnapshotAccount {
                    address: hex(addr.as_slice()),
                    balance: hex(&acc.info.balance.to_be_bytes::<32>()),
                    nonce: acc.info.nonce,
                    code_hash: hex(acc.info.code_hash.as_slice()),
                    extsload: acc.storage.len() > 1000,
                    storage: acc
                        .storage
                        .iter()
                        .map(|(s, v)| {
                            (hex(&s.to_be_bytes::<32>()), hex(&v.to_be_bytes::<32>()))
                        })
                        .collect(),
                })
                .collect(),
            contracts: cache
                .contracts
                .iter()
                .filter(|(_, code)| !code.original_bytes().is_empty())
                .map(|(hash, code)| (hex(hash.as_slice()), hex(&code.original_bytes())))
                .collect(),
            slot_attribution: slot_attribution
                .iter()
                .map(|(pool, slots)| {
                    (
                        hex(pool.as_slice()),
                        slots
                            .iter()
                            .map(|(a, s)| (hex(a.as_slice()), hex(&s.to_be_bytes::<32>())))
                            .collect(),
                    )
                })
                .collect(),
        }
    }

    fn into_cache(self) -> Cache {
        let mut cache = Cache::default();
        for (hash, code) in &self.contracts {
            if let (Some(hash), Some(code)) = (parse_b256(hash), crate::persistent_cache::unhex(code)) {
                cache.contracts.insert(hash, Bytecode::new_raw(code.into()));
            }
        }
        for acc in &self.accounts {
            let Some(addr) = parse_address(&acc.address) else { continue };
            let mut info = AccountInfo::default();
            info.balance = parse_u256(&acc.balance).unwrap_or_default();
            info.nonce = acc.nonce;
            info.code_hash = parse_b256(&acc.code_hash).unwrap_or_default();
            info.code = cache.contracts.get(&info.code_hash).cloned();
            let mut db = revm::database::DbAccount::from(info);
            for (slot, val) in &acc.storage {
                if let (Some(s), Some(v)) = (parse_u256(slot), parse_u256(val)) {
                    db.storage.insert(s, v);
                }
            }
            cache.accounts.insert(addr, db);
        }
        cache
    }
}

#[cfg(feature = "persistent-cache")]
fn parse_address(s: &str) -> Option<Address> {
    let b = crate::persistent_cache::unhex(s)?;
    (b.len() == 20).then(|| Address::from_slice(&b))
}

#[cfg(feature = "persistent-cache")]
fn parse_b256(s: &str) -> Option<B256> {
    let b = crate::persistent_cache::unhex(s)?;
    (b.len() == 32).then(|| B256::from_slice(&b))
}

#[cfg(feature = "persistent-cache")]
fn parse_u256(s: &str) -> Option<U256> {
    let b = crate::persistent_cache::unhex(s)?;
    (b.len() == 32).then(|| U256::from_be_slice(&b))
}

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
    /// Access-attributed PM slots per poolId, accumulated from simulation
    /// inspector records across batches. Cleared with the warm cache (a
    /// full re-warm re-attributes from scratch; derivation covers the gap).
    slot_attribution: SlotAttribution,
    /// `persistent-cache` feature: snapshot config + restore state.
    #[cfg(feature = "persistent-cache")]
    persist: Option<crate::persistent_cache::PersistentCacheConfig>,
    /// A snapshot was loaded and not yet freshness-checked/refetched.
    #[cfg(feature = "persistent-cache")]
    restored_pending: bool,
    #[cfg(feature = "persistent-cache")]
    restored_block_hash: Option<B256>,
    #[cfg(feature = "persistent-cache")]
    last_saved_block: u64,
}

impl RevmValidator {
    /// `init_code` is the router CREATE bytecode (creation code ++ constructor
    /// args). It is deployed inside revm on first use.
    pub fn new(rpc_url: String, init_code: Vec<u8>) -> Self {
        Self {
            rpc_url, init_code, deployed: None, block: 0, warm: None,
            v4_prefetch: None, slot_attribution: Default::default(),
            #[cfg(feature = "persistent-cache")]
            persist: None,
            #[cfg(feature = "persistent-cache")]
            restored_pending: false,
            #[cfg(feature = "persistent-cache")]
            restored_block_hash: None,
            #[cfg(feature = "persistent-cache")]
            last_saved_block: 0,
        }
    }

    /// Provide the V4 PoolManager + the PoolIds the next batch will touch, so a
    /// COLD `run()` can warm their fixed state slots in a few batched `extsload`
    /// calls instead of thousands of serial lazy fetches. Cleared after one use.
    pub fn set_v4_prefetch(&mut self, pool_manager: Address, pool_ids: Vec<revm::primitives::B256>) {
        self.v4_prefetch = if pool_ids.is_empty() { None } else { Some((pool_manager, pool_ids)) };
    }

    /// Enable on-disk persistence of the warm cache (`persistent-cache`
    /// feature). Loads any existing snapshot for this executor immediately;
    /// freshness (block hash + age) is verified and every slot refetched at
    /// the fork block on first use — see `persistent_cache` module docs.
    /// The snapshot is rewritten after each batch at a new block.
    #[cfg(feature = "persistent-cache")]
    pub fn set_persistence(&mut self, config: crate::persistent_cache::PersistentCacheConfig) {
        let path = config.revm_path(&self.persist_key());
        if let Some(bytes) = crate::persistent_cache::read_capped(&path, config.max_bytes) {
            match serde_json::from_slice::<RevmSnapshot>(&bytes) {
                Ok(snap) if snap.version == SNAPSHOT_VERSION => {
                    let accounts = snap.accounts.len();
                    let slots: usize = snap.accounts.iter().map(|a| a.storage.len()).sum();
                    self.block = snap.block;
                    self.deployed = snap.deployed.as_deref().and_then(parse_address);
                    self.restored_block_hash =
                        crate::persistent_cache::unhex(&snap.block_hash)
                            .filter(|b| b.len() == 32)
                            .map(|b| B256::from_slice(&b));
                    self.slot_attribution = snap
                        .slot_attribution
                        .clone()
                        .into_iter()
                        .filter_map(|(pool, slots)| {
                            let pool = parse_b256(&pool)?;
                            let slots: HashSet<(Address, U256)> = slots
                                .into_iter()
                                .filter_map(|(a, s)| Some((parse_address(&a)?, parse_u256(&s)?)))
                                .collect();
                            Some((pool, slots))
                        })
                        .collect();
                    self.warm = Some(snap.into_cache());
                    self.restored_pending = true;
                    tracing::info!(
                        "revm persistent cache: loaded snapshot block={} accounts={} slots={} from {}",
                        self.block, accounts, slots, path.display()
                    );
                }
                Ok(snap) => tracing::warn!(
                    "revm persistent cache: snapshot version {} != {SNAPSHOT_VERSION}, ignoring",
                    snap.version
                ),
                Err(e) => tracing::warn!("revm persistent cache: corrupt snapshot ignored: {e}"),
            }
        }
        self.persist = Some(config);
    }

    #[cfg(feature = "persistent-cache")]
    fn persist_key(&self) -> String {
        crate::persistent_cache::fnv_key(&[&self.init_code])
    }

    /// Rewrite the snapshot after a batch (new block only). Best-effort:
    /// failures log and never fail validation.
    #[cfg(feature = "persistent-cache")]
    fn persist_snapshot(&mut self, block: u64, block_hash: Option<B256>) {
        let Some(config) = &self.persist else { return };
        if block == self.last_saved_block {
            return;
        }
        let Some(warm) = &self.warm else { return };
        let Some(block_hash) = block_hash else {
            tracing::warn!("revm persistent cache: no block hash, skipping save");
            return;
        };
        let snap = RevmSnapshot::from_cache(
            warm,
            block,
            block_hash,
            self.deployed,
            &self.slot_attribution,
        );
        let path = config.revm_path(&self.persist_key());
        match serde_json::to_vec(&snap)
            .map_err(|e| e.to_string())
            .and_then(|bytes| {
                crate::persistent_cache::write_atomic(&path, &bytes, config.max_bytes)
                    .map_err(|e| e.to_string())
            }) {
            Ok(n) => {
                self.last_saved_block = block;
                tracing::info!(
                    "revm persistent cache: saved block={} accounts={} bytes={} to {}",
                    block, snap.accounts.len(), n, path.display()
                );
            }
            Err(e) => tracing::warn!("revm persistent cache: save failed: {e}"),
        }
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
        let mut eviction_stats = EvictionStats::default();
        match evict {
            // Restored snapshot: handled after provider setup below
            // (hash/age check + refetch every slot). Caller invalidation is
            // subsumed — all accounts are evicted and refetched anyway.
            #[cfg(feature = "persistent-cache")]
            _ if self.restored_pending => {}
            None => {
                self.warm = None; // full refresh — re-warm everything
                self.deployed = None; // router was in the warm cache; re-deploy
                self.slot_attribution.clear();
            }
            Some(_) if stale_drop => {
                self.warm = None;
                self.deployed = None;
                self.slot_attribution.clear();
            }
            Some(inv) => {
                if let Some(cache) = &mut self.warm {
                    (evicted, eviction_stats) =
                        evict_from_cache(cache, inv, &self.slot_attribution);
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
        // Snapshot block hash, fetched before the !Send evm exists so the
        // post-batch save can stay synchronous.
        #[cfg(feature = "persistent-cache")]
        let persist_block_hash: Option<B256> = if self.persist.is_some()
            && block != self.last_saved_block
        {
            use alloy_provider::Provider as _;
            match prefetch_provider.get_block_by_number(block.into()).await {
                Ok(Some(b)) => Some(b.header.hash),
                _ => None,
            }
        } else {
            None
        };
        // Restored snapshot freshness: verify age + block hash, then evict
        // every account into the refetch path (values refetched at `block`;
        // only bytecode + slot set survive). Any doubt drops the snapshot.
        #[cfg(feature = "persistent-cache")]
        if self.restored_pending {
            use alloy_provider::Provider as _;
            self.restored_pending = false;
            let max_age = self.persist.as_ref().map(|c| c.max_age_blocks).unwrap_or(0);
            let age = block.saturating_sub(warm_block);
            let hash_ok = match (self.restored_block_hash, warm_block) {
                (Some(expected), b) if b > 0 && block >= b => {
                    matches!(
                        prefetch_provider.get_block_by_number(b.into()).await,
                        Ok(Some(blk)) if blk.header.hash == expected
                    )
                }
                _ => false,
            };
            if block < warm_block || age > max_age || !hash_ok {
                tracing::warn!(
                    "revm persistent cache: dropping restored snapshot (warm_block={} fork_block={} age={} max_age={} hash_ok={})",
                    warm_block, block, age, max_age, hash_ok
                );
                self.warm = None;
                self.deployed = None;
                self.slot_attribution.clear();
            } else if let Some(cache) = &mut self.warm {
                let accounts: Vec<_> = cache.accounts.drain().collect();
                let n_slots: usize = accounts.iter().map(|(_, a)| a.storage.len()).sum();
                tracing::info!(
                    "revm persistent cache: restoring {} accounts / {} slots from block {} (age {}), refetching values at {}",
                    accounts.len(), n_slots, warm_block, age, block
                );
                evicted = accounts
                    .into_iter()
                    .map(|(address, acc)| EvictedAccount {
                        address,
                        info: acc.info(),
                        extsload: acc.storage.len() > 1000,
                        slots: acc.storage.keys().copied().collect(),
                    })
                    .collect();
            }
            self.restored_block_hash = None;
        }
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
        // Scope the !Send evm in a block: it must not be live across
        // the parallel-join await below (future must stay Send, and the
        // join must not park a runtime worker). Extract target, deal
        // slot and the warmed base cache; serial path rebuilds an evm.
        let (tgt, deal_slot, base_cache, diag, mut diag_left) = {
            let counting_cache_db = CountingCacheDb { inner: cache_db, counters: access_counters.clone() };
            let mut evm = Context::mainnet().with_db(counting_cache_db)
                .build_mainnet_with_inspector(RevertTracer {
                    enabled: trace_on,
                    attribution_enabled: std::env::var("REVM_NO_SLOT_ATTRIBUTION").is_err(),
                    ..Default::default()
                });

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
            let diag_left = 5i32;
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
            let base_cache = std::mem::take(&mut evm.ctx.journaled_state.database.inner.cache);
            (tgt, deal_slot, base_cache, diag, diag_left)
        };
        // PARALLEL PATH: split the batch round-robin across workers
        // sharing one fetch cache (router already deployed and deal slot
        // already probed above, so workers only execute non-committed
        // calls). Round-robin spreads the expensive ranking head evenly;
        // the shared fetch cache absorbs the resulting same-pool
        // duplication (without it: 6,038 storage fetches at 8 workers;
        // with it: 533 at 16). Contiguous chunks measured worse
        // (48.6s vs 23.3s validation, Unichain 2026-12-19, one sample
        // each — publicnode variance is large). See `parallel_workers`.
        let workers = parallel_workers();
        if workers > 1 && calldatas.len() >= workers * 2 {
            let budget_deadline = batch_budget.map(|b| Instant::now() + b);
            let deal_pair = match (deal, deal_slot) {
                (Some((token, _)), Some(slot_key)) => Some((token, slot_key)),
                _ => None,
            };
            let mut job_sets: Vec<Vec<(usize, Vec<u8>, Option<[u8; 32]>)>> =
                (0..workers).map(|_| Vec::new()).collect();
            for (idx, data) in calldatas.iter().enumerate() {
                let amount = deal.and_then(|(_, amounts)| amounts.get(idx).copied());
                job_sets[idx % workers].push((idx, data.clone(), amount));
            }
            let attribution_enabled = std::env::var("REVM_NO_SLOT_ATTRIBUTION").is_err();
            let batch_start = Instant::now();
            let shared = Arc::new(std::sync::Mutex::new(base_cache));
            let mut handles = Vec::with_capacity(workers);
            for jobs in job_sets {
                if jobs.is_empty() {
                    continue;
                }
                let provider = prefetch_provider.clone();
                let cache_clone = shared.clone();
                let fetch_c = fetch_counters.clone();
                let access_c = access_counters.clone();
                // std threads for the workers; the JOIN below runs on
                // spawn_blocking, never on a runtime worker. Worker RPC
                // fetches block_on this runtime, so a runtime worker
                // parked in join() starves the IO driver that would
                // complete those fetches — on a 1-worker runtime (1-vCPU
                // container, e.g. Railway free) that is a hard deadlock:
                // CONFIRM never returns and analytic ticks stop too
                // (reproduced locally under `taskset -c 0`, 2026-12-20).
                let handle = tokio::runtime::Handle::current();
                handles.push(std::thread::spawn(move || {
                    // Enter the runtime so WrapDatabaseAsync can block_on
                    // the RPC fetches from this thread.
                    let _guard = handle.enter();
                    run_worker(
                        provider, block, cache_clone, tgt, jobs, deal_pair, call_timeout,
                        budget_deadline, attribution_enabled, fetch_c, access_c,
                    )
                }));
            }
            let mut out: Vec<Option<(Vec<u8>, u64)>> = vec![None; calldatas.len()];
            let mut timed_out_calls = 0usize;
            let mut budget_skipped = 0usize;
            // Join ALL workers before taking the shared cache: taking it
            // early empties the cache under still-running workers, which
            // then re-fetch the in-revm router from RPC (nonexistent
            // on-chain) and silently succeed with empty output.
            let joined = tokio::task::spawn_blocking(move || {
                handles.into_iter().map(|h| h.join()).collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            let mut outcomes = Vec::with_capacity(joined.len());
            let mut worker_error: Option<String> = None;
            for handle in joined {
                match handle {
                    Ok(Ok(outcome)) => outcomes.push(outcome),
                    Ok(Err(e)) => {
                        worker_error.get_or_insert(format!("revm parallel worker: {e}"));
                    }
                    Err(_) => {
                        worker_error.get_or_insert("revm parallel worker panicked".into());
                    }
                }
            }
            // The shared cache is the union of the base cache and
            // everything fetched; worker caches merge on top (deal slot
            // excluded).
            let mut merged = std::mem::take(
                &mut *shared.lock().expect("shared cache lock poisoned"),
            );
            for outcome in outcomes {
                timed_out_calls += outcome.timed_out;
                budget_skipped += outcome.budget_skipped;
                for (idx, res) in outcome.results {
                    out[idx] = res;
                }
                for (pool_id, slots) in outcome.attributed {
                    self.slot_attribution.entry(pool_id).or_default().extend(slots);
                }
                merge_cache(&mut merged, outcome.cache, deal_pair);
            }
            if let Some(e) = worker_error {
                self.warm = Some(merged);
                return Err(e);
            }
            if timed_out_calls > 0 || budget_skipped > 0 {
                tracing::warn!(
                    "revm run finished with {} timed-out call(s), {} budget-skipped, batch elapsed {:?}",
                    timed_out_calls, budget_skipped, batch_start.elapsed()
                );
            }
            let (a_basic, a_storage, a_code, _) = access_counters.snapshot();
            let (f_basic, f_storage, f_code, _) = fetch_counters.snapshot();
            tracing::info!(
                "revm cache stats: block={} warm_block={} age_blocks={} calls={} workers={} elapsed={:?} \
                 evicted_accounts={} evicted_slots={} refetched_slots={} refetch_failed={} refetch_elapsed={:?} \
                 scoped_pm_changes={} scoped_slots_evicted={} pm_slots_retained={} whole_pm_evictions={} \
                 attributed_pools={} attributed_slots={} \
                 accesses(basic/storage/code)={}/{}/{} fetches={}/{}/{} storage_hit_rate={:.3}",
                block, warm_block, if warm_block > 0 { block.saturating_sub(warm_block) } else { 0 }, calldatas.len(), workers, run_start.elapsed(),
                evicted_accounts, evicted_slots, refetched_slots, refetch_failed, refetch_elapsed,
                eviction_stats.scoped_pm_changes, eviction_stats.scoped_slots_evicted,
                eviction_stats.pm_slots_retained, eviction_stats.whole_pm_evictions,
                self.slot_attribution.len(),
                self.slot_attribution.values().map(|s| s.len()).sum::<usize>(),
                a_basic, a_storage, a_code, f_basic, f_storage, f_code,
                if a_storage > 0 { 1.0 - f_storage as f64 / a_storage as f64 } else { 1.0 }
            );
            // Optional correctness check (`REVM_PARALLEL_VERIFY=1`):
            // re-run the whole batch serially on the merged (now warm)
            // cache at the same fork block and compare per-call results.
            // Mismatches where either side timed out are wall-clock
            // artifacts, counted separately from hard mismatches.
            if std::env::var("REVM_PARALLEL_VERIFY").is_ok() {
                let jobs: Vec<(usize, Vec<u8>, Option<[u8; 32]>)> = calldatas
                    .iter()
                    .enumerate()
                    .map(|(idx, data)| {
                        (idx, data.clone(), deal.and_then(|(_, a)| a.get(idx).copied()))
                    })
                    .collect();
                let shared_verify =
                    Arc::new(std::sync::Mutex::new(merged.clone()));
                let provider = prefetch_provider.clone();
                let fetch_c = Arc::new(DbCounters::default());
                let access_c = Arc::new(DbCounters::default());
                let handle = tokio::runtime::Handle::current();
                let verify_thread = std::thread::spawn(move || {
                    let _guard = handle.enter();
                    run_worker(
                        provider, block, shared_verify, tgt, jobs, deal_pair,
                        call_timeout, None, false, fetch_c, access_c,
                    )
                });
                // Same rule as the main join: never park a runtime worker.
                let verify = tokio::task::spawn_blocking(move || verify_thread.join())
                    .await
                    .unwrap_or_else(|_| Err(Box::new(()) as Box<dyn std::any::Any + Send>));
                match verify {
                    Ok(Ok(outcome)) => {
                        let mut matches = 0usize;
                        let mut hard_mismatch = 0usize;
                        for (idx, serial) in &outcome.results {
                            if &out[*idx] == serial {
                                matches += 1;
                            } else {
                                hard_mismatch += 1;
                                if hard_mismatch <= 3 {
                                    tracing::warn!(
                                        "revm parallel verify mismatch call {}: parallel={:?} serial={:?}",
                                        idx,
                                        out[*idx].as_ref().map(|(b, g)| (b.len(), *g)),
                                        serial.as_ref().map(|(b, g)| (b.len(), *g)),
                                    );
                                }
                            }
                        }
                        tracing::info!(
                            "revm parallel verify: {}/{} match, {} mismatch \
                             (parallel timed_out={}, serial timed_out={})",
                            matches, calldatas.len(), hard_mismatch,
                            timed_out_calls, outcome.timed_out
                        );
                    }
                    Ok(Err(e)) => tracing::warn!("revm parallel verify failed: {e}"),
                    Err(_) => tracing::warn!("revm parallel verify panicked"),
                }
            }
            self.warm = Some(merged);
            #[cfg(feature = "persistent-cache")]
            self.persist_snapshot(block, persist_block_hash);
            return Ok(out);
        } else {
            // Rebuild the evm dropped after target/deal resolution above.
            let alloy_db = WrapDatabaseAsync::new(AlloyDB::new(prefetch_provider.clone(), block.into()))
                .ok_or("revm AlloyDB needs a tokio runtime")?;
            let counting_db = CountingDb { inner: alloy_db, counters: fetch_counters.clone() };
            let mut cache_db = CacheDB::new(counting_db);
            cache_db.cache = base_cache;
            let counting_cache_db = CountingCacheDb { inner: cache_db, counters: access_counters.clone() };
            let mut evm = Context::mainnet().with_db(counting_cache_db)
                .build_mainnet_with_inspector(RevertTracer {
                    enabled: trace_on,
                    attribution_enabled: std::env::var("REVM_NO_SLOT_ATTRIBUTION").is_err(),
                    ..Default::default()
                });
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
                 scoped_pm_changes={} scoped_slots_evicted={} pm_slots_retained={} whole_pm_evictions={} \
                 attributed_pools={} attributed_slots={} \
                 accesses(basic/storage/code)={}/{}/{} fetches={}/{}/{} storage_hit_rate={:.3}",
                block, warm_block, if warm_block > 0 { block.saturating_sub(warm_block) } else { 0 }, calldatas.len(), run_start.elapsed(),
                evicted_accounts, evicted_slots, refetched_slots, refetch_failed, refetch_elapsed,
                eviction_stats.scoped_pm_changes, eviction_stats.scoped_slots_evicted,
                eviction_stats.pm_slots_retained, eviction_stats.whole_pm_evictions,
                self.slot_attribution.len(),
                self.slot_attribution.values().map(|s| s.len()).sum::<usize>(),
                a_basic, a_storage, a_code, f_basic, f_storage, f_code,
                if a_storage > 0 { 1.0 - f_storage as f64 / a_storage as f64 } else { 1.0 }
            );
            // Merge this batch's access attribution for future scoped evictions.
            for (pool_id, slots) in std::mem::take(&mut evm.inspector.attributed) {
                self.slot_attribution.entry(pool_id).or_default().extend(slots);
            }
            // Reclaim the (now warmer) cache for the next call.
            self.warm = Some(std::mem::take(
                &mut evm.ctx.journaled_state.database.inner.cache,
            ));
            drop(evm); // !Send; must not live across the persist await
            #[cfg(feature = "persistent-cache")]
            self.persist_snapshot(block, persist_block_hash);
            Ok(out)
        }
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
    use revm::primitives::{B256, U256};

    // Chunk so a single `extsload(bytes32[])` stays well under RPC response limits.
    let chunk_pools: usize = std::env::var("REVM_PREFETCH_CHUNK").ok()
        .and_then(|s| s.parse().ok()).filter(|&n| n > 0).unwrap_or(150);
    let block_id = BlockId::from(block);
    let provider = provider.clone();

    // Build the 4 fixed slots per pool, tracking the parallel slot list for seeding.
    let mut all_slots: Vec<B256> = Vec::with_capacity(pool_ids.len() * 4);
    for pid in pool_ids {
        let base = v4_pool_state_base(*pid);
        for off in 0u64..4 {
            all_slots.push(B256::from((base + U256::from(off)).to_be_bytes::<32>()));
        }
    }

    // extsload in bounded chunks (chunk_pools pools → chunk_pools*4
    // slots/call), chunks fetched concurrently (bounded by
    // REVM_PREFETCH_CONCURRENCY, default 8) — all pinned to `block_id`,
    // so the seeded state is the same snapshot the serial version read.
    use futures::StreamExt;
    let concurrency: usize = std::env::var("REVM_PREFETCH_CONCURRENCY")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(8);
    let chunks: Vec<Vec<B256>> =
        all_slots.chunks(chunk_pools * 4).map(|c| c.to_vec()).collect();
    let mut stream = futures::stream::iter(chunks)
        .map(|chunk| {
            let provider = provider.clone();
            async move {
                let ext = IExtsload::new(pool_manager, &provider);
                let res = ext.extsload(chunk.clone()).block(block_id).call().await;
                (chunk, res)
            }
        })
        .buffer_unordered(concurrency);
    let mut kv: Vec<(U256, U256)> = Vec::with_capacity(all_slots.len());
    let mut got_any = false;
    while let Some((chunk, res)) = stream.next().await {
        match res {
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

    // PoolManager account info (code/balance/nonce) — fetched concurrently;
    // without it the storage inserts would lazy-load the account.
    let (code, balance, nonce) = tokio::join!(
        async {
            provider.get_code_at(pool_manager).block_id(block_id).await.ok()
                .map(|b| b.to_vec()).unwrap_or_default()
        },
        async { provider.get_balance(pool_manager).block_id(block_id).await.unwrap_or(U256::ZERO) },
        async { provider.get_transaction_count(pool_manager).block_id(block_id).await.unwrap_or(0) },
    );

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

/// evm2 (alloy-rs/evm2) parallel execution path — spike, feature
/// `evm2-validator`, selected at runtime with `EVM2_VALIDATOR=1`.
/// Flag off (or env unset) the revm path above is untouched.
///
/// CacheDB equivalence check (the spike's first branch point):
/// evm2 ships its own `CacheDB`/`Cache` with public `accounts` /
/// `contracts` / `storage` maps, `Cache::merge`, and
/// `insert_account_storage` (deal injection), so evict / merge /
/// snapshot / deal all have direct equivalents. This spike therefore
/// keeps the existing revm `Cache` as the shared/warm representation
/// and converts the worker-local evm2 cache back into a revm `Cache`
/// at batch end, so invalidation, persistence and merging upstream
/// need no changes.
///
/// Known gaps vs the revm path (deliberate spike scope):
/// - No inspector: per-call deadline (`REVM_CALL_TIMEOUT_MS`), revert
///   tracing and V4 slot attribution do not run on this path.
///   Attribution falls back to slot derivation only.
/// - Block env is number-only (revm path also uses defaults besides
///   the fork block); timestamp/basefee-sensitive legs see zeros on
///   both paths.
/// - Spec is pinned to Prague to match revm's mainnet default.
#[cfg(feature = "evm2-validator")]
mod evm2_path {
    use super::*;
    use alloy::consensus::{transaction::Recovered, TxLegacy};
    use alloy::primitives::TxKind as AlloyTxKind;
    use evm2::ethereum::{ethereum_tx_registry, TxEnvelope};
    use evm2::evm::{CacheDB as Evm2CacheDB, DbResult, DynDatabase};
    use evm2::evm::env::BlockEnvExt;
    use evm2::interpreter::Word;
    use evm2::{AccountInfo as Evm2AccountInfo, BaseEvmTypes, Evm, Precompiles, SpecId};

    /// Adapts the revm `DatabaseRef` fetch stack (shared cache + RPC)
    /// to evm2's `DynDatabase`. Reads that miss the worker-local evm2
    /// cache land here and populate the shared revm cache exactly as
    /// on the revm path.
    struct FetchAdapter<D> {
        inner: SharedFetchDb<D>,
    }

    fn to_evm2_info(info: AccountInfo) -> Evm2AccountInfo {
        Evm2AccountInfo {
            balance: Word::from(info.balance),
            nonce: info.nonce,
            code_hash: info.code_hash,
            code: info
                .code
                .map(|c| evm2::bytecode::Bytecode::new_legacy(c.original_bytes())),
            ..Default::default()
        }
    }

    impl<D: DatabaseRef> DynDatabase for FetchAdapter<D>
    where
        D::Error: std::fmt::Display,
    {
        fn get_account(&mut self, address: &Address) -> DbResult<Option<Evm2AccountInfo>> {
            self.inner
                .basic_ref(*address)
                .map(|info| info.map(to_evm2_info))
                .map_err(|e| evm2::DatabaseError::new(std::io::Error::other(e.to_string()), true))
        }
        fn get_code_by_hash(&mut self, code_hash: &B256) -> DbResult<evm2::bytecode::Bytecode> {
            self.inner
                .code_by_hash_ref(*code_hash)
                .map(|c| evm2::bytecode::Bytecode::new_legacy(c.original_bytes()))
                .map_err(|e| evm2::DatabaseError::new(std::io::Error::other(e.to_string()), true))
        }
        fn get_storage(&mut self, address: &Address, key: &Word) -> DbResult<Word> {
            self.inner
                .storage_ref(*address, U256::from(*key))
                .map(Word::from)
                .map_err(|e| evm2::DatabaseError::new(std::io::Error::other(e.to_string()), true))
        }
        fn get_block_hash(&mut self, number: &Word) -> DbResult<B256> {
            self.inner
                .block_hash_ref(U256::from(*number).to::<u64>())
                .map_err(|e| evm2::DatabaseError::new(std::io::Error::other(e.to_string()), true))
        }
    }

    /// Convert the worker-local evm2 cache back to the revm `Cache`
    /// representation the rest of the validator merges/persists.
    fn cache_to_revm(cache: evm2::evm::Cache) -> Cache {
        let mut out = Cache::default();
        for (hash, code) in cache.contracts {
            out.contracts.insert(hash, Bytecode::new_legacy(code.original_bytes()));
        }
        for (addr, storage) in cache.storage {
            let acc = out.accounts.entry(addr).or_insert_with(revm::database::DbAccount::new_not_existing);
            for (slot, val) in storage.slots {
                acc.storage.insert(U256::from(slot), U256::from(val));
            }
        }
        for (addr, info) in cache.accounts {
            if let Some(info) = info {
                let acc = out.accounts.entry(addr).or_default();
                acc.info = AccountInfo {
                    balance: U256::from(info.balance),
                    nonce: info.nonce,
                    code_hash: info.code_hash,
                    code: info.code.map(|c| Bytecode::new_legacy(c.original_bytes())),
                    ..Default::default()
                };
                acc.account_state = revm::database::AccountState::None;
            }
        }
        out.block_hashes.extend(
            cache.block_hashes.into_iter().map(|(n, h)| (U256::from(n), h)),
        );
        out
    }

    /// Worker database handed to the Evm. The `Arc<Mutex<..>>` handle is
    /// retained outside the Evm so the deal injection and the final
    /// cache reclaim do not depend on `Evm::database_as_mut` downcasting
    /// to the exact concrete type. That downcast silently returned
    /// `None` in production (measured 2026-12-22): the worker cache was
    /// never merged back, so accounts fetched into the shared cache
    /// kept placeholder info (empty code hash) and every later batch
    /// reverted early (SafeERC20FailedOperation on WETH) with
    /// executed=0 — the Actions resident empty-ran while looking alive.
    struct SharedWorkerDb<D> {
        inner: Arc<std::sync::Mutex<Evm2CacheDB<FetchAdapter<D>>>>,
    }

    impl<D: DatabaseRef> DynDatabase for SharedWorkerDb<D>
    where
        D::Error: std::fmt::Display,
    {
        fn get_account(&mut self, address: &Address) -> DbResult<Option<Evm2AccountInfo>> {
            self.inner.lock().expect("evm2 worker db lock poisoned").get_account(address)
        }
        fn get_code_by_hash(&mut self, code_hash: &B256) -> DbResult<evm2::bytecode::Bytecode> {
            self.inner.lock().expect("evm2 worker db lock poisoned").get_code_by_hash(code_hash)
        }
        fn get_storage(&mut self, address: &Address, key: &Word) -> DbResult<Word> {
            self.inner.lock().expect("evm2 worker db lock poisoned").get_storage(address, key)
        }
        fn get_block_hash(&mut self, number: &Word) -> DbResult<B256> {
            self.inner.lock().expect("evm2 worker db lock poisoned").get_block_hash(number)
        }
    }

    /// Deal exactly `amt` of `token` to the executor by writing its
    /// ERC20 balance slot in the worker DB cache.
    ///
    /// The DB write alone is NOT enough: the worker reuses one Evm
    /// across jobs, and evm2 retains cached database reads in its
    /// state overlay across `discard()`. Once the balance slot was
    /// loaded by an earlier job, later deals written only into the
    /// DB cache stay invisible and every job executes with the FIRST
    /// dealt balance — engine gross = return - probe amount then
    /// books a large probe's whole output as profit at a small probe
    /// size (Monad fossil ALERT ~21.7 MON, 2026-12-22; the revm path
    /// is immune because its journal reloads from the DB per call).
    /// `reload_storage_slot` rereads the slot from the backing DB,
    /// making the dealt amount both original and current value. The
    /// reread goes through the State's own overlay CacheDB, which
    /// caches the first read too, so the dealt amount must also be
    /// written there or the reload just returns the stale value
    /// (measured: reload alone still saw the first deal).
    fn deal_into<D: DatabaseRef>(
        evm: &mut Evm<'static, BaseEvmTypes>,
        db_handle: &Arc<std::sync::Mutex<Evm2CacheDB<FetchAdapter<D>>>>,
        token: Address,
        slot_key: U256,
        amt: [u8; 32],
    ) where
        D::Error: std::fmt::Display,
    {
        db_handle
            .lock()
            .expect("evm2 worker db lock poisoned")
            .insert_account_storage(
                &token,
                &Word::from(slot_key),
                &Word::from(U256::from_be_bytes(amt)),
            );
        let value = Word::from(U256::from_be_bytes(amt));
        evm.state_mut()
            .overlay_db_mut()
            .insert_account_storage(&token, &Word::from(slot_key), &value);
        let _ = evm.state_mut().reload_storage_slot(&token, &Word::from(slot_key));
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_worker_evm2<P>(
        provider: P,
        block: u64,
        shared: Arc<std::sync::Mutex<Cache>>,
        tgt: Address,
        jobs: Vec<(usize, Vec<u8>, Option<[u8; 32]>)>,
        deal: Option<(Address, U256)>,
        budget_deadline: Option<Instant>,
        fetch_counters: Arc<DbCounters>,
    ) -> Result<WorkerOutcome, String>
    where
        P: alloy_provider::Provider + Clone + Send + Sync + 'static,
    {
        let alloy_db = WrapDatabaseAsync::new(AlloyDB::new(provider, block.into()))
            .ok_or("revm AlloyDB needs a tokio runtime")?;
        let adapter = FetchAdapter {
            inner: SharedFetchDb { inner: alloy_db, shared, fetch_counters },
        };
        let db_handle = Arc::new(std::sync::Mutex::new(Evm2CacheDB::new(adapter)));
        let mut block_env = BlockEnvExt::default();
        block_env.number = U256::from(block);
        block_env.gas_limit = U256::from(30_000_000u64);
        let mut evm = Evm::<'static, BaseEvmTypes>::new(
            SpecId::PRAGUE,
            block_env,
            ethereum_tx_registry(SpecId::PRAGUE),
            SharedWorkerDb { inner: db_handle.clone() },
            Precompiles::base(SpecId::PRAGUE),
        );
        let mut results = Vec::with_capacity(jobs.len());
        let mut budget_skipped = 0usize;
        // EVM2_DIAG=1: log the first few failure reasons per worker.
        let mut diag_left: i32 = if std::env::var("EVM2_DIAG").is_ok() { 40 } else { 0 };
        for (idx, data, amount) in jobs {
            if let Some(deadline) = budget_deadline
                && Instant::now() >= deadline
            {
                budget_skipped += 1;
                results.push((idx, None));
                continue;
            }
            if let (Some((token, slot_key)), Some(amt)) = (deal, amount) {
                deal_into(&mut evm, &db_handle, token, slot_key, amt);
            }
            let tx = TxLegacy {
                chain_id: None,
                nonce: 0,
                gas_price: 0,
                gas_limit: 15_000_000,
                to: AlloyTxKind::Call(tgt),
                value: U256::ZERO,
                input: data.into(),
            };
            let recovered = Recovered::new_unchecked(TxEnvelope::Legacy(tx), REVM_CALLER);
            let out = match evm.transact(&recovered) {
                Ok(executed) => {
                    let result = executed.discard();
                    if result.status {
                        if std::env::var("EVM2_DIAG").is_ok() {
                            tracing::warn!(
                                "evm2 diag: idx={} success gas={}",
                                idx,
                                result.tx_gas_used()
                            );
                        }
                        Some((result.output.to_vec(), result.tx_gas_used()))
                    } else {
                        if diag_left > 0 {
                            diag_left -= 1;
                            tracing::warn!(
                                "evm2 diag: idx={} stop={:?} gas={} output=0x{}",
                                idx,
                                result.stop,
                                result.tx_gas_used(),
                                result
                                    .output
                                    .iter()
                                    .take(64)
                                    .map(|b| format!("{b:02x}"))
                                    .collect::<String>()
                            );
                        }
                        None
                    }
                }
                Err(e) => {
                    if diag_left > 0 {
                        diag_left -= 1;
                        tracing::warn!("evm2 diag: idx={} transact error: {e:?}", idx);
                    }
                    None
                }
            };
            results.push((idx, out));
        }
        drop(evm);
        let cache = std::mem::take(
            &mut db_handle.lock().expect("evm2 worker db lock poisoned").cache,
        );
        if std::env::var("EVM2_DIAG").is_ok() {
            tracing::warn!(
                "evm2 diag: worker cache accounts={} contracts={} storage_accounts={}",
                cache.accounts.len(),
                cache.contracts.len(),
                cache.storage.len()
            );
        }
        Ok(WorkerOutcome {
            results,
            cache: cache_to_revm(cache),
            attributed: SlotAttribution::default(),
            timed_out: 0,
            budget_skipped,
        })
    }

    #[cfg(test)]
    mod deal_tests {
        use super::*;
        use alloy::consensus::{transaction::Recovered, TxLegacy};
        use alloy::primitives::TxKind as AlloyTxKind;
        use evm2::ethereum::{ethereum_tx_registry, TxEnvelope};
        use evm2::evm::env::BlockEnvExt;

        /// Regression (2026-12-22 Monad fossil ALERT ~21.7 MON): the
        /// worker reuses one Evm across jobs and deals a different
        /// input amount before each. evm2 retains cached database
        /// reads in its state overlay across `discard()`, so a deal
        /// written only into the DB cache is invisible after the slot
        /// was first loaded — every later job executes with the FIRST
        /// dealt balance, and engine gross = return - probe amount
        /// books the whole output of a large probe as profit at a
        /// small probe size. Each deal must be visible to the next tx.
        #[test]
        fn deal_amount_is_visible_to_each_job() {
            // Token contract: return storage[1] (the dealt balance).
            let token = Address::repeat_byte(0x77);
            let code = vec![0x60, 0x01, 0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3];
            let shared = Arc::new(std::sync::Mutex::new(Cache::default()));
            let adapter = FetchAdapter {
                inner: SharedFetchDb {
                    inner: revm::database::EmptyDB::default(),
                    shared,
                    fetch_counters: Arc::new(DbCounters::default()),
                },
            };
            let db_handle = Arc::new(std::sync::Mutex::new(Evm2CacheDB::new(adapter)));
            db_handle.lock().unwrap().insert_account_info(
                &token,
                Evm2AccountInfo {
                    nonce: 1,
                    code_hash: revm::primitives::keccak256(&code),
                    code: Some(evm2::bytecode::Bytecode::new_legacy(code.into())),
                    ..Default::default()
                },
            );
            let mut block_env = BlockEnvExt::default();
            block_env.gas_limit = U256::from(30_000_000u64);
            let mut evm = Evm::<'static, BaseEvmTypes>::new(
                SpecId::PRAGUE,
                block_env,
                ethereum_tx_registry(SpecId::PRAGUE),
                SharedWorkerDb { inner: db_handle.clone() },
                Precompiles::base(SpecId::PRAGUE),
            );
            let slot = U256::from(1u64);
            for amt in [536u64, 8, 0, 21] {
                deal_into(&mut evm, &db_handle, token, slot, U256::from(amt).to_be_bytes::<32>());
                let tx = TxLegacy {
                    chain_id: None,
                    nonce: 0,
                    gas_price: 0,
                    gas_limit: 1_000_000,
                    to: AlloyTxKind::Call(token),
                    value: U256::ZERO,
                    input: Default::default(),
                };
                let result = evm
                    .transact(&Recovered::new_unchecked(TxEnvelope::Legacy(tx), REVM_CALLER))
                    .unwrap()
                    .discard();
                assert!(result.status);
                assert_eq!(
                    U256::from_be_slice(&result.output),
                    U256::from(amt),
                    "dealt amount {amt} not visible to tx"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_parallel_workers_defaults_and_clamps() {
        assert_eq!(parse_parallel_workers(None), 16);
        assert_eq!(parse_parallel_workers(Some("1")), 1);
        assert_eq!(parse_parallel_workers(Some("16")), 16);
        assert_eq!(parse_parallel_workers(Some("0")), 1);
        assert_eq!(parse_parallel_workers(Some("999")), 32);
        assert_eq!(parse_parallel_workers(Some("junk")), 16);
    }

    #[test]
    fn parse_fetch_chunk_defaults_and_clamps() {
        assert_eq!(parse_fetch_chunk(None), 100);
        assert_eq!(parse_fetch_chunk(Some("1")), 1);
        assert_eq!(parse_fetch_chunk(Some("25")), 25);
        assert_eq!(parse_fetch_chunk(Some("0")), 1);
        assert_eq!(parse_fetch_chunk(Some("99999")), 1000);
        assert_eq!(parse_fetch_chunk(Some("junk")), 100);
    }

    #[test]
    fn batch_read_params_and_hex_parse() {
        let addr = Address::repeat_byte(0xab);
        let (method, params) = Read::Slot(addr, U256::from(0x2au64)).rpc_params(0x10).unwrap();
        assert_eq!(method, "eth_getStorageAt");
        assert_eq!(params[1], "0x2a");
        assert_eq!(params[2], "0x10");
        assert!(Read::Extsload(addr, vec![]).rpc_params(1).is_none());
        assert_eq!(
            parse_hex_u256(&serde_json::json!("0x2a")).unwrap(),
            U256::from(42u64)
        );
        assert_eq!(parse_hex_u256(&serde_json::json!("0x0")).unwrap(), U256::ZERO);
        assert!(parse_hex_u256(&serde_json::json!(42)).is_err());
    }

    #[test]
    fn shared_fetch_basic_ref_stores_real_info_in_shared_cache() {
        // Regression (2026-12-22 evm2 empty-run): basic_ref used
        // `entry().or_default()`, whose info() is Some(default) with an
        // empty code hash, so fetched account info was never stored in
        // the shared cache and later hits served the placeholder —
        // contract accounts looked like EOAs (SafeERC20FailedOperation).
        struct MockDb;
        impl DatabaseRef for MockDb {
            type Error = std::convert::Infallible;
            fn basic_ref(&self, _address: Address) -> Result<Option<AccountInfo>, Self::Error> {
                let code = Bytecode::new_legacy(vec![0x60, 0x00].into());
                Ok(Some(AccountInfo {
                    balance: U256::from(123u64),
                    nonce: 7,
                    code_hash: code.hash_slow(),
                    code: Some(code),
                    ..Default::default()
                }))
            }
            fn code_by_hash_ref(&self, _hash: B256) -> Result<Bytecode, Self::Error> {
                Ok(Bytecode::default())
            }
            fn storage_ref(&self, _a: Address, _i: U256) -> Result<U256, Self::Error> {
                Ok(U256::ZERO)
            }
            fn block_hash_ref(&self, _n: u64) -> Result<B256, Self::Error> {
                Ok(B256::ZERO)
            }
        }
        let shared = Arc::new(std::sync::Mutex::new(Cache::default()));
        let db = SharedFetchDb {
            inner: MockDb,
            shared: shared.clone(),
            fetch_counters: Arc::new(DbCounters::default()),
        };
        let addr = Address::repeat_byte(0x42);
        let info = db.basic_ref(addr).unwrap().unwrap();
        assert_eq!(info.balance, U256::from(123u64));
        // Second read must serve the real info from the shared cache,
        // not a default placeholder.
        let cached = db.basic_ref(addr).unwrap().unwrap();
        assert_eq!(cached.balance, U256::from(123u64));
        assert_eq!(cached.nonce, 7);
        assert_ne!(cached.code_hash, revm::primitives::KECCAK_EMPTY);
        let shared = shared.lock().unwrap();
        assert_eq!(shared.accounts[&addr].info().unwrap().code_hash, cached.code_hash);
    }

    #[test]
    fn merge_cache_unions_slots_and_excludes_deal_slot() {
        use revm::database::DbAccount;
        let token = Address::repeat_byte(0x11);
        let pool = Address::repeat_byte(0x22);
        let deal_slot = U256::from(7u64);
        let mut dst = Cache::default();
        let mut acc = DbAccount::default();
        acc.storage.insert(U256::from(1u64), U256::from(10u64));
        dst.accounts.insert(token, acc);
        // Worker cache: same token with an extra slot + synthetic deal
        // balance, plus a pool the base cache never touched.
        let mut src = Cache::default();
        let mut acc = DbAccount::default();
        acc.storage.insert(U256::from(1u64), U256::from(10u64));
        acc.storage.insert(U256::from(2u64), U256::from(20u64));
        acc.storage.insert(deal_slot, U256::from(999u64));
        src.accounts.insert(token, acc);
        let mut acc = DbAccount::default();
        acc.storage.insert(deal_slot, U256::from(5u64));
        src.accounts.insert(pool, acc);
        merge_cache(&mut dst, src, Some((token, deal_slot)));
        let tok = &dst.accounts[&token];
        assert_eq!(tok.storage[&U256::from(1u64)], U256::from(10u64));
        assert_eq!(tok.storage[&U256::from(2u64)], U256::from(20u64));
        assert!(!tok.storage.contains_key(&deal_slot), "deal slot excluded");
        // Exclusion is scoped to the deal token only.
        assert_eq!(dst.accounts[&pool].storage[&deal_slot], U256::from(5u64));
    }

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
        let (evicted, stats) = evict_from_cache(&mut cache, &inv, &SlotAttribution::default());
        assert_eq!(stats.whole_pm_evictions, 1);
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

    #[cfg(feature = "persistent-cache")]
    #[test]
    fn snapshot_roundtrip_preserves_accounts_slots_and_code() {
        use revm::database::DbAccount;
        let token = Address::repeat_byte(0x11);
        let mut cache = Cache::default();
        let code = Bytecode::new_raw(vec![0x60, 0x00, 0x60, 0x00].into());
        let hash = code.hash_slow();
        cache.contracts.insert(hash, code);
        let mut info = AccountInfo::default();
        info.balance = U256::from(12345u64);
        info.nonce = 7;
        info.code_hash = hash;
        let mut acc = DbAccount::from(info);
        acc.storage.insert(U256::from(3u64), U256::from(999u64));
        cache.accounts.insert(token, acc);
        let snap = RevmSnapshot::from_cache(
            &cache,
            100,
            B256::repeat_byte(0xab),
            Some(Address::repeat_byte(0x22)),
            &SlotAttribution::default(),
        );
        let bytes = serde_json::to_vec(&snap).unwrap();
        let snap2: RevmSnapshot = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(snap2.block, 100);
        let restored = snap2.into_cache();
        let acc = &restored.accounts[&token];
        assert_eq!(acc.info.balance, U256::from(12345u64));
        assert_eq!(acc.info.nonce, 7);
        assert_eq!(acc.storage[&U256::from(3u64)], U256::from(999u64));
        assert!(restored.contracts.contains_key(&hash));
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

    fn v4_change(pool_id: B256, kind: V4ChangeKind) -> V4PoolChange {
        V4PoolChange { pool_manager: Address::repeat_byte(0x44), pool_id, tick_spacing: 60, kind }
    }

    #[test]
    fn scoped_v4_eviction_keeps_other_pools_warm() {
        use revm::database::DbAccount;
        let pm = Address::repeat_byte(0x44);
        let changed = B256::repeat_byte(0xAB);
        let other = B256::repeat_byte(0xCD);
        let mut cache = Cache::default();
        let mut acc = DbAccount::default();
        // Prefetch-style fixed slots for both pools + a crossed tick slot.
        for pid in [changed, other] {
            let base = v4_pool_state_base(pid);
            for o in 0u64..4 {
                acc.storage.insert(base + U256::from(o), U256::from(1u64));
            }
        }
        let tick_slot = v4_tick_info_slot(v4_pool_state_base(changed), 60);
        acc.storage.insert(tick_slot, U256::from(1u64));
        acc.storage.insert(tick_slot + U256::from(1u64), U256::from(1u64));
        // Access-attributed non-derivable slot (e.g. protocolFeesAccrued).
        let attributed_slot = U256::from(0xdead_u64);
        acc.storage.insert(attributed_slot, U256::from(1u64));
        cache.accounts.insert(pm, acc);

        let mut attribution = SlotAttribution::default();
        attribution.entry(changed).or_default().insert((pm, attributed_slot));

        let mut inv = CacheInvalidation::default();
        inv.v4_changes.push(v4_change(
            changed,
            V4ChangeKind::Swap { old_tick: 0, new_tick: 130 },
        ));
        let (evicted, stats) = evict_from_cache(&mut cache, &inv, &attribution);
        assert_eq!(stats.whole_pm_evictions, 0);
        assert_eq!(stats.scoped_pm_changes, 1);
        // 4 fixed + 2 cached tick words + 1 attributed.
        assert_eq!(stats.scoped_slots_evicted, 7);
        assert_eq!(stats.pm_slots_retained, 4, "other pool's fixed slots stay warm");
        let pm_acc = cache.accounts.get(&pm).expect("PM account retained");
        let other_base = v4_pool_state_base(other);
        for o in 0u64..4 {
            assert!(pm_acc.storage.contains_key(&(other_base + U256::from(o))));
        }
        assert_eq!(evicted.len(), 1);
        assert!(evicted[0].extsload);
        assert_eq!(evicted[0].slots.len(), 7);
    }

    #[test]
    fn v4_change_slots_derivation_and_fallback() {
        let pid = B256::repeat_byte(0xAB);
        let base = v4_pool_state_base(pid);
        // Donate: fixed slots only.
        let slots = v4_change_slots(&v4_change(pid, V4ChangeKind::Donate)).unwrap();
        assert_eq!(slots.len(), 4);
        assert!(slots.contains(&base));
        // Swap crossing ticks 0 and 60 (spacing 60): 4 + 2 ticks * 3 words.
        let slots = v4_change_slots(&v4_change(
            pid,
            V4ChangeKind::Swap { old_tick: -10, new_tick: 70 },
        ))
        .unwrap();
        assert_eq!(slots.len(), 4 + 6);
        assert!(slots.contains(&v4_tick_info_slot(base, 0)));
        assert!(slots.contains(&v4_tick_info_slot(base, 60)));
        // ModifyLiquidity: 4 fixed + 2*(3 tick + 1 bitmap) + 3 position.
        let slots = v4_change_slots(&v4_change(
            pid,
            V4ChangeKind::ModifyLiquidity {
                tick_lower: -60,
                tick_upper: 120,
                sender: Address::repeat_byte(9),
                salt: B256::ZERO,
            },
        ))
        .unwrap();
        assert_eq!(slots.len(), 4 + 8 + 3);
        // Unknown spacing / absurd crossing range ⇒ whole-PM fallback.
        let mut bad = v4_change(pid, V4ChangeKind::Swap { old_tick: 0, new_tick: 10 });
        bad.tick_spacing = 0;
        assert!(v4_change_slots(&bad).is_none());
        let huge = v4_change(
            pid,
            V4ChangeKind::Swap { old_tick: -800_000, new_tick: 800_000 },
        );
        assert!(v4_change_slots(&huge).is_none());
    }

    #[test]
    fn parse_v4_pool_id_from_swap_calldata() {
        let c0 = Address::repeat_byte(1);
        let c1 = Address::repeat_byte(2);
        let hooks = Address::ZERO;
        let mut input = Vec::new();
        input.extend_from_slice(
            &revm::primitives::keccak256(
                "swap((address,address,uint24,int24,address),(bool,int256,uint160),bytes)",
            )
            .0[..4],
        );
        let mut word = |bytes: &[u8]| {
            let mut w = [0u8; 32];
            w[32 - bytes.len()..].copy_from_slice(bytes);
            input.extend_from_slice(&w);
        };
        word(c0.as_slice());
        word(c1.as_slice());
        word(&3000u32.to_be_bytes()[1..]);
        word(&60i32.to_be_bytes()[1..]);
        word(hooks.as_slice());
        let expected = crate::pools::uniswap_v4::compute_pool_id(c0, c1, 3000, 60, hooks);
        assert_eq!(parse_v4_pool_id(&input), Some(expected));
        // Unknown selector / short input ⇒ no attribution.
        input[0] ^= 0xff;
        assert_eq!(parse_v4_pool_id(&input), None);
        assert_eq!(parse_v4_pool_id(&input[..40]), None);
    }


    /// evm2 spike correctness: identical bytecode/state/calldata must
    /// give identical (success, output, gas) on revm and evm2.
    #[cfg(feature = "evm2-validator")]
    #[test]
    fn evm2_matches_revm_on_synthetic_contracts() {
        use alloy::consensus::{transaction::Recovered, TxLegacy};
        use alloy::primitives::TxKind as AlloyTxKind;
        use evm2::ethereum::{ethereum_tx_registry, TxEnvelope};
        use evm2::evm::env::BlockEnvExt;
        use evm2::evm::InMemoryDB;
        use evm2::interpreter::Word;
        use evm2::{AccountInfo as Evm2AccountInfo, BaseEvmTypes, Evm, Precompiles, SpecId};

        let contract = Address::repeat_byte(0x42);
        // (code, slot1 value, expect success)
        let cases: Vec<(Vec<u8>, u64, bool)> = vec![
            // return storage[1] + 2
            (vec![0x60,0x01,0x54,0x60,0x02,0x01,0x60,0x00,0x52,0x60,0x20,0x60,0x00,0xf3], 40, true),
            // sstore storage[2] = storage[1] * 3; return it
            (vec![0x60,0x01,0x54,0x60,0x03,0x02,0x80,0x60,0x02,0x55,0x60,0x00,0x52,0x60,0x20,0x60,0x00,0xf3], 14, true),
            // revert
            (vec![0x60,0x00,0x60,0x00,0xfd], 0, false),
            // keccak256 of 32 zero bytes, return hash
            (vec![0x60,0x20,0x60,0x00,0x20,0x60,0x00,0x52,0x60,0x20,0x60,0x00,0xf3], 0, true),
        ];
        for (code, slot1, expect_ok) in cases {
            // revm
            let mut cache_db = CacheDB::new(revm::database::EmptyDB::default());
            cache_db.insert_account_info(contract, AccountInfo {
                nonce: 1,
                code_hash: revm::primitives::keccak256(&code),
                code: Some(Bytecode::new_legacy(code.clone().into())),
                ..Default::default()
            });
            let _ = cache_db.insert_account_storage(contract, U256::from(1), U256::from(slot1));
            let mut evm = Context::mainnet().with_db(cache_db).build_mainnet();
            let tx = TxEnv::builder().caller(REVM_CALLER).kind(TxKind::Call(contract))
                .gas_limit(1_000_000).gas_price(0).build().unwrap();
            let r = evm.transact(tx).unwrap().result;
            let revm_out = match &r {
                ExecutionResult::Success { output: Output::Call(b), .. } =>
                    (true, b.to_vec(), r.tx_gas_used()),
                _ => (false, Vec::new(), r.tx_gas_used()),
            };

            // evm2
            let mut db = InMemoryDB::default();
            db.insert_account_info(&contract, Evm2AccountInfo {
                nonce: 1,
                code_hash: revm::primitives::keccak256(&code),
                code: Some(evm2::bytecode::Bytecode::new_legacy(code.clone().into())),
                ..Default::default()
            });
            db.insert_account_storage(&contract, &Word::ONE, &Word::from(slot1));
            let mut block_env = BlockEnvExt::default();
            block_env.gas_limit = U256::from(30_000_000u64);
            let mut evm2_evm = Evm::<'static, BaseEvmTypes>::new(
                SpecId::PRAGUE, block_env, ethereum_tx_registry(SpecId::PRAGUE),
                db, Precompiles::base(SpecId::PRAGUE));
            let tx = TxLegacy { chain_id: None, nonce: 0, gas_price: 0,
                gas_limit: 1_000_000, to: AlloyTxKind::Call(contract),
                value: U256::ZERO, input: Default::default() };
            let result = evm2_evm
                .transact(&Recovered::new_unchecked(TxEnvelope::Legacy(tx), REVM_CALLER))
                .unwrap().discard();
            let evm2_out = (result.status, result.output.to_vec(), result.tx_gas_used());
            assert_eq!(revm_out.0, expect_ok);
            assert_eq!(revm_out, evm2_out, "revm/evm2 mismatch");
        }
    }

    #[test]
    fn call_timeout_parsing() {
        assert_eq!(parse_call_timeout(None), Some(Duration::from_millis(10_000)));
        assert_eq!(parse_call_timeout(Some("0")), None);
        assert_eq!(parse_call_timeout(Some("2500")), Some(Duration::from_millis(2_500)));
        assert_eq!(parse_call_timeout(Some("junk")), Some(Duration::from_millis(10_000)));
    }
}
