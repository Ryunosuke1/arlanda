//! EraVM validator core: in-process, read-only EraVM `eth_call` against a forked
//! ZKsync Era mainnet (chain 324).
//!
//! This is the library half of the sidecar. [`EravmValidator`] holds:
//!   * a WARM [`ForkStorage`] — its `(addr, slot)` value cache and bytecode
//!     (`factory_dep`) cache persist across requests, so repeated reads of the
//!     same chain state never re-hit the RPC.
//!   * the [`BaseSystemContracts`] (playground bootloader + default account +
//!     EVM emulator) loaded ONCE at startup from embedded v29 artifacts.
//!
//! Provisioning findings reproduced verbatim from the PoC:
//!   * `eth_call` MUST run on the *playground* bootloader, not the *proved_batch*
//!     one (playground compiles out signature/nonce/fee/EOA validation).
//!   * The playground bootloader is a build artifact, never deployed on-chain, so
//!     it is embedded here (not fetchable via RPC). The EVM-emulator hash DOES
//!     match the on-chain `zks_getProtocolVersion` value.
//!   * `from` must be an EOA with address > 0xffff (MAX_SYSTEM_CONTRACT_ADDR).
//!   * The caller's L2 base-token balance is overridden to MAX so the bootloader's
//!     mandatory fee-payment step succeeds (read-only: nothing is actually spent).
//!   * A dummy 65-byte signature is injected so the bootloader can hash the tx.
//!   * The L2-block / L1-batch env is seeded from the forked chain's current
//!     SystemContext state (`load_last_l2_block` + the batch-info slot).
//!   * Async RPC is driven from the sync `ReadStorage` trait via `block_in_place`.
//!
//! ARTIFACT/VERSION PINNING: the three `.bin` files under `artifacts/` are the
//! protocol-v29 EraVM bytecodes. They are valid ONLY for the v29
//! `=29.13.0-non-semver-compat` zksync crates pinned in Cargo.toml. If ZKsync Era
//! mainnet advances past protocol v29, the artifacts (and crate pins) must be
//! refreshed — the server logs a loud STDERR warning when it detects a mismatch.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use anyhow::{anyhow, bail, Context, Result};

// ----- alloy (on-chain reads) -----
use alloy::primitives::{Address as AlloyAddress, U256 as AlloyU256};
use alloy::providers::{DynProvider, Provider};

// ----- zksync EraVM stack -----
use zksync_contracts::{BaseSystemContracts, SystemContractCode};
use zksync_multivm::interface::storage::{ReadStorage, StorageView};
use zksync_multivm::interface::L2Block;
use zksync_multivm::interface::{
    ExecutionResult, InspectExecutionMode, L1BatchEnv, L2BlockEnv, SystemEnv, TxExecutionMode,
    VmFactory, VmInterface,
};
use zksync_multivm::vm_latest::constants::BATCH_COMPUTATIONAL_GAS_LIMIT;
use zksync_multivm::vm_latest::utils::l2_blocks::load_last_l2_block;
use zksync_multivm::vm_latest::Vm;
use zksync_system_constants::{SYSTEM_CONTEXT_ADDRESS, SYSTEM_CONTEXT_BLOCK_INFO_POSITION};
use zksync_types::block::unpack_block_info;
use zksync_types::bytecode::BytecodeHash;
use zksync_types::fee_model::BatchFeeInput;
use zksync_types::l2::L2Tx;
use zksync_types::transaction_request::CallRequest;
use zksync_types::utils::storage_key_for_eth_balance;
use zksync_types::{
    h256_to_u256, u256_to_h256, AccountTreeId, Address as ZkAddress, L1BatchNumber, L2ChainId,
    PackedEthSignature, ProtocolVersionId, StorageKey, StorageValue, H256, U256 as ZkU256,
};

