//! Non-EVM venue adapters (unit 5: "non-EVM other", Solana excluded —
//! that is unit 4's scope).
//!
//! The core solver (`loop_solver` / Möbius sizing) is chain-agnostic; what
//! differs per ecosystem is discovery / quote / encode / simulation. This
//! module is the quote/discovery half for the non-EVM venues that can
//! execute an atomic cycle, in the priority order of the 2026-12-23
//! design survey (volume-ordered, down to where mid-tier bots stop):
//!
//! 1. **Rootstock** — EVM-compatible, so it is *not* here: it is a plain
//!    `Chain::Rootstock` + `DexEntry` rows in [`crate::constants`]
//!    (Uniswap V3 / SushiSwap V2+V3, DEX flash swap). Sei is likewise
//!    EVM-compatible but is handled by unit 1 (existing-leg batch), so it
//!    is deliberately not duplicated here.
//! 2. **[`ekubo`]** (Starknet) — public Quoter API, no key; execution is a
//!    Cairo `ILocker` callback on Core (flash accounting, no principal).
//! 3. **[`sui_cetus`]** (Sui) — Cetus aggregator `find_routes` quote;
//!    execution is a PTB (Cetus `flash_swap` receipt / DeepBook flash
//!    loan). The aggregator quote spans many Sui DEXes, so it is an
//!    upper-bound leg price, not a single-venue leg.
//! 4. **[`tron_sunswap`]** (Tron) — SunSwap V2/V3 (Uniswap forks) read via
//!    TronGrid `triggerconstantcontract`; execution is one TVM tx with a
//!    callback router (V2/V3 flash swap).
//! 5. **[`near_rhea`]** (NEAR) — Rhea classic AMM `get_return` view call;
//!    no DEX flash, so own-capital assumption. NEAR Intents is a
//!    solver/intent system (non-atomic) and is out of scope here.
//! 6. **[`aptos`]** (Aptos) — fullnode view-function client + documented
//!    Thala integration path; no verified lens address yet, so no quote
//!    is claimed.
//!
//! TON / Cardano / XRPL / Injective are **skipped**: their execution
//! models (async message chains, eUTXO batcher, offer book) cannot run
//! an atomic cycle, so they need a separate non-atomic design before any
//! adapter makes sense. They are listed in [`VENUES`] as skipped so the
//! coverage table stays honest.
//!
//! Everything here is **read-only**: quotes and discovery only. No
//! transaction is built, signed, or broadcast, and no router/key is
//! configured. A `gross > 0` roundtrip from these adapters is a
//! *candidate signal*, never an opportunity claim — it still needs
//! hand verification (gas/energy, exact pool state, execution path)
//! before anyone calls it net-profitable.
//!
//! Token identity uses [`TokenId::generic`] (`"<chain>:<id>"` interned),
//! so non-EVM legs can enter the same graph/solver as EVM and Cosmos
//! legs once an execution encoder exists per ecosystem.

pub mod aptos;
pub mod ekubo;
pub mod near_rhea;
pub mod sui_cetus;
pub mod tron_sunswap;

use crate::errors::ArlandaError;
use crate::token_id::TokenId;

/// Implementation status of a non-EVM venue in this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VenueStatus {
    /// Quote/discovery adapter implemented and live-verified.
    QuoteAdapter,
    /// Client + verified constants, but no verified quote path yet.
    Documented,
    /// Deliberately not implemented (non-atomic execution model).
    SkippedNonAtomic,
    /// EVM-compatible: covered by the `DexEntry` registry instead.
    EvmRegistry,
}

/// One row of the non-EVM coverage table. This is the non-EVM analogue of
/// a `DexEntry` row: `DexEntry` is per-EVM-chain config (addresses are
/// 20-byte `Address`es), so non-EVM venues register here instead of
/// forcing felt/coin-type/account strings into EVM-shaped fields.
#[derive(Debug, Clone, Copy)]
pub struct NonevmVenue {
    pub name: &'static str,
    pub chain: &'static str,
    /// DEX flash swap / flash accounting available (no principal needed).
    pub dex_flash: bool,
    /// A multi-leg cycle can execute atomically in one transaction.
    pub atomic: bool,
    pub status: VenueStatus,
    pub note: &'static str,
}

