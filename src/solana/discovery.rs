//! Solana pool discovery: Raydium (API v3 inventory) + Orca (public API
//! inventory), with concentrated-liquidity state read from chain
//! (`getMultipleAccounts`) because API vault balances are not virtual
//! reserves — quoting a CL pool off vault balances misprices depth and
//! invents phantom cycles. Standard (CP) Raydium pools quote off API vault
//! amounts, which are the actual reserves.
//!
//! Also surfaces the JitoSOL stake-pool mint leg as a capped linear pool,
//! with the exchange rate read from the stake-pool state account
//! (`total_lamports / pool_token_supply`).
//!
//! Jupiter is not discovered as a pool (aggregator — see `jupiter` module).

use serde_json::Value;

use crate::errors::ArlandaError;
use crate::pool::AnyPool;
use crate::token_id::parse_pubkey;

use super::pool::{SolanaCurve, SolanaPool, SolanaVenue};
use super::rpc::SolanaRpc;
use super::tx::programs;

pub const DEFAULT_RAYDIUM_BASE: &str = "https://api-v3.raydium.io";
pub const DEFAULT_ORCA_BASE: &str = "https://api.orca.so/v2/solana";

/// wSOL mint — the Solana profit-token anchor (native SOL wrapped).
pub const WSOL_MINT: &str = "So11111111111111111111111111111111111111112";
pub const USDC_MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
/// JitoSOL mint + its SPL stake-pool account.
pub const JITOSOL_MINT: &str = "J1toso1uCk3RLmjorhTtrVwY9HJ7X8V9yYac6Y7kGCPn";
pub const JITO_STAKE_POOL: &str = "Jito4APyf642JPZPx3hGc6WWJ8zPKtRbRs4P815Awbb";

#[derive(Debug, Clone)]
pub struct SolanaDiscoveryConfig {
    pub raydium_base: String,
    pub orca_base: String,
    /// Minimum discovery-reported TVL (USD) for a pool to enter topology.
    pub min_tvl_usd: f64,
    /// Raydium list pages to fetch (1000 pools/page, liquidity-sorted).
    pub raydium_pages: usize,
    /// Orca pools to fetch (TVL-sorted).
    pub orca_limit: usize,
    /// Include the JitoSOL linear mint leg.
    pub include_lst: bool,
}

impl Default for SolanaDiscoveryConfig {
    fn default() -> Self {
        Self {
            raydium_base: DEFAULT_RAYDIUM_BASE.into(),
            orca_base: DEFAULT_ORCA_BASE.into(),
            min_tvl_usd: 10_000.0,
            raydium_pages: 2,
            orca_limit: 500,
            include_lst: true,
        }
    }
}

impl SolanaDiscoveryConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(v) = std::env::var("RAYDIUM_API_BASE") {
            if !v.trim().is_empty() {
                cfg.raydium_base = v;
            }
        }
        if let Ok(v) = std::env::var("ORCA_API_BASE") {
            if !v.trim().is_empty() {
                cfg.orca_base = v;
            }
        }
        if let Ok(v) = std::env::var("SOLANA_MIN_TVL_USD") {
            if let Ok(n) = v.parse() {
                cfg.min_tvl_usd = n;
            }
        }
        if let Ok(v) = std::env::var("SOLANA_RAYDIUM_PAGES") {
            if let Ok(n) = v.parse() {
                cfg.raydium_pages = n;
            }
        }
        if let Ok(v) = std::env::var("SOLANA_ORCA_LIMIT") {
            if let Ok(n) = v.parse() {
                cfg.orca_limit = n;
            }
        }
        cfg
    }
}

/// Per-source discovery counts, for measurement reporting.
#[derive(Debug, Default, Clone)]
pub struct SolanaDiscoveryStats {
    pub raydium_standard: usize,
    pub raydium_clmm: usize,
    pub orca: usize,
    pub lst: usize,
    pub skipped_below_tvl: usize,
    pub skipped_no_state: usize,
}