pub const CHAIN_ID: u64 = 324;
/// Protocol version the embedded artifacts target. Mainnet `minorVersion` should
/// equal this; otherwise the artifacts may need refreshing.
pub const PINNED_PROTOCOL_MINOR_VERSION: u64 = 29;

const MAX_TX_SIZE: usize = 1_200_000; // anvil-zksync node constant
const ETH_CALL_GAS_LIMIT: u64 = 1 << 31; // big gas ceiling for read-only calls

// ---------------------------------------------------------------------------
// Embedded v29 PLAYGROUND system-contract artifacts (the key provisioning step).
// Same bytes as the PoC; see crate-level docs for why they are embedded.
// ---------------------------------------------------------------------------
const PLAYGROUND_BOOTLOADER: &[u8] = include_bytes!("../artifacts/playground_batch.bin");
const DEFAULT_ACCOUNT: &[u8] = include_bytes!("../artifacts/default_account.bin");
const EVM_EMULATOR: &[u8] = include_bytes!("../artifacts/evm_emulator.bin");

// ---------------------------------------------------------------------------
// Type-boundary conversion helpers (alloy <-> zksync/H-types). These are
// *different* crates, hence the explicit byte-level conversions.
// ---------------------------------------------------------------------------
fn zk_addr_to_alloy(a: ZkAddress) -> AlloyAddress {
    AlloyAddress::from_slice(a.as_bytes())
}
fn h256_to_alloy_u256(h: H256) -> AlloyU256 {
    AlloyU256::from_be_bytes(h.0)
}

// ===========================================================================
// Warm caches, shared across every VM instance / request.
//
// Both maps live behind `Rc<RefCell<..>>` so a cheap `ForkStorage::clone()` can
// be handed to each short-lived `StorageView` (which takes the fork by value)
// while the underlying caches survive after that view is dropped. That is what
// keeps the fork "warm".
// ===========================================================================
type ValueCache = Rc<RefCell<HashMap<(ZkAddress, H256), H256>>>;
type FactoryDepCache = Rc<RefCell<HashMap<H256, Option<Vec<u8>>>>>;

/// Lazily pulls `(address, slot)` values and factory deps (bytecode-by-hash)
/// from the live RPC, caching everything. Implements the *sync* `ReadStorage`
/// trait while driving *async* alloy RPC via a captured tokio `Handle`.
///
/// Cloning is cheap and shares the caches (see module note above).
#[derive(Clone)]
struct ForkStorage {
    provider: DynProvider,
    handle: tokio::runtime::Handle,
    /// Block the fork reads against. Mutated when the validator re-targets a new
    /// block; reads at a stale block must be evicted first (see `EravmValidator`).
    block: u64,
    /// Per-call storage overrides (e.g. funding the caller's base-token balance).
    /// These are request-local and reset on every `eth_call`, so they live in a
    /// plain (non-shared) map that the clone for each call carries its own copy of.
    overrides: HashMap<(ZkAddress, H256), H256>,
    /// WARM cache: `(addr, slot) -> value`. Shared across calls/blocks; evicted
    /// selectively per request for cross-block freshness.
    value_cache: ValueCache,
    /// WARM cache: `bytecode_hash -> bytecode`. Bytecode is content-addressed and
    /// immutable, so this is NEVER evicted.
    factory_dep_cache: FactoryDepCache,
}

impl std::fmt::Debug for ForkStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForkStorage")
            .field("block", &self.block)
            .field("value_cache_len", &self.value_cache.borrow().len())
            .field("factory_dep_cache_len", &self.factory_dep_cache.borrow().len())
            .finish()
    }
}

impl ForkStorage {
    fn new(provider: DynProvider, handle: tokio::runtime::Handle, block: u64) -> Self {
        Self {
            provider,
            handle,
            block,
            overrides: HashMap::new(),
            value_cache: Rc::new(RefCell::new(HashMap::new())),
            factory_dep_cache: Rc::new(RefCell::new(HashMap::new())),
        }
    }

