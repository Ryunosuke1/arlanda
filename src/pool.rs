use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use crate::errors::ArlandaError;
use crate::token_id::TokenId;

/// Safely convert a U256 to f64 using its limbs to avoid overflow panics.
pub fn u256_to_f64(u: U256) -> f64 {
    let limbs = u.as_limbs();
    (limbs[0] as f64) + 
    (limbs[1] as f64) * 2.0f64.powi(64) + 
    (limbs[2] as f64) * 2.0f64.powi(128) + 
    (limbs[3] as f64) * 2.0f64.powi(192)
}

/// Synthesize a stable, unique `Address`-shaped pool id from an Astroport pair
/// contract's bech32 string. Astroport pairs have no numeric pool id (unlike
/// Osmosis), so we take the low 20 bytes of the keccak of the contract string.
/// This id is only an internal handle (the real token identity lives in
/// `tokens()`); collisions are astronomically unlikely.
fn astro_contract_id(contract: &str) -> Address {
    Address::from_slice(&alloy::primitives::keccak256(contract.as_bytes())[12..])
}

pub type PoolId = Address;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DexType {
    UniswapV2,
    UniswapV3,
    UniswapV4,
    Curve,
    Identity,
    Aave,
    Sky,
    VelodromeV1Volatile,
    VelodromeV1Stable,
    VelodromeV2Volatile,
    VelodromeV2Stable,
    VelodromeSlipstream,
    KlaySwap,
    Balancer,
    /// A liquidatable lending position as a capped fixed-rate leg (see LiquidationPool).
    Liquidation,
    /// iZiSwap (iZUMi) DL-AMM — point-based CL, quoted via its own eth_call Quoter.
    IziSwap,
    /// Maverick V2 bin AMM — quoted via MaverickV2Quoter.calculateSwap (eth_call).
    Maverick,
    /// Liquidity Book bin AMM (Trader Joe / Merchant Moe) — exact quote via
    /// the pair's own getSwapOut (eth_call), bin traversal offline.
    LiquidityBook,
    /// Fluid DEX T1 (smart collateral/debt) — quoted via
    /// DexReservesResolver.estimateSwapIn (eth_call).
    Fluid,
    /// PancakeSwap Infinity CLAMM — quoted via CLQuoter.quoteExactInputSingle.
    PancakeInfinity,
    /// Algebra CL (QuickSwap V3 / Camelot V3 / THENA Fusion / KittenSwap /
    /// nest) — no fee-tier pool key, dynamic (sometimes directional) fee,
    /// globalState instead of slot0 (see pools::algebra).
    Algebra,
    /// Metric propAMM (oracle-guided bin AMM) — exact local bin-walk quote
    /// from on-chain state, quoter eth_call as the trusted gate.
    Metric,
    /// Linear-rate mint/redeem leg (ERC-4626 / PSM / LST-LRT wrap / aToken):
    /// out = rate·x up to a per-direction cap (see pools::linear).
    Linear,
    /// Raydium AMM v4 / CPMM (Solana constant-product).
    Raydium,
    /// Raydium CLMM (Solana concentrated liquidity).
    RaydiumClmm,
    /// Orca Whirlpool (Solana concentrated liquidity).
    OrcaWhirlpool,
    /// SPL stake-pool LST mint leg (Solana capped linear, e.g. SOL→JitoSOL).
    SolanaLst,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolType {
    AMM,
    StableSwap,
    Identity,
}

#[derive(Debug, Clone)]
pub struct PoolMetadata {
    pub id: PoolId,
    pub dex_type: DexType,
    pub tokens: [Address; 2],
    pub token0_decimals: u8,
    pub token1_decimals: u8,
    pub fee_ppm: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteResponse {
    pub amount_out: U256,
    pub fee: U256,
    pub price_impact_bps: u32,
}

pub trait Pool: Send + Sync {
    fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError>;
    fn supports_pair(&self, token_in: Address, token_out: Address) -> bool;
    fn metadata(&self) -> PoolMetadata;
    fn pool_type(&self) -> PoolType;
    fn is_stale(&self) -> bool;
    fn reserves(&self) -> (U256, U256);
    fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64);
    /// Token identities for this pool's endpoints. Pools store their tokens as
    /// `Address` internally; this boundary lifts them into ecosystem-agnostic
    /// `TokenId`s (EVM pools yield `TokenId::Evm(addr)`).
    fn tokens(&self) -> Vec<TokenId>;
}

use crate::pools::{UniswapV2Pool, UniswapV3Pool, UniswapV4Pool, CurvePool, IdentityPool, AavePool, SkyPool,
    VelodromeV1VolatilePool, VelodromeV1StablePool,
    VelodromeV2VolatilePool, VelodromeV2StablePool,
    VelodromeSlipstreamPool, KlaySwapPool, BalancerPool, LiquidationPool,
    IziSwapPool, MaverickPool, LiquidityBookPool, FluidPool, PancakeInfinityPool,
    LinearPool, AlgebraPool, MetricPool
};
use crate::cosmos::osmosis::cl::OsmosisClPool;
use crate::cosmos::osmosis::gamm::OsmosisGammPool;
use crate::cosmos::osmosis::stableswap::OsmosisStablePool;
use crate::cosmos::astroport::xyk::AstroportXykPool;
use crate::cosmos::astroport::stable::AstroportStablePool;
use crate::solana::pool::{SolanaCurve, SolanaPool, SolanaVenue};

/// A Cosmos-ecosystem pool. Cosmos pools key their tokens on interned denoms
/// (`TokenId::Cosmos`) and are quoted through the shared analytic/loop-solver
/// (their reserves + weights), not the EVM `Address`-keyed `quote_swap` path.
/// EVM-only dispatchers on [`AnyPool`] fail closed for these — a Cosmos pool is
/// never reached under an EVM chain.
#[derive(Debug, Clone)]
pub enum CosmosPool {
    OsmosisGamm(OsmosisGammPool),
    /// Osmosis concentrated-liquidity (V3-style) pool; quoted via the
    /// single-tick virtual-reserve approximation for cycle-finding.
    OsmosisCl(OsmosisClPool),
    /// Osmosis stableswap pool; quoted via the Solidly scaled-invariant
    /// closed form.
    OsmosisStable(OsmosisStablePool),
    /// Astroport `xyk` (constant-product) pair; quoted via the CP closed form
    /// with the commission taken from the output.
    AstroportXyk(AstroportXykPool),
    /// Astroport `stable` pair; quoted via the Curve StableSwap invariant with
    /// amplification (Newton `get_D` / `get_y`).
    AstroportStable(AstroportStablePool),
}

#[derive(Debug, Clone)]
pub enum AnyPool {
    UniswapV2(UniswapV2Pool),
    UniswapV3(UniswapV3Pool),
    UniswapV4(UniswapV4Pool),
    Curve(CurvePool),
    Identity(IdentityPool),
    Aave(AavePool),
    Sky(SkyPool),
    VelodromeV1Volatile(VelodromeV1VolatilePool),
    VelodromeV1Stable(VelodromeV1StablePool),
    VelodromeV2Volatile(VelodromeV2VolatilePool),
    VelodromeV2Stable(VelodromeV2StablePool),
    VelodromeSlipstream(VelodromeSlipstreamPool),
    KlaySwap(KlaySwapPool),
    Balancer(BalancerPool),
    Liquidation(LiquidationPool),
    IziSwap(IziSwapPool),
    Maverick(MaverickPool),
    LiquidityBook(LiquidityBookPool),
    Fluid(FluidPool),
    PancakeInfinity(PancakeInfinityPool),
    Linear(LinearPool),
    Algebra(AlgebraPool),
    Metric(MetricPool),
    Cosmos(CosmosPool),
    /// Solana pool (Raydium / Orca / stake-pool LST). Tokens key on mint
    /// pubkeys (`TokenId::Solana`); quoted through the analytic/loop-solver
    /// like Cosmos pools, validated via simulateTransaction + Jupiter
    /// oracle. EVM-only dispatchers fail closed.
    Solana(SolanaPool),
}

impl AnyPool {
    pub fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        match self {
            Self::UniswapV2(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::UniswapV3(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::UniswapV4(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Curve(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Identity(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Aave(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Sky(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::VelodromeV1Volatile(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::VelodromeV1Stable(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::VelodromeV2Volatile(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::VelodromeV2Stable(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::VelodromeSlipstream(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::KlaySwap(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Balancer(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Liquidation(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::IziSwap(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Maverick(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::LiquidityBook(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Fluid(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::PancakeInfinity(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Algebra(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Metric(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Linear(p) => p.quote_swap(token_in, token_out, amount_in),
            // Cosmos pools have no EVM address; the Address-keyed quote path is
            // never used for them (quoting goes through the analytic). Fail closed.
            Self::Cosmos(_) => Err(ArlandaError::Internal(
                "quote_swap on a Cosmos pool — use the analytic GAMM path".into())),
            Self::Solana(_) => Err(ArlandaError::Internal(
                "quote_swap on a Solana pool — use the analytic path".into())),
        }
    }
    pub fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        match self {
            Self::UniswapV2(p) => p.supports_pair(token_in, token_out),
            Self::UniswapV3(p) => p.supports_pair(token_in, token_out),
            Self::UniswapV4(p) => p.supports_pair(token_in, token_out),
            Self::Curve(p) => p.supports_pair(token_in, token_out),
            Self::Identity(p) => p.supports_pair(token_in, token_out),
            Self::Aave(p) => p.supports_pair(token_in, token_out),
            Self::Sky(p) => p.supports_pair(token_in, token_out),
            Self::VelodromeV1Volatile(p) => p.supports_pair(token_in, token_out),
            Self::VelodromeV1Stable(p) => p.supports_pair(token_in, token_out),
            Self::VelodromeV2Volatile(p) => p.supports_pair(token_in, token_out),
            Self::VelodromeV2Stable(p) => p.supports_pair(token_in, token_out),
            Self::VelodromeSlipstream(p) => p.supports_pair(token_in, token_out),
            Self::KlaySwap(p) => p.supports_pair(token_in, token_out),
            Self::Balancer(p) => p.supports_pair(token_in, token_out),
            Self::Liquidation(p) => p.supports_pair(token_in, token_out),
            Self::IziSwap(p) => p.supports_pair(token_in, token_out),
            Self::Maverick(p) => p.supports_pair(token_in, token_out),
            Self::LiquidityBook(p) => p.supports_pair(token_in, token_out),
            Self::Fluid(p) => p.supports_pair(token_in, token_out),
            Self::PancakeInfinity(p) => p.supports_pair(token_in, token_out),
            Self::Algebra(p) => p.supports_pair(token_in, token_out),
            Self::Metric(p) => p.supports_pair(token_in, token_out),
            Self::Linear(p) => p.supports_pair(token_in, token_out),
            // No EVM address pair to match.
            Self::Cosmos(_) => false,
            Self::Solana(_) => false,
        }
    }
    pub fn metadata(&self) -> PoolMetadata {
        match self {
            Self::UniswapV2(p) => p.metadata(),
            Self::UniswapV3(p) => p.metadata(),
            Self::UniswapV4(p) => p.metadata(),
            Self::Curve(p) => p.metadata(),
            Self::Identity(p) => p.metadata(),
            Self::Aave(p) => p.metadata(),
            Self::Sky(p) => p.metadata(),
            Self::VelodromeV1Volatile(p) => p.metadata(),
            Self::VelodromeV1Stable(p) => p.metadata(),
            Self::VelodromeV2Volatile(p) => p.metadata(),
            Self::VelodromeV2Stable(p) => p.metadata(),
            Self::VelodromeSlipstream(p) => p.metadata(),
            Self::KlaySwap(p) => p.metadata(),
            Self::Balancer(p) => p.metadata(),
            Self::Liquidation(p) => p.metadata(),
            Self::IziSwap(p) => p.metadata(),
            Self::Maverick(p) => p.metadata(),
            Self::LiquidityBook(p) => p.metadata(),
            Self::Fluid(p) => p.metadata(),
            Self::PancakeInfinity(p) => p.metadata(),
            Self::Algebra(p) => p.metadata(),
            Self::Metric(p) => p.metadata(),
            Self::Linear(p) => p.metadata(),
            // Cosmos pools carry no EVM address. Synthesize an `Address`-shaped id
            // from the numeric pool id (the big-endian pool id in the low bytes)
            // and leave the EVM token addresses zeroed — Cosmos token identity
            // lives in `tokens()` (interned denoms), not `metadata().tokens`.
            Self::Cosmos(CosmosPool::OsmosisGamm(p)) => {
                let mut id = [0u8; 20];
                id[12..].copy_from_slice(&p.pool_id.to_be_bytes());
                let dec = |i: usize| p.assets.get(i).map(|a| a.exponent).unwrap_or(0);
                PoolMetadata {
                    id: Address::from(id),
                    dex_type: DexType::Balancer,
                    tokens: [Address::ZERO, Address::ZERO],
                    token0_decimals: dec(0),
                    token1_decimals: dec(1),
                    // swap fee bps → ppm (1 bp = 100 ppm).
                    fee_ppm: p.swap_fee_bps * 100,
                }
            }
            // Osmosis CL: synthesize an `Address`-shaped id from the numeric pool
            // id (same scheme as GAMM); real token identity lives in `tokens()`.
            Self::Cosmos(CosmosPool::OsmosisCl(p)) => {
                let mut id = [0u8; 20];
                id[12..].copy_from_slice(&p.pool_id.to_be_bytes());
                PoolMetadata {
                    id: Address::from(id),
                    dex_type: DexType::UniswapV3,
                    tokens: [Address::ZERO, Address::ZERO],
                    token0_decimals: p.decimals.0,
                    token1_decimals: p.decimals.1,
                    // swap fee bps → ppm (1 bp = 100 ppm).
                    fee_ppm: p.swap_fee_bps * 100,
                }
            }
            // Osmosis stableswap: synthesize an `Address`-shaped id from the
            // numeric pool id (same scheme as GAMM); real token identity lives
            // in `tokens()`.
            Self::Cosmos(CosmosPool::OsmosisStable(p)) => {
                let mut id = [0u8; 20];
                id[12..].copy_from_slice(&p.pool_id.to_be_bytes());
                let dec = |i: usize| p.assets.get(i).map(|a| a.exponent).unwrap_or(0);
                PoolMetadata {
                    id: Address::from(id),
                    dex_type: DexType::Curve,
                    tokens: [Address::ZERO, Address::ZERO],
                    token0_decimals: dec(0),
                    token1_decimals: dec(1),
                    // swap fee bps → ppm (1 bp = 100 ppm).
                    fee_ppm: p.swap_fee_bps * 100,
                }
            }
            // Astroport pairs carry no numeric pool id; synthesize an
            // `Address`-shaped id from the keccak of the contract string (low 20
            // bytes). Real token identity lives in `tokens()` (interned denoms /
            // CW20 addresses), not `metadata().tokens`.
            Self::Cosmos(CosmosPool::AstroportXyk(p)) => {
                let dec = |i: usize| p.assets.get(i).map(|a| a.exponent).unwrap_or(0);
                PoolMetadata {
                    id: astro_contract_id(&p.contract),
                    dex_type: DexType::UniswapV2,
                    tokens: [Address::ZERO, Address::ZERO],
                    token0_decimals: dec(0),
                    token1_decimals: dec(1),
                    // swap fee bps → ppm (1 bp = 100 ppm).
                    fee_ppm: p.fee_bps * 100,
                }
            }
            Self::Cosmos(CosmosPool::AstroportStable(p)) => {
                let dec = |i: usize| p.assets.get(i).map(|a| a.exponent).unwrap_or(0);
                PoolMetadata {
                    id: astro_contract_id(&p.contract),
                    dex_type: DexType::Curve,
                    tokens: [Address::ZERO, Address::ZERO],
                    token0_decimals: dec(0),
                    token1_decimals: dec(1),
                    // swap fee bps → ppm (1 bp = 100 ppm).
                    fee_ppm: p.fee_bps * 100,
                }
            }
            // Solana pools carry a 32-byte pubkey id; the Address-shaped
            // handle is its first 20 bytes (truncation collision across a
            // few thousand pools is negligible, and this stays allocation-
            // and hash-free in hot metadata() calls). Real identity lives
            // in `tokens()`.
            Self::Solana(p) => PoolMetadata {
                id: Address::from_slice(&p.id[..20]),
                dex_type: match p.venue {
                    SolanaVenue::RaydiumAmmV4 | SolanaVenue::RaydiumCpmm => DexType::Raydium,
                    SolanaVenue::RaydiumClmm => DexType::RaydiumClmm,
                    SolanaVenue::OrcaWhirlpool => DexType::OrcaWhirlpool,
                    SolanaVenue::StakePoolLst => DexType::SolanaLst,
                },
                tokens: [Address::ZERO, Address::ZERO],
                token0_decimals: p.decimals_a,
                token1_decimals: p.decimals_b,
                fee_ppm: p.fee_ppm,
            },
        }
    }
    pub fn pool_type(&self) -> PoolType {
        match self {
            Self::UniswapV2(p) => p.pool_type(),
            Self::UniswapV3(p) => p.pool_type(),
            Self::UniswapV4(p) => p.pool_type(),
            Self::Curve(p) => p.pool_type(),
            Self::Identity(p) => p.pool_type(),
            Self::Aave(p) => p.pool_type(),
            Self::Sky(p) => p.pool_type(),
            Self::VelodromeV1Volatile(p) => p.pool_type(),
            Self::VelodromeV1Stable(p) => p.pool_type(),
            Self::VelodromeV2Volatile(p) => p.pool_type(),
            Self::VelodromeV2Stable(p) => p.pool_type(),
            Self::VelodromeSlipstream(p) => p.pool_type(),
            Self::KlaySwap(p) => p.pool_type(),
            Self::Balancer(p) => p.pool_type(),
            Self::Liquidation(p) => p.pool_type(),
            Self::IziSwap(p) => p.pool_type(),
            Self::Maverick(p) => p.pool_type(),
            Self::LiquidityBook(p) => p.pool_type(),
            Self::Fluid(p) => p.pool_type(),
            Self::PancakeInfinity(p) => p.pool_type(),
            Self::Algebra(p) => p.pool_type(),
            Self::Metric(p) => p.pool_type(),
            Self::Linear(p) => p.pool_type(),
            // GAMM weighted-product pools are AMMs.
            Self::Cosmos(CosmosPool::OsmosisGamm(_)) => PoolType::AMM,
            // CL pools are AMMs.
            Self::Cosmos(CosmosPool::OsmosisCl(_)) => PoolType::AMM,
            // Stableswap pools are stable-swap curves.
            Self::Cosmos(CosmosPool::OsmosisStable(_)) => PoolType::StableSwap,
            // Astroport xyk is constant-product; stable is a stable-swap curve.
            Self::Cosmos(CosmosPool::AstroportXyk(_)) => PoolType::AMM,
            Self::Cosmos(CosmosPool::AstroportStable(_)) => PoolType::StableSwap,
            Self::Solana(p) => match p.curve {
                SolanaCurve::Linear { .. } => PoolType::Identity,
                _ => PoolType::AMM,
            },
        }
    }
    pub fn is_stale(&self) -> bool {
        match self {
            Self::UniswapV2(p) => p.is_stale(),
            Self::UniswapV3(p) => p.is_stale(),
            Self::UniswapV4(p) => p.is_stale(),
            Self::Curve(p) => p.is_stale(),
            Self::Identity(p) => p.is_stale(),
            Self::Aave(p) => p.is_stale(),
            Self::Sky(p) => p.is_stale(),
            Self::VelodromeV1Volatile(p) => p.is_stale(),
            Self::VelodromeV1Stable(p) => p.is_stale(),
            Self::VelodromeV2Volatile(p) => p.is_stale(),
            Self::VelodromeV2Stable(p) => p.is_stale(),
            Self::VelodromeSlipstream(p) => p.is_stale(),
            Self::KlaySwap(p) => p.is_stale(),
            Self::Balancer(p) => p.is_stale(),
            Self::Liquidation(p) => p.is_stale(),
            Self::IziSwap(p) => p.is_stale(),
            Self::Maverick(p) => p.is_stale(),
            Self::LiquidityBook(p) => p.is_stale(),
            Self::Fluid(p) => p.is_stale(),
            Self::PancakeInfinity(p) => p.is_stale(),
            Self::Algebra(p) => p.is_stale(),
            Self::Metric(p) => p.is_stale(),
            Self::Linear(p) => p.is_stale(),
            // Cosmos pools are refreshed wholesale by LCD discovery; never stale here.
            Self::Cosmos(CosmosPool::OsmosisGamm(_)) => false,
            Self::Cosmos(CosmosPool::OsmosisCl(_)) => false,
            Self::Cosmos(CosmosPool::OsmosisStable(_)) => false,
            Self::Cosmos(CosmosPool::AstroportXyk(_)) => false,
            Self::Cosmos(CosmosPool::AstroportStable(_)) => false,
            // Refreshed wholesale by Solana discovery; never stale here.
            Self::Solana(_) => false,
        }
    }
    pub fn reserves(&self) -> (U256, U256) {
        match self {
            Self::UniswapV2(p) => p.reserves(),
            Self::UniswapV3(p) => p.reserves(),
            Self::UniswapV4(p) => p.reserves(),
            Self::Curve(p) => p.reserves(),
            Self::Identity(p) => p.reserves(),
            Self::Aave(p) => p.reserves(),
            Self::Sky(p) => p.reserves(),
            Self::VelodromeV1Volatile(p) => p.reserves(),
            Self::VelodromeV1Stable(p) => p.reserves(),
            Self::VelodromeV2Volatile(p) => p.reserves(),
            Self::VelodromeV2Stable(p) => p.reserves(),
            Self::VelodromeSlipstream(p) => p.reserves(),
            Self::KlaySwap(p) => p.reserves(),
            Self::Balancer(p) => p.reserves(),
            Self::Liquidation(p) => p.reserves(),
            Self::IziSwap(p) => p.reserves(),
            Self::Maverick(p) => p.reserves(),
            Self::LiquidityBook(p) => p.reserves(),
            Self::Fluid(p) => p.reserves(),
            Self::PancakeInfinity(p) => p.reserves(),
            Self::Algebra(p) => p.reserves(),
            Self::Metric(p) => p.reserves(),
            Self::Linear(p) => p.reserves(),
            Self::Cosmos(CosmosPool::OsmosisGamm(p)) => {
                let r = |i: usize| p.assets.get(i).map(|a| U256::from(a.reserve)).unwrap_or(U256::ZERO);
                (r(0), r(1))
            }
            // V3-style virtual reserves (unscaled sqrtP): x = L/sqrtP, y = L·sqrtP.
            Self::Cosmos(CosmosPool::OsmosisCl(p)) => {
                if p.liquidity <= 0.0 || p.sqrt_price <= 0.0 {
                    return (U256::ZERO, U256::ZERO);
                }
                let x = (p.liquidity / p.sqrt_price).max(0.0);
                let y = (p.liquidity * p.sqrt_price).max(0.0);
                let to_u256 = |v: f64| if v.is_finite() { U256::from(v as u128) } else { U256::ZERO };
                (to_u256(x), to_u256(y))
            }
            // Raw stableswap reserves (per-asset; scaling factors are applied
            // inside the quote, not here).
            Self::Cosmos(CosmosPool::OsmosisStable(p)) => {
                let r = |i: usize| p.assets.get(i).map(|a| U256::from(a.reserve)).unwrap_or(U256::ZERO);
                (r(0), r(1))
            }
            // Raw Astroport reserves (per-asset base units).
            Self::Cosmos(CosmosPool::AstroportXyk(p)) => {
                let r = |i: usize| p.assets.get(i).map(|a| U256::from(a.reserve)).unwrap_or(U256::ZERO);
                (r(0), r(1))
            }
            Self::Cosmos(CosmosPool::AstroportStable(p)) => {
                let r = |i: usize| p.assets.get(i).map(|a| U256::from(a.reserve)).unwrap_or(U256::ZERO);
                (r(0), r(1))
            }
            // Virtual reserves (CP vault balances / CL L·√P form / linear
            // rate-encoding), floored to base units.
            Self::Solana(p) => {
                let (r_a, r_b) = p.virtual_reserves_f64();
                let to_u256 = |v: f64| {
                    if v.is_finite() && v > 0.0 { U256::from(v as u128) } else { U256::ZERO }
                };
                (to_u256(r_a), to_u256(r_b))
            }
        }
    }
    pub fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        match self {
            Self::UniswapV2(p) => p.compute_delta(p0, p1),
            Self::UniswapV3(p) => p.compute_delta(p0, p1),
            Self::UniswapV4(p) => p.compute_delta(p0, p1),
            Self::Curve(p) => p.compute_delta(p0, p1),
            Self::Identity(p) => p.compute_delta(p0, p1),
            Self::Aave(p) => p.compute_delta(p0, p1),
            Self::Sky(p) => p.compute_delta(p0, p1),
            Self::VelodromeV1Volatile(p) => p.compute_delta(p0, p1),
            Self::VelodromeV1Stable(p) => p.compute_delta(p0, p1),
            Self::VelodromeV2Volatile(p) => p.compute_delta(p0, p1),
            Self::VelodromeV2Stable(p) => p.compute_delta(p0, p1),
            Self::VelodromeSlipstream(p) => p.compute_delta(p0, p1),
            Self::KlaySwap(p) => p.compute_delta(p0, p1),
            Self::Balancer(p) => p.compute_delta(p0, p1),
            Self::Liquidation(p) => p.compute_delta(p0, p1),
            Self::IziSwap(p) => p.compute_delta(p0, p1),
            Self::Maverick(p) => p.compute_delta(p0, p1),
            Self::LiquidityBook(p) => p.compute_delta(p0, p1),
            Self::Fluid(p) => p.compute_delta(p0, p1),
            Self::PancakeInfinity(p) => p.compute_delta(p0, p1),
            Self::Algebra(p) => p.compute_delta(p0, p1),
            Self::Metric(p) => p.compute_delta(p0, p1),
            Self::Linear(p) => p.compute_delta(p0, p1),
            // GAMM legs are sized by the analytic (Task 8), not this price-delta
            // heuristic; return neutral so the Cosmos path is a no-op here.
            Self::Cosmos(CosmosPool::OsmosisGamm(_)) => (0.0, 0.0),
            // CL legs are sized by the analytic seed + numeric optimize; no-op here.
            Self::Cosmos(CosmosPool::OsmosisCl(_)) => (0.0, 0.0),
            // Stableswap legs are sized by the analytic seed + numeric optimize; no-op here.
            Self::Cosmos(CosmosPool::OsmosisStable(_)) => (0.0, 0.0),
            // Astroport legs are sized by the analytic (CP exact / Curve numeric); no-op here.
            Self::Cosmos(CosmosPool::AstroportXyk(_)) => (0.0, 0.0),
            Self::Cosmos(CosmosPool::AstroportStable(_)) => (0.0, 0.0),
            // Solana legs are sized by the analytic; no-op here.
            Self::Solana(_) => (0.0, 0.0),
        }
    }

    pub fn tokens(&self) -> Vec<TokenId> {
        match self {
            Self::UniswapV2(p) => p.tokens(),
            Self::UniswapV3(p) => p.tokens(),
            Self::UniswapV4(p) => p.tokens(),
            Self::Curve(p) => p.tokens(),
            Self::Identity(p) => p.tokens(),
            Self::Aave(p) => p.tokens(),
            Self::Sky(p) => p.tokens(),
            Self::VelodromeV1Volatile(p) => p.tokens(),
            Self::VelodromeV1Stable(p) => p.tokens(),
            Self::VelodromeV2Volatile(p) => p.tokens(),
            Self::VelodromeV2Stable(p) => p.tokens(),
            Self::VelodromeSlipstream(p) => p.tokens(),
            Self::KlaySwap(p) => p.tokens(),
            Self::Balancer(p) => p.tokens(),
            Self::Liquidation(p) => p.tokens(),
            Self::IziSwap(p) => p.tokens(),
            Self::Maverick(p) => p.tokens(),
            Self::LiquidityBook(p) => p.tokens(),
            Self::Fluid(p) => p.tokens(),
            Self::PancakeInfinity(p) => p.tokens(),
            Self::Algebra(p) => p.tokens(),
            Self::Metric(p) => p.tokens(),
            Self::Linear(p) => p.tokens(),
            // The real (interned Cosmos denom) token identities live on the GAMM assets.
            Self::Cosmos(CosmosPool::OsmosisGamm(p)) => p.assets.iter().map(|a| a.token).collect(),
            // CL pools carry token0/token1 directly as interned denoms.
            Self::Cosmos(CosmosPool::OsmosisCl(p)) => vec![p.token0, p.token1],
            // The real (interned Cosmos denom) token identities live on the stable assets.
            Self::Cosmos(CosmosPool::OsmosisStable(p)) => p.assets.iter().map(|a| a.token).collect(),
            // Astroport tokens are interned denoms / CW20 contract-address strings.
            Self::Cosmos(CosmosPool::AstroportXyk(p)) => p.assets.iter().map(|a| a.token).collect(),
            Self::Cosmos(CosmosPool::AstroportStable(p)) => p.assets.iter().map(|a| a.token).collect(),
            Self::Solana(p) => p.tokens().to_vec(),
        }
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        match self {
            Self::UniswapV2(p) => p.refresh(provider).await,
            Self::UniswapV3(p) => p.refresh(provider).await,
            Self::UniswapV4(p) => p.refresh(provider).await,
            Self::Curve(p) => p.refresh(provider).await,
            Self::Identity(p) => p.refresh(provider).await,
            Self::Aave(p) => p.refresh(provider).await,
            Self::Sky(p) => p.refresh(provider).await,
            Self::VelodromeV1Volatile(p) => p.refresh(provider).await,
            Self::VelodromeV1Stable(p) => p.refresh(provider).await,
            Self::VelodromeV2Volatile(p) => p.refresh(provider).await,
            Self::VelodromeV2Stable(p) => p.refresh(provider).await,
            Self::VelodromeSlipstream(p) => p.refresh(provider).await,
            Self::KlaySwap(p) => p.refresh(provider).await,
            Self::Balancer(p) => p.refresh(provider).await,
            Self::Liquidation(p) => p.refresh(provider).await,
            Self::IziSwap(p) => p.refresh(provider).await,
            Self::Maverick(p) => p.refresh(provider).await,
            Self::LiquidityBook(p) => p.refresh(provider).await,
            Self::Fluid(p) => p.refresh(provider).await,
            Self::PancakeInfinity(p) => p.refresh(provider).await,
            Self::Algebra(p) => p.refresh(provider).await,
            Self::Metric(p) => p.refresh(provider).await,
            Self::Linear(p) => p.refresh(provider).await,
            // No EVM provider refresh — Cosmos pools are refreshed wholesale by
            // LCD discovery, so this is a no-op.
            Self::Cosmos(CosmosPool::OsmosisGamm(_)) => Ok(()),
            Self::Cosmos(CosmosPool::OsmosisCl(_)) => Ok(()),
            Self::Cosmos(CosmosPool::OsmosisStable(_)) => Ok(()),
            Self::Cosmos(CosmosPool::AstroportXyk(_)) => Ok(()),
            Self::Cosmos(CosmosPool::AstroportStable(_)) => Ok(()),
            // No EVM provider refresh — Solana pools are refreshed wholesale
            // by discovery (API inventory + account reads).
            Self::Solana(_) => Ok(()),
        }
    }

    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        match self {
            Self::UniswapV2(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::UniswapV3(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::UniswapV4(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Curve(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Identity(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Aave(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Sky(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::VelodromeV1Volatile(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::VelodromeV1Stable(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::VelodromeV2Volatile(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::VelodromeV2Stable(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::VelodromeSlipstream(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::KlaySwap(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Balancer(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Liquidation(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::IziSwap(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Maverick(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::LiquidityBook(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Fluid(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::PancakeInfinity(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Algebra(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Metric(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Linear(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            // EVM-only path; never reached under a Cosmos chain. Fail closed.
            Self::Cosmos(_) => Err(ArlandaError::Internal(
                "eth_call_quote on a Cosmos pool — EVM-only path".into())),
            Self::Solana(_) => Err(ArlandaError::Internal(
                "eth_call_quote on a Solana pool — EVM-only path".into())),
        }
    }

    /// `(quoter_target, calldata)` for a single Multicall3-batchable exact-input
    /// quote, or `None` if this pool type isn't batch-quotable (caller falls back
    /// to the sequential `eth_call_quote`). Decode the raw result with
    /// [`decode_quote`](Self::decode_quote). Currently V3 + V4 (the venues whose
    /// quoters are simple `(target, calldata) → amountOut` calls).
    pub fn quote_call(&self, token_in: Address, token_out: Address, amount_in: U256) -> Option<(Address, Vec<u8>)> {
        match self {
            Self::UniswapV3(p) => Some(p.quote_call(token_in, token_out, amount_in)),
            Self::UniswapV4(p) => {
                let quoter = crate::constants::uniswap_v4_quoter(p.chain)?;
                Some((quoter, p.quote_calldata(token_in, amount_in)))
            }
            Self::IziSwap(p) => Some(p.quote_call(token_in, token_out, amount_in)),
            Self::Maverick(p) => Some(p.quote_call(token_in, token_out, amount_in)),
            Self::LiquidityBook(p) => Some(p.quote_call(token_in, token_out, amount_in)),
            Self::Fluid(p) => Some(p.quote_call(token_in, token_out, amount_in)),
            Self::PancakeInfinity(p) => Some(p.quote_call(token_in, token_out, amount_in)),
            Self::Algebra(p) => Some(p.quote_call(token_in, token_out, amount_in)),
            Self::Metric(p) => Some(p.quote_call(token_in, token_out, amount_in)),
            _ => None,
        }
    }

    /// Decode `amountOut` from a [`quote_call`](Self::quote_call) raw return.
    pub fn decode_quote(&self, bytes: &[u8]) -> Option<U256> {
        match self {
            Self::UniswapV3(_) => crate::pools::UniswapV3Pool::decode_quote_output(bytes),
            Self::UniswapV4(_) => crate::pools::UniswapV4Pool::decode_quote_output(bytes),
            Self::IziSwap(_) => crate::pools::IziSwapPool::decode_quote_output(bytes),
            Self::Maverick(_) => crate::pools::MaverickPool::decode_quote_output(bytes),
            Self::LiquidityBook(_) => crate::pools::LiquidityBookPool::decode_quote_output(bytes),
            Self::Fluid(_) => crate::pools::FluidPool::decode_quote_output(bytes),
            Self::PancakeInfinity(_) => crate::pools::PancakeInfinityPool::decode_quote_output(bytes),
            Self::Algebra(_) => crate::pools::AlgebraPool::decode_quote_output(bytes),
            Self::Metric(_) => crate::pools::MetricPool::decode_quote_output(bytes),
            _ => None,
        }
    }

    pub async fn balance_of<P: Provider>(&self, provider: &P, token: Address) -> Result<U256, ArlandaError> {
        match self {
            Self::UniswapV2(p) => p.balance_of(provider, token).await,
            Self::UniswapV3(p) => p.balance_of(provider, token).await,
            Self::UniswapV4(p) => p.balance_of(provider, token).await,
            Self::Curve(p) => p.balance_of(provider, token).await,
            Self::Identity(p) => p.balance_of(provider, token).await,
            Self::Aave(p) => p.balance_of(provider, token).await,
            Self::Sky(p) => p.balance_of(provider, token).await,
            Self::VelodromeV1Volatile(p) => p.balance_of(provider, token).await,
            Self::VelodromeV1Stable(p) => p.balance_of(provider, token).await,
            Self::VelodromeV2Volatile(p) => p.balance_of(provider, token).await,
            Self::VelodromeV2Stable(p) => p.balance_of(provider, token).await,
            Self::VelodromeSlipstream(p) => p.balance_of(provider, token).await,
            Self::KlaySwap(p) => p.balance_of(provider, token).await,
            Self::Balancer(p) => p.balance_of(provider, token).await,
            Self::Liquidation(p) => p.balance_of(provider, token).await,
            Self::IziSwap(p) => p.balance_of(provider, token).await,
            Self::Maverick(p) => p.balance_of(provider, token).await,
            Self::LiquidityBook(p) => p.balance_of(provider, token).await,
            Self::Fluid(p) => p.balance_of(provider, token).await,
            Self::PancakeInfinity(p) => p.balance_of(provider, token).await,
            Self::Algebra(p) => p.balance_of(provider, token).await,
            Self::Metric(p) => p.balance_of(provider, token).await,
            Self::Linear(p) => p.balance_of(provider, token).await,
            // EVM-only ERC20 balance read; never reached under a Cosmos chain.
            Self::Cosmos(_) => Err(ArlandaError::Internal(
                "balance_of on a Cosmos pool — EVM-only path".into())),
            Self::Solana(_) => Err(ArlandaError::Internal(
                "balance_of on a Solana pool — EVM-only path".into())),
        }
    }

    /// Per-direction input caps `(cap_0→1, cap_1→0)` in input-token base
    /// units for capped linear legs (`Linear`, `Liquidation`); `None` for
    /// ordinary AMM pools (liquidity is in the curve). A zero cap suppresses
    /// that directed topology edge while keeping the reverse alive.
    pub fn edge_caps(&self) -> Option<(U256, U256)> {
        match self {
            Self::Linear(p) => Some((p.cap_in[0], p.cap_in[1])),
            Self::Liquidation(p) => Some((p.max_debt_to_cover, U256::ZERO)),
            // Stake-pool LST leg: mint capped, redeem suppressed (0).
            Self::Solana(p) => p.edge_caps().map(|(a, b)| (U256::from(a), U256::from(b))),
            _ => None,
        }
    }

    /// Per-direction atomicity `(0→1, 1→0)`: whether the leg settles inside
    /// one transaction. AMM swaps and most mint/redeem legs do; cooldown
    /// redeems (sUSDe) and off-chain mints (cbETH) do not.
    pub fn edge_atomic(&self) -> (bool, bool) {
        match self {
            Self::Linear(p) => (p.atomic[0], p.atomic[1]),
            Self::Liquidation(_) => (true, false),
            Self::Solana(p) => p.edge_atomic(),
            _ => (true, true),
        }
    }

    /// If this pool is a capped linear leg for `token_in → token_out`,
    /// returns `(rate, cap)` with rate = out_base per in_base and cap = max
    /// input in in_base units (`None` = uncapped). The Möbius form is
    /// `(p, q, r) = (rate, 0, 1)` up to the cap. `None` for AMM pools and
    /// for dead directions (liquidation reverse).
    pub fn linear_leg(&self, token_in: Address, token_out: Address) -> Option<(f64, Option<f64>)> {
        match self {
            Self::Linear(p) => p.leg_f64(token_in, token_out),
            Self::Identity(p) => {
                // 1:1 base-unit leg capped by the venue's output balance.
                if token_in == p.tokens[0] && token_out == p.tokens[1] {
                    Some((1.0, Some(u256_to_f64(p.balance1))))
                } else if token_in == p.tokens[1] && token_out == p.tokens[0] {
                    Some((1.0, Some(u256_to_f64(p.balance0))))
                } else {
                    None
                }
            }
            Self::Liquidation(p) => {
                if token_in == p.tokens[0] && token_out == p.tokens[1] {
                    let rate = u256_to_f64(p.rate_e18) / 1e18;
                    if rate.is_finite() && rate > 0.0 {
                        return Some((rate, Some(u256_to_f64(p.max_debt_to_cover))));
                    }
                }
                None
            }
            _ => None,
        }
    }
}