/// Discover Solana pools as `AnyPool::Solana` entries ready for the shared
/// topology / loop-solver. Sources that fail are logged and skipped so one
/// venue's outage does not empty the whole set.
pub async fn discover_solana(
    rpc: &SolanaRpc,
    cfg: &SolanaDiscoveryConfig,
) -> Result<(Vec<AnyPool>, SolanaDiscoveryStats), ArlandaError> {
    let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).build().expect("http client");
    let mut stats = SolanaDiscoveryStats::default();
    let mut pools: Vec<SolanaPool> = Vec::new();

    match discover_raydium(&http, rpc, cfg, &mut stats).await {
        Ok(mut p) => pools.append(&mut p),
        Err(e) => tracing::warn!("raydium discovery failed: {e}"),
    }
    match discover_orca(&http, rpc, cfg, &mut stats).await {
        Ok(mut p) => pools.append(&mut p),
        Err(e) => tracing::warn!("orca discovery failed: {e}"),
    }
    if cfg.include_lst {
        match discover_jitosol_leg(rpc).await {
            Ok(p) => {
                stats.lst = 1;
                pools.push(p);
            }
            Err(e) => tracing::warn!("jitosol leg discovery failed: {e}"),
        }
    }

    // Dedup by pool id (Raydium list pages can overlap as liquidity shifts).
    let mut seen = std::collections::HashSet::new();
    pools.retain(|p| seen.insert(p.id));
    Ok((pools.into_iter().map(AnyPool::Solana).collect(), stats))
}

async fn get_json(http: &reqwest::Client, url: &str) -> Result<Value, ArlandaError> {
    let resp = http
        .get(url)
        .send()
        .await
        .map_err(|e| ArlandaError::Internal(format!("GET {url}: {e}")))?;
    resp.json()
        .await
        .map_err(|e| ArlandaError::Internal(format!("GET {url} decode: {e}")))
}

fn mint_of(v: &Value) -> Option<([u8; 32], u8)> {
    // Raydium: {"address": "...", "decimals": 9, ...}
    // Orca:    {"address": "...", "decimals": 9, ...} (same shape)
    let addr = v["address"].as_str().and_then(parse_pubkey)?;
    // Decimals must be explicit: defaulting to 0 rescales CP reserves by
    // 10^decimals and invents phantom spot prices.
    let decimals = v["decimals"].as_u64()? as u8;
    Some((addr, decimals))
}

async fn discover_raydium(
    http: &reqwest::Client,
    rpc: &SolanaRpc,
    cfg: &SolanaDiscoveryConfig,
    stats: &mut SolanaDiscoveryStats,
) -> Result<Vec<SolanaPool>, ArlandaError> {
    let mut standard: Vec<SolanaPool> = Vec::new();
    let mut clmm_candidates: Vec<SolanaPool> = Vec::new();
    for page in 1..=cfg.raydium_pages.max(1) {
        let url = format!(
            "{}/pools/info/list?poolType=all&poolSortField=liquidity&sortType=desc&pageSize=1000&page={}",
            cfg.raydium_base.trim_end_matches('/'),
            page
        );
        let v = get_json(http, &url).await?;
        // Envelope: {success, data: {count, data: [items]}} (older shape:
        // data is the array directly). Accept both.
        let items = v["data"]["data"]
            .as_array()
            .or_else(|| v["data"].as_array())
            .cloned()
            .unwrap_or_default();
        if items.is_empty() {
            break;
        }
        for item in &items {
            let Some(pool) = parse_raydium_item(item) else { continue };
            if pool.tvl_usd < cfg.min_tvl_usd {
                stats.skipped_below_tvl += 1;
                continue;
            }
            match pool.venue {
                SolanaVenue::RaydiumClmm => clmm_candidates.push(pool),
                _ => standard.push(pool),
            }
        }
    }
    stats.raydium_standard = standard.len();

    // CLMM state (liquidity / sqrt price / vaults) from chain.
    let ids: Vec<[u8; 32]> = clmm_candidates.iter().map(|p| p.id).collect();
    let accounts = match rpc.get_multiple_accounts(&ids).await {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!("raydium clmm state fetch failed: {e} — keeping standard pools only");
            stats.skipped_no_state += clmm_candidates.len();
            return Ok(standard);
        }
    };
    let mut clmm = Vec::new();
    for (mut pool, acct) in clmm_candidates.into_iter().zip(accounts) {
        match acct.and_then(|a| parse_raydium_clmm_state(&a.data)) {
            Some(state) => {
                pool.curve = SolanaCurve::Concentrated {
                    liquidity: state.liquidity,
                    sqrt_price_x64: state.sqrt_price_x64,
                };
                pool.vault_a = Some(state.vault_a);
                pool.vault_b = Some(state.vault_b);
                pool.tick_spacing = Some(state.tick_spacing);
                pool.tick_current = Some(state.tick_current);
                pool.observation = Some(state.observation);
                pool.amm_config = Some(state.amm_config);
                clmm.push(pool);
            }
            None => stats.skipped_no_state += 1,
        }
    }
    stats.raydium_clmm = clmm.len();
    standard.extend(clmm);
    Ok(standard)
}