    fn set_override(&mut self, key: &StorageKey, value: H256) {
        let addr = *key.account().address();
        let slot = *key.key();
        self.overrides.insert((addr, slot), value);
    }

    /// Run an async future to completion from inside a *sync* context. Under a
    /// multi-threaded tokio runtime, `block_in_place` moves this task off the
    /// worker so `block_on` can drive the RPC future without deadlocking.
    fn block_on<F: std::future::Future>(&self, fut: F) -> F::Output {
        let handle = self.handle.clone();
        tokio::task::block_in_place(move || handle.block_on(fut))
    }

    fn fetch_storage(&self, addr: ZkAddress, slot: H256) -> H256 {
        let alloy_addr = zk_addr_to_alloy(addr);
        let slot_u256 = h256_to_alloy_u256(slot);
        let provider = self.provider.clone();
        let block = self.block;
        let val: AlloyU256 = self
            .block_on(async move {
                provider
                    .get_storage_at(alloy_addr, slot_u256)
                    .block_id(block.into())
                    .await
            })
            .expect("get_storage_at RPC failed");
        H256(val.to_be_bytes())
    }

    /// Fetch EraVM bytecode by versioned hash via `zks_getBytecodeByHash`. The
    /// RPC returns a JSON array of byte integers (NOT a hex string), or null.
    fn fetch_factory_dep(&self, hash: H256) -> Option<Vec<u8>> {
        let provider = self.provider.clone();
        let hash_hex = format!("0x{}", hex::encode(hash.0));
        let result: Result<Option<Vec<u8>>, _> = self.block_on(async move {
            provider
                .raw_request::<_, Option<Vec<u8>>>("zks_getBytecodeByHash".into(), (hash_hex,))
                .await
        });
        result.unwrap_or(None)
    }
}

impl ReadStorage for ForkStorage {
    fn read_value(&mut self, key: &StorageKey) -> StorageValue {
        let addr = *key.account().address();
        let slot = *key.key();
        if let Some(v) = self.overrides.get(&(addr, slot)) {
            return *v;
        }
        if let Some(v) = self.value_cache.borrow().get(&(addr, slot)) {
            return *v;
        }
        let v = self.fetch_storage(addr, slot);
        self.value_cache.borrow_mut().insert((addr, slot), v);
        v
    }

    fn is_write_initial(&mut self, _key: &StorageKey) -> bool {
        // Read-only fork: every slot is already-written (not initial).
        false
    }

    fn load_factory_dep(&mut self, hash: H256) -> Option<Vec<u8>> {
        if let Some(v) = self.factory_dep_cache.borrow().get(&hash) {
            return v.clone();
        }
        let v = self.fetch_factory_dep(hash);
        self.factory_dep_cache.borrow_mut().insert(hash, v.clone());
        v
    }

    fn get_enumeration_index(&mut self, _key: &StorageKey) -> Option<u64> {
        Some(1)
    }
}

// ---------------------------------------------------------------------------
// Base system contracts: rebuilt from embedded bytes via BytecodeHash, ONCE.
// ---------------------------------------------------------------------------
fn make_system_contract_code(bytecode: Vec<u8>) -> SystemContractCode {
    let hash = BytecodeHash::for_bytecode(&bytecode).value();
    SystemContractCode { code: bytecode, hash }
}

fn build_base_system_contracts() -> BaseSystemContracts {
    let bootloader = make_system_contract_code(PLAYGROUND_BOOTLOADER.to_vec());
    let default_aa = make_system_contract_code(DEFAULT_ACCOUNT.to_vec());
    let evm_emulator = make_system_contract_code(EVM_EMULATOR.to_vec());

    eprintln!(
        "[eravm] playground bootloader hash = 0x{}",
        hex::encode(bootloader.hash.0)
    );
    eprintln!("[eravm] default_aa hash       = 0x{}", hex::encode(default_aa.hash.0));
    eprintln!(
        "[eravm] evm_emulator hash      = 0x{} (must match on-chain)",
        hex::encode(evm_emulator.hash.0)
    );

    BaseSystemContracts {
        bootloader,
        default_aa,
        evm_emulator: Some(evm_emulator),
    }
}