/// Non-EVM coverage table, volume-ordered per the 2026-12-23 survey.
/// Solana is unit 4's scope and intentionally absent.
pub const VENUES: &[NonevmVenue] = &[
    NonevmVenue {
        name: "rhea_classic",
        chain: "near",
        dex_flash: false,
        atomic: true,
        status: VenueStatus::QuoteAdapter,
        note: "v2.ref-finance.near get_return view; own-capital (no DEX flash). NEAR Intents excluded (non-atomic solver system).",
    },
    NonevmVenue {
        name: "sunswap_v3",
        chain: "tron",
        dex_flash: true,
        atomic: true,
        status: VenueStatus::QuoteAdapter,
        note: "UniV3 fork; factory getPool + pool slot0/liquidity via TronGrid. V2 getAmountsOut also wired.",
    },
    NonevmVenue {
        name: "ekubo",
        chain: "starknet",
        dex_flash: true,
        atomic: true,
        status: VenueStatus::QuoteAdapter,
        note: "Public Quoter API (no key) + pair-pools discovery; Cairo ILocker flash accounting for execution.",
    },
    NonevmVenue {
        name: "cetus_aggregator",
        chain: "sui",
        dex_flash: true,
        atomic: true,
        status: VenueStatus::QuoteAdapter,
        note: "Aggregator find_routes quote (multi-DEX upper bound); PTB + flash_swap/DeepBook flash loan for execution.",
    },
    NonevmVenue {
        name: "rootstock_uniswap_v3+sushiswap",
        chain: "rootstock",
        dex_flash: true,
        atomic: true,
        status: VenueStatus::EvmRegistry,
        note: "EVM-compatible: Chain::Rootstock DexEntry rows in constants.rs, not this module.",
    },
    NonevmVenue {
        name: "thalaswap",
        chain: "aptos",
        dex_flash: false,
        atomic: true,
        status: VenueStatus::Documented,
        note: "Router SDK exists but no verified on-chain lens/quote address yet; fullnode view client only.",
    },
    NonevmVenue {
        name: "stonfi/dedust",
        chain: "ton",
        dex_flash: false,
        atomic: false,
        status: VenueStatus::SkippedNonAtomic,
        note: "Async message chains: no atomic cycle, no rollback. Separate non-atomic design required.",
    },
    NonevmVenue {
        name: "minswap/sundaeswap",
        chain: "cardano",
        dex_flash: false,
        atomic: false,
        status: VenueStatus::SkippedNonAtomic,
        note: "eUTXO batcher settlement (2 tx): no atomic cycle.",
    },
    NonevmVenue {
        name: "xrpl_dex",
        chain: "xrpl",
        dex_flash: false,
        atomic: false,
        status: VenueStatus::SkippedNonAtomic,
        note: "OfferCreate/AMM book: atomic cycle impractical.",
    },
];

/// A single exact-input quote from a non-EVM adapter. Amounts are base
/// units. `route_hops`/`providers` describe the quoted route when the
/// venue reports it (aggregators split across pools/DEXes).
#[derive(Debug, Clone)]
pub struct NonevmQuote {
    pub venue: &'static str,
    pub token_in: TokenId,
    pub token_out: TokenId,
    pub amount_in: u128,
    pub amount_out: u128,
    /// Block/checkpoint the quote was computed at, when reported.
    pub block: Option<u64>,
    pub route_hops: usize,
    pub providers: Vec<String>,
}

/// A quoted A→B→A roundtrip. `ratio > 1` is gross-positive *before*
/// gas/energy and before hand verification — a candidate signal only.
#[derive(Debug, Clone)]
pub struct Roundtrip {
    pub venue: &'static str,
    pub pair: String,
    pub amount_in: u128,
    pub amount_back: u128,
}

impl Roundtrip {
    pub fn ratio(&self) -> f64 {
        if self.amount_in == 0 {
            return 0.0;
        }
        self.amount_back as f64 / self.amount_in as f64
    }

    pub fn gross_positive(&self) -> bool {
        self.amount_back > self.amount_in
    }
}

/// Shared HTTP client for the adapters (public read APIs, no keys).
pub(crate) fn http_client() -> Result<reqwest::Client, ArlandaError> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .user_agent("arlanda-nonevm/0.1 (read-only quote adapter)")
        .build()
        .map_err(|e| ArlandaError::RpcError(format!("http client: {e}")))
}

pub(crate) async fn get_json(url: &str) -> Result<serde_json::Value, ArlandaError> {
    let resp = http_client()?
        .get(url)
        .send()
        .await
        .map_err(|e| ArlandaError::RpcError(format!("GET {url}: {e}")))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| ArlandaError::RpcError(format!("GET {url} body: {e}")))?;
    if !status.is_success() {
        return Err(ArlandaError::RpcError(format!(
            "GET {url}: HTTP {status}: {}",
            body.chars().take(300).collect::<String>()
        )));
    }
    serde_json::from_str(&body)
        .map_err(|e| ArlandaError::RpcError(format!("GET {url} json: {e}")))
}

/// Parse a JSON number-or-string into `u128` (base-unit amounts routinely
/// exceed `u64`; `serde_json` is built with arbitrary precision here).
pub(crate) fn json_u128(v: &serde_json::Value) -> Option<u128> {
    match v {
        serde_json::Value::String(s) => s.trim().parse().ok(),
        serde_json::Value::Number(n) => n.to_string().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn venue_table_covers_priority_order_and_skips() {
        let names: Vec<_> = VENUES.iter().map(|v| v.name).collect();
        for expected in ["ekubo", "cetus_aggregator", "sunswap_v3", "rhea_classic", "thalaswap"] {
            assert!(names.contains(&expected), "missing {expected}");
        }
        // Non-atomic ecosystems stay explicitly skipped, never silently absent.
        for v in VENUES.iter().filter(|v| !v.atomic) {
            assert_eq!(v.status, VenueStatus::SkippedNonAtomic, "{}", v.name);
        }
        // Solana is unit 4's scope.
        assert!(VENUES.iter().all(|v| v.chain != "solana"));
    }

    #[test]
    fn roundtrip_ratio_and_gross() {
        let r = Roundtrip { venue: "x", pair: "A/B".into(), amount_in: 100, amount_back: 99 };
        assert!((r.ratio() - 0.99).abs() < 1e-12);
        assert!(!r.gross_positive());
    }
}