fn parse_raydium_item(item: &Value) -> Option<SolanaPool> {
    let id = item["id"].as_str().and_then(parse_pubkey)?;
    let (mint_a, decimals_a) = mint_of(&item["mintA"])?;
    let (mint_b, decimals_b) = mint_of(&item["mintB"])?;
    if mint_a == mint_b {
        return None;
    }
    let program = item["programId"].as_str().and_then(parse_pubkey);
    let venue = match program {
        Some(p) if p == programs::raydium_clmm() => SolanaVenue::RaydiumClmm,
        Some(p) if p == programs::raydium_cpmm() => SolanaVenue::RaydiumCpmm,
        Some(p) if p == programs::raydium_amm_v4() => SolanaVenue::RaydiumAmmV4,
        _ => {
            // Fall back to the type tag ("Standard" / "Concentrated").
            match item["type"].as_str() {
                Some("Concentrated") => SolanaVenue::RaydiumClmm,
                _ => SolanaVenue::RaydiumCpmm,
            }
        }
    };
    // feeRate is a fraction (0.0025 = 0.25%).
    let fee_ppm = (item["feeRate"].as_f64().unwrap_or(0.0) * 1_000_000.0).round() as u32;
    let tvl_usd = item["tvl"].as_f64().unwrap_or(0.0);
    let curve = match venue {
        SolanaVenue::RaydiumClmm => {
            // Placeholder until on-chain state replaces it; zero liquidity
            // keeps it out of topology if the state fetch fails.
            SolanaCurve::Concentrated { liquidity: 0, sqrt_price_x64: 0 }
        }
        _ => {
            let amount_a = item["mintAmountA"].as_f64().unwrap_or(0.0);
            let amount_b = item["mintAmountB"].as_f64().unwrap_or(0.0);
            if !(amount_a > 0.0 && amount_b > 0.0) {
                return None;
            }
            SolanaCurve::ConstantProduct {
                reserve_a: (amount_a * 10f64.powi(decimals_a as i32)) as u128,
                reserve_b: (amount_b * 10f64.powi(decimals_b as i32)) as u128,
            }
        }
    };
    Some(SolanaPool {
        id,
        venue,
        mint_a,
        mint_b,
        decimals_a,
        decimals_b,
        fee_ppm,
        curve,
        tvl_usd,
        vault_a: None,
        vault_b: None,
        tick_spacing: None,
        tick_current: None,
        observation: None,
        amm_config: None,
        token_program_a: None,
        token_program_b: None,
    })
}