// ---------------------------------------------------------------------------
// Execution env, mirroring anvil-zksync's EthCall path.
// ---------------------------------------------------------------------------
fn build_envs(
    base_system_contracts: BaseSystemContracts,
    last_block: &L2Block,
    current_batch_number: u64,
) -> (L1BatchEnv, SystemEnv) {
    let system_env = SystemEnv {
        zk_porter_available: false,
        version: ProtocolVersionId::latest(), // Version29 == mainnet minorVersion 29
        base_system_smart_contracts: base_system_contracts,
        bootloader_gas_limit: BATCH_COMPUTATIONAL_GAS_LIMIT,
        execution_mode: TxExecutionMode::EthCall,
        default_validation_computational_gas_limit: BATCH_COMPUTATIONAL_GAS_LIMIT,
        chain_id: L2ChainId::from(CHAIN_ID as u32),
    };

    // The bootloader re-derives `prev_block` from SystemContext storage and
    // asserts our `first_l2_block` is exactly number+1 (timestamp >= prev,
    // prev_block_hash == prev block's own hash). Seed from the forked last block.
    let new_block_number = last_block.number + 1;
    let new_block_timestamp = last_block.timestamp + 1;
    // SystemContext.setNewBatch validates newBatchNumber == storedBatch + 1.
    let new_batch_number = current_batch_number + 1;

    let l1_batch_env = L1BatchEnv {
        previous_batch_hash: None,
        number: L1BatchNumber(new_batch_number as u32),
        timestamp: new_block_timestamp,
        fee_input: BatchFeeInput::l1_pegged(50_000_000_000, 250_000_000),
        fee_account: ZkAddress::zero(),
        enforced_base_fee: None,
        first_l2_block: L2BlockEnv {
            number: new_block_number,
            timestamp: new_block_timestamp,
            prev_block_hash: last_block.hash,
            max_virtual_blocks_to_create: 1,
            interop_roots: vec![],
        },
    };

    (l1_batch_env, system_env)
}

/// Outcome of a single read-only call. `None` == revert/halt.
pub type CallOutput = Option<Vec<u8>>;

// ===========================================================================
// EravmValidator: warm, reusable in-process EraVM eth_call engine.
// ===========================================================================
pub struct EravmValidator {
    fork: ForkStorage,
    base_system_contracts: BaseSystemContracts,
    /// The block the warm `value_cache` currently reflects.
    current_block: u64,
}

impl EravmValidator {
    /// Build the validator. Loads `BaseSystemContracts` from embedded artifacts
    /// ONCE and primes a warm fork at `initial_block`.
    pub fn new(provider: DynProvider, handle: tokio::runtime::Handle, initial_block: u64) -> Self {
        let base_system_contracts = build_base_system_contracts();
        let fork = ForkStorage::new(provider, handle, initial_block);
        Self {
            fork,
            base_system_contracts,
            current_block: initial_block,
        }
    }

    /// Number of `(addr, slot)` entries currently warm.
    pub fn value_cache_len(&self) -> usize {
        self.fork.value_cache.borrow().len()
    }

    /// Number of cached bytecodes (immutable, never evicted).
    pub fn factory_dep_cache_len(&self) -> usize {
        self.fork.factory_dep_cache.borrow().len()
    }

