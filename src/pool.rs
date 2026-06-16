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

pub type PoolId = Address;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    IziSwapPool, MaverickPool
};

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
        }
    }
}