async fn discover_orca(
    http: &reqwest::Client,
    rpc: &SolanaRpc,
    cfg: &SolanaDiscoveryConfig,
    stats: &mut SolanaDiscoveryStats,
) -> Result<Vec<SolanaPool>, ArlandaError> {
    let url = format!(
        "{}/pools?size={}&sortBy=tvl&sortDirection=desc&minTvl={}",
        cfg.orca_base.trim_end_matches('/'),
        cfg.orca_limit.max(1),
        cfg.min_tvl_usd
    );
    let v = get_json(http, &url).await?;
    let items = v["data"].as_array().cloned().unwrap_or_default();
    let mut candidates: Vec<SolanaPool> = Vec::new();
    for item in &items {
        let Some(pool) = parse_orca_item(item) else { continue };
        if pool.tvl_usd < cfg.min_tvl_usd {
            stats.skipped_below_tvl += 1;
            continue;
        }
        candidates.push(pool);
    }
    // Whirlpool state from chain: liquidity, sqrt price, fee rate, vaults,
    // tick spacing/current — the API inventory is only the pool list.
    let ids: Vec<[u8; 32]> = candidates.iter().map(|p| p.id).collect();
    let accounts = match rpc.get_multiple_accounts(&ids).await {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!("orca state fetch failed: {e}");
            stats.skipped_no_state += candidates.len();
            return Ok(vec![]);
        }
    };
    let mut pools = Vec::new();
    for (mut pool, acct) in candidates.into_iter().zip(accounts) {
        match acct.and_then(|a| parse_whirlpool_state(&a.data)) {
            Some(state) => {
                pool.curve = SolanaCurve::Concentrated {
                    liquidity: state.liquidity,
                    sqrt_price_x64: state.sqrt_price_x64,
                };
                // Whirlpool fee_rate is in hundredths of a basis point
                // (3000 = 0.30% = 3000 ppm — numerically equal to ppm).
                pool.fee_ppm = state.fee_rate as u32;
                pool.mint_a = state.mint_a;
                pool.mint_b = state.mint_b;
                pool.vault_a = Some(state.vault_a);
                pool.vault_b = Some(state.vault_b);
                pool.tick_spacing = Some(state.tick_spacing);
                pool.tick_current = Some(state.tick_current);
                pools.push(pool);
            }
            None => stats.skipped_no_state += 1,
        }
    }
    // Token programs (SPL vs Token-2022) from mint account owners — the
    // swap_v2 encoder names them explicitly. Best-effort: failure leaves
    // the classic-token assumption.
    let mut mints: Vec<[u8; 32]> = Vec::new();
    for p in &pools {
        for m in [p.mint_a, p.mint_b] {
            if !mints.contains(&m) {
                mints.push(m);
            }
        }
    }
    if let Ok(mint_accounts) = rpc.get_multiple_accounts(&mints).await {
        let owner_of: std::collections::HashMap<[u8; 32], [u8; 32]> = mints
            .iter()
            .zip(mint_accounts.iter())
            .filter_map(|(m, a)| a.as_ref().map(|a| (*m, a.owner)))
            .collect();
        for p in &mut pools {
            p.token_program_a = owner_of.get(&p.mint_a).copied();
            p.token_program_b = owner_of.get(&p.mint_b).copied();
        }
    }
    stats.orca = pools.len();
    Ok(pools)
}

fn parse_orca_item(item: &Value) -> Option<SolanaPool> {
    let id = item["address"].as_str().and_then(parse_pubkey)?;
    let (mint_a, decimals_a) = mint_of(&item["tokenA"])?;
    let (mint_b, decimals_b) = mint_of(&item["tokenB"])?;
    if mint_a == mint_b {
        return None;
    }
    // TVL field name varies by API revision; accept the known spellings.
    let tvl_usd = ["tvlUsdc", "tvl", "tvlUsd"]
        .iter()
        .find_map(|k| item[*k].as_f64().or_else(|| item[*k].as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(0.0);
    Some(SolanaPool {
        id,
        venue: SolanaVenue::OrcaWhirlpool,
        mint_a,
        mint_b,
        decimals_a,
        decimals_b,
        fee_ppm: 0, // replaced from on-chain state
        curve: SolanaCurve::Concentrated { liquidity: 0, sqrt_price_x64: 0 },
        tvl_usd,
        vault_a: None,
        vault_b: None,
        tick_spacing: None,
        tick_current: None,
        observation: None,
        amm_config: None,
        token_program_a: None,
        token_program_b: None,
    })
}

// ── on-chain account layouts ────────────────────────────────────────────────

fn read_pubkey(data: &[u8], off: usize) -> Option<[u8; 32]> {
    data.get(off..off + 32)?.try_into().ok()
}
fn read_u16(data: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(off..off + 2)?.try_into().ok()?))
}
fn read_i32(data: &[u8], off: usize) -> Option<i32> {
    Some(i32::from_le_bytes(data.get(off..off + 4)?.try_into().ok()?))
}
fn read_u64(data: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(data.get(off..off + 8)?.try_into().ok()?))
}
fn read_u128(data: &[u8], off: usize) -> Option<u128> {
    Some(u128::from_le_bytes(data.get(off..off + 16)?.try_into().ok()?))
}