    /// Re-target the fork at `block`, applying the warm-cache eviction policy:
    ///
    ///   * `evict = Some(addrs)` — drop only the `value_cache` entries whose
    ///     address is in `addrs` (the pools that changed since last block). Keeps
    ///     the rest warm. This is the bounded-memory hot path.
    ///   * `evict = None` AND the block changed — clear the entire `value_cache`
    ///     (full re-warm), since we can't know which slots went stale.
    ///   * `evict = None` AND block unchanged — keep everything warm.
    ///
    /// `factory_dep_cache` (bytecode-by-hash) is content-addressed and immutable,
    /// so it is NEVER evicted.
    fn retarget(&mut self, block: u64, evict: Option<&[ZkAddress]>) {
        let block_changed = block != self.current_block;
        self.fork.block = block;
        self.current_block = block;

        match evict {
            Some(addrs) if !addrs.is_empty() => {
                let evict_set: HashSet<ZkAddress> = addrs.iter().copied().collect();
                let mut cache = self.fork.value_cache.borrow_mut();
                let before = cache.len();
                cache.retain(|(addr, _slot), _v| !evict_set.contains(addr));
                let removed = before - cache.len();
                eprintln!(
                    "[eravm] retarget block={block} evict={} addr(s) -> dropped {removed} slot(s); {} warm",
                    addrs.len(),
                    cache.len()
                );
            }
            Some(_) => {
                // Empty evict list: nothing to drop, keep the cache warm.
                eprintln!(
                    "[eravm] retarget block={block} evict=[] -> kept {} warm slot(s)",
                    self.fork.value_cache.borrow().len()
                );
            }
            None => {
                if block_changed {
                    let mut cache = self.fork.value_cache.borrow_mut();
                    let dropped = cache.len();
                    cache.clear();
                    eprintln!(
                        "[eravm] retarget block={block} (changed, no evict list) -> full clear, dropped {dropped} slot(s)"
                    );
                } else {
                    eprintln!(
                        "[eravm] retarget block={block} (unchanged) -> kept {} warm slot(s)",
                        self.fork.value_cache.borrow().len()
                    );
                }
            }
        }
    }

    /// Single read-only `eth_call` at `block`. `None` on revert/halt.
    ///
    /// Applies eviction (see [`Self::retarget`]) before serving.
    pub fn eth_call(
        &mut self,
        block: u64,
        to: [u8; 20],
        calldata: &[u8],
        evict: Option<&[ZkAddress]>,
    ) -> CallOutput {
        self.retarget(block, evict);
        self.run_one(ZkAddress::from_slice(&to), calldata.to_vec())
    }

    /// Batch of read-only calls, all at the same `block`. Eviction is applied
    /// ONCE before the batch; each call's output is `None` on revert/halt.
    pub fn eth_call_batch(
        &mut self,
        block: u64,
        calls: &[([u8; 20], Vec<u8>)],
        evict: Option<&[ZkAddress]>,
    ) -> Vec<CallOutput> {
        self.retarget(block, evict);
        calls
            .iter()
            .map(|(to, data)| self.run_one(ZkAddress::from_slice(to), data.clone()))
            .collect()
    }

    /// Execute one call against the WARM fork. The fork is cloned (sharing its
    /// `Rc` caches) into a short-lived `StorageView`; after the VM drops, the
    /// caches remain warm in `self.fork`.
    fn run_one(&self, to: ZkAddress, calldata: Vec<u8>) -> CallOutput {
        match self.run_one_inner(to, calldata) {
            Ok(output) => Some(output),
            Err(e) => {
                // Revert / halt / per-call failure -> null output, never a crash.
                eprintln!("[eravm] call to 0x{} -> null ({e})", hex::encode(to.as_bytes()));
                None
            }
        }
    }