/// Orca Whirlpool account (Anchor): discriminator(8), whirlpools_config(32),
/// whirlpool_bump(1), tick_spacing u16, tick_spacing_seed(2), fee_rate u16,
/// protocol_fee_rate u16, liquidity u128, sqrt_price u128,
/// tick_current_index i32, protocol_fee_owed_a u64, protocol_fee_owed_b u64,
/// token_mint_a(32), token_vault_a(32), fee_growth_global_a u128,
/// token_mint_b(32), token_vault_b(32), ...
pub struct WhirlpoolState {
    pub tick_spacing: u16,
    pub fee_rate: u16,
    pub liquidity: u128,
    pub sqrt_price_x64: u128,
    pub tick_current: i32,
    pub mint_a: [u8; 32],
    pub vault_a: [u8; 32],
    pub mint_b: [u8; 32],
    pub vault_b: [u8; 32],
}

pub fn parse_whirlpool_state(data: &[u8]) -> Option<WhirlpoolState> {
    // Offsets: 8 disc + 32 config = 40; bump 40; tick_spacing 41;
    // seed 43..45; fee_rate 45; protocol_fee_rate 47; liquidity 49;
    // sqrt_price 65; tick_current 81; owed_a 85; owed_b 93;
    // mint_a 101; vault_a 133; fee_growth_a 165; mint_b 181; vault_b 213.
    Some(WhirlpoolState {
        tick_spacing: read_u16(data, 41)?,
        fee_rate: read_u16(data, 45)?,
        liquidity: read_u128(data, 49)?,
        sqrt_price_x64: read_u128(data, 65)?,
        tick_current: read_i32(data, 81)?,
        mint_a: read_pubkey(data, 101)?,
        vault_a: read_pubkey(data, 133)?,
        mint_b: read_pubkey(data, 181)?,
        vault_b: read_pubkey(data, 213)?,
    })
}

/// Raydium CLMM PoolState (Anchor): discriminator(8), bump(1),
/// amm_config(32), owner(32), token_mint_0(32), token_mint_1(32),
/// token_vault_0(32), token_vault_1(32), observation_key(32),
/// mint_decimals_0(1), mint_decimals_1(1), tick_spacing u16,
/// liquidity u128, sqrt_price_x64 u128, tick_current i32, ...
pub struct RaydiumClmmState {
    pub amm_config: [u8; 32],
    pub vault_a: [u8; 32],
    pub vault_b: [u8; 32],
    pub observation: [u8; 32],
    pub tick_spacing: u16,
    pub liquidity: u128,
    pub sqrt_price_x64: u128,
    pub tick_current: i32,
}

pub fn parse_raydium_clmm_state(data: &[u8]) -> Option<RaydiumClmmState> {
    // 8 disc + 1 bump = 9; amm_config 9; owner 41; mint0 73; mint1 105;
    // vault0 137; vault1 169; observation 201; decimals 233,234;
    // tick_spacing 235; liquidity 237; sqrt_price 253; tick_current 269.
    Some(RaydiumClmmState {
        amm_config: read_pubkey(data, 9)?,
        vault_a: read_pubkey(data, 137)?,
        vault_b: read_pubkey(data, 169)?,
        observation: read_pubkey(data, 201)?,
        tick_spacing: read_u16(data, 235)?,
        liquidity: read_u128(data, 237)?,
        sqrt_price_x64: read_u128(data, 253)?,
        tick_current: read_i32(data, 269)?,
    })
}

/// Raydium CPMM PoolState (Anchor): discriminator(8), amm_config(32),
/// pool_creator(32), token_0_vault(32), token_1_vault(32), lp_mint(32),
/// token_0_mint(32), token_1_mint(32), token_0_program(32),
/// token_1_program(32), observation_key(32), auth_bump(1), status(1),
/// lp_mint_decimals(1), mint_0_decimals(1), mint_1_decimals(1),
/// lp_supply u64, protocol_fees_0 u64, protocol_fees_1 u64,
/// fund_fees_0 u64, fund_fees_1 u64, open_time u64, recent_epoch u64, ...
/// Vault balances themselves live in the vault token accounts; discovery
/// takes CP reserves from the Raydium API. This parser exists for the swap
/// encoder (vaults/config/observation/token programs).
pub struct RaydiumCpmmState {
    pub amm_config: [u8; 32],
    pub vault_a: [u8; 32],
    pub vault_b: [u8; 32],
    pub mint_a: [u8; 32],
    pub mint_b: [u8; 32],
    pub token_program_a: [u8; 32],
    pub token_program_b: [u8; 32],
    pub observation: [u8; 32],
}

pub fn parse_raydium_cpmm_state(data: &[u8]) -> Option<RaydiumCpmmState> {
    // 8 disc; amm_config 8; creator 40; vault0 72; vault1 104; lp_mint 136;
    // mint0 168; mint1 200; program0 232; program1 264; observation 296.
    Some(RaydiumCpmmState {
        amm_config: read_pubkey(data, 8)?,
        vault_a: read_pubkey(data, 72)?,
        vault_b: read_pubkey(data, 104)?,
        mint_a: read_pubkey(data, 168)?,
        mint_b: read_pubkey(data, 200)?,
        token_program_a: read_pubkey(data, 232)?,
        token_program_b: read_pubkey(data, 264)?,
        observation: read_pubkey(data, 296)?,
    })
}

/// SPL stake-pool state fields the LST leg needs. Layout (borsh):
/// account_type(1), manager(32), staker(32), stake_deposit_authority(32),
/// stake_withdraw_bump_seed(1), validator_list(32), reserve_stake(32),
/// pool_mint(32), manager_fee_account(32), token_program_id(32),
/// total_lamports u64, pool_token_supply u64, ...
pub struct StakePoolState {
    pub reserve_stake: [u8; 32],
    pub pool_mint: [u8; 32],
    pub manager_fee_account: [u8; 32],
    pub total_lamports: u64,
    pub pool_token_supply: u64,
}

pub fn parse_stake_pool_state(data: &[u8]) -> Option<StakePoolState> {
    // reserve_stake 130; pool_mint 162; manager_fee 194;
    // total_lamports 258; pool_token_supply 266.
    Some(StakePoolState {
        reserve_stake: read_pubkey(data, 130)?,
        pool_mint: read_pubkey(data, 162)?,
        manager_fee_account: read_pubkey(data, 194)?,
        total_lamports: read_u64(data, 258)?,
        pool_token_supply: read_u64(data, 266)?,
    })
}