    fn run_one_inner(&self, to: ZkAddress, calldata: Vec<u8>) -> Result<Vec<u8>> {
        // Clone the warm fork (shares Rc caches) and apply per-call overrides.
        let mut fork = self.fork.clone();
        fork.overrides.clear();

        // `from` must be an EOA with address > 0xffff (MAX_SYSTEM_CONTRACT_ADDR).
        let caller: ZkAddress = "0xdeadbeef00000000000000000000000000000001"
            .parse()
            .expect("static caller address parses");

        // Fund the caller's L2 base-token balance so the bootloader's mandatory
        // fee-payment step succeeds (read-only: nothing is actually spent).
        let balance_key = storage_key_for_eth_balance(&caller);
        fork.set_override(&balance_key, u256_to_h256(ZkU256::MAX));

        // One StorageView shared (Rc) by the "load last block" read and the VM.
        let storage = StorageView::new(fork).to_rc_ptr();

        // Read forked chain's current L2 block straight from SystemContext.
        let last_block = load_last_l2_block(&storage)
            .ok_or_else(|| anyhow!("forked chain has no last L2 block (SystemContext empty)"))?;

        // Read forked chain's current L1 batch number (packed batch+timestamp).
        let current_batch_number = {
            let batch_info_key = StorageKey::new(
                AccountTreeId::new(SYSTEM_CONTEXT_ADDRESS),
                SYSTEM_CONTEXT_BLOCK_INFO_POSITION,
            );
            let raw = storage.borrow_mut().read_value(&batch_info_key);
            let (batch_number, _ts) = unpack_block_info(h256_to_u256(raw));
            batch_number
        };

        let (l1_batch_env, system_env) = build_envs(
            self.base_system_contracts.clone(),
            &last_block,
            current_batch_number,
        );

        let call_request = CallRequest {
            from: Some(caller),
            to: Some(to),
            data: Some(zksync_types::web3::Bytes(calldata)),
            // Bootloader checks max_fee_per_gas >= block.basefee; pass generously.
            gas_price: Some(ZkU256::from(1_000_000_000_000u64)), // 1000 gwei
            ..Default::default()
        };
        let mut l2_tx: L2Tx = L2Tx::from_request(call_request.into(), MAX_TX_SIZE, false)
            .context("L2Tx::from_request failed")?;
        l2_tx.common_data.fee.gas_limit = ZkU256::from(ETH_CALL_GAS_LIMIT);
        // Dummy 65-byte signature: EthCall skips validation but needs a parseable blob.
        l2_tx.common_data.signature = PackedEthSignature::from_rsv(&H256::zero(), &H256::zero(), 0)
            .serialize_packed()
            .to_vec();

        let mut vm: Vm<_, zksync_multivm::vm_latest::HistoryDisabled> =
            Vm::new(l1_batch_env, system_env, storage);
        vm.push_transaction(l2_tx.into());
        let res = vm.inspect(&mut Default::default(), InspectExecutionMode::OneTx);

        match res.result {
            ExecutionResult::Success { output } => Ok(output),
            ExecutionResult::Revert { output } => bail!("reverted: {}", output.to_string()),
            ExecutionResult::Halt { reason } => bail!("halted: {reason}"),
        }
    }
}

/// Parse a `0x`-prefixed (or bare) hex 20-byte address into a zksync `Address`.
pub fn parse_zk_address(s: &str) -> Result<ZkAddress> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    let bytes = hex::decode(s).with_context(|| format!("invalid hex address: {s}"))?;
    if bytes.len() != 20 {
        bail!("address must be 20 bytes, got {}", bytes.len());
    }
    Ok(ZkAddress::from_slice(&bytes))
}

/// Parse a `0x`-prefixed (or bare) hex address into a `[u8; 20]`.
pub fn parse_addr_array(s: &str) -> Result<[u8; 20]> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    let bytes = hex::decode(s).with_context(|| format!("invalid hex address: {s}"))?;
    if bytes.len() != 20 {
        bail!("address must be 20 bytes, got {}", bytes.len());
    }
    let mut out = [0u8; 20];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// Parse `0x`-prefixed (or bare) hex calldata into bytes.
pub fn parse_hex_bytes(s: &str) -> Result<Vec<u8>> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    hex::decode(s).with_context(|| format!("invalid hex data: {s}"))
}