/// JitoSOL mint leg: SOL → JitoSOL at `pool_token_supply / total_lamports`
/// (both 9 decimals, so base-unit rate = that ratio), capped at 1% of pool
/// lamports (own-capital sizing clamps far below this in practice). The
/// stake-pool SOL deposit fee is 0 for Jito; the rate is therefore net.
/// Redeem direction suppressed (epoch-delayed, non-atomic).
pub async fn discover_jitosol_leg(rpc: &SolanaRpc) -> Result<SolanaPool, ArlandaError> {
    let pool_id = parse_pubkey(JITO_STAKE_POOL).unwrap();
    let mint = parse_pubkey(JITOSOL_MINT).unwrap();
    let acct = rpc
        .get_account_info(&pool_id)
        .await?
        .ok_or_else(|| ArlandaError::Internal("jito stake pool account not found".into()))?;
    let state = parse_stake_pool_state(&acct.data)
        .ok_or_else(|| ArlandaError::Internal("jito stake pool state parse failed".into()))?;
    if state.pool_mint != mint {
        return Err(ArlandaError::Internal(
            "jito stake pool layout mismatch: pool_mint field != JitoSOL mint".into(),
        ));
    }
    if state.total_lamports == 0 || state.pool_token_supply == 0 {
        return Err(ArlandaError::Internal("jito stake pool empty".into()));
    }
    let rate01 = state.pool_token_supply as f64 / state.total_lamports as f64;
    Ok(SolanaPool {
        id: pool_id,
        venue: SolanaVenue::StakePoolLst,
        mint_a: parse_pubkey(WSOL_MINT).unwrap(),
        mint_b: mint,
        decimals_a: 9,
        decimals_b: 9,
        fee_ppm: 0,
        curve: SolanaCurve::Linear {
            rate01,
            cap_in_a: (state.total_lamports / 100) as u128,
        },
        tvl_usd: 0.0,
        // Encoder state: vault_a = reserve stake, vault_b = manager fee acct.
        vault_a: Some(state.reserve_stake),
        vault_b: Some(state.manager_fee_account),
        tick_spacing: None,
        tick_current: None,
        observation: None,
        amm_config: None,
        token_program_a: None,
        token_program_b: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_raydium_standard_item() {
        let item = json!({
            "id": crate::token_id::base58_encode(&[8u8; 32]),
            "programId": "675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8",
            "mintA": {"address": WSOL_MINT, "decimals": 9},
            "mintB": {"address": USDC_MINT, "decimals": 6},
            "price": 150.0,
            "mintAmountA": 1000.0,
            "mintAmountB": 150000.0,
            "feeRate": 0.0025,
            "tvl": 300000.0,
            "type": "Standard"
        });
        let p = parse_raydium_item(&item).unwrap();
        assert_eq!(p.venue, SolanaVenue::RaydiumAmmV4);
        assert_eq!(p.fee_ppm, 2500);
        match p.curve {
            SolanaCurve::ConstantProduct { reserve_a, reserve_b } => {
                assert_eq!(reserve_a, 1_000_000_000_000);
                assert_eq!(reserve_b, 150_000_000_000);
            }
            _ => panic!("expected CP"),
        }
    }

    #[test]
    fn parse_orca_item_and_whirlpool_layout() {
        let item = json!({
            "address": crate::token_id::base58_encode(&[7u8; 32]),
            "tokenA": {"address": WSOL_MINT, "decimals": 9},
            "tokenB": {"address": USDC_MINT, "decimals": 6},
            "tvlUsdc": "1234567.89"
        });
        let p = parse_orca_item(&item).unwrap();
        assert_eq!(p.venue, SolanaVenue::OrcaWhirlpool);
        assert!((p.tvl_usd - 1_234_567.89).abs() < 0.01);

        // Synthetic whirlpool account at the documented offsets.
        let mut data = vec![0u8; 653];
        data[41..43].copy_from_slice(&8u16.to_le_bytes());
        data[45..47].copy_from_slice(&3000u16.to_le_bytes());
        data[49..65].copy_from_slice(&1_000_000u128.to_le_bytes());
        data[65..81].copy_from_slice(&(1u128 << 63).to_le_bytes());
        data[81..85].copy_from_slice(&(-20000i32).to_le_bytes());
        data[101..133].copy_from_slice(&parse_pubkey(WSOL_MINT).unwrap());
        data[181..213].copy_from_slice(&parse_pubkey(USDC_MINT).unwrap());
        let s = parse_whirlpool_state(&data).unwrap();
        assert_eq!(s.tick_spacing, 8);
        assert_eq!(s.fee_rate, 3000);
        assert_eq!(s.liquidity, 1_000_000);
        assert_eq!(s.tick_current, -20000);
        assert_eq!(s.mint_a, parse_pubkey(WSOL_MINT).unwrap());
    }

    #[test]
    fn stake_pool_layout_offsets() {
        let mut data = vec![0u8; 400];
        data[162..194].copy_from_slice(&parse_pubkey(JITOSOL_MINT).unwrap());
        data[258..266].copy_from_slice(&9_750_000_000_000_000u64.to_le_bytes());
        data[266..274].copy_from_slice(&7_390_000_000_000_000u64.to_le_bytes());
        let s = parse_stake_pool_state(&data).unwrap();
        assert_eq!(s.pool_mint, parse_pubkey(JITOSOL_MINT).unwrap());
        let rate = s.pool_token_supply as f64 / s.total_lamports as f64;
        assert!((1.0 / rate - 1.3194).abs() < 0.001, "SOL per JitoSOL {}", 1.0 / rate);
    }
}
