use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use crate::errors::ArlandaError;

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
    Curve,
    Identity,
    Aave,
    Sky,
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
    pub fee_bps: u32,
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
    fn tokens(&self) -> &[Address];
}

use crate::pools::{UniswapV2Pool, UniswapV3Pool, CurvePool, IdentityPool, AavePool, SkyPool};

#[derive(Debug, Clone)]
pub enum AnyPool {
    UniswapV2(UniswapV2Pool),
    UniswapV3(UniswapV3Pool),
    Curve(CurvePool),
    Identity(IdentityPool),
    Aave(AavePool),
    Sky(SkyPool),
}

impl AnyPool {
    pub fn quote_swap(&self, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        match self {
            Self::UniswapV2(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::UniswapV3(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Curve(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Identity(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Aave(p) => p.quote_swap(token_in, token_out, amount_in),
            Self::Sky(p) => p.quote_swap(token_in, token_out, amount_in),
        }
    }
    pub fn supports_pair(&self, token_in: Address, token_out: Address) -> bool {
        match self {
            Self::UniswapV2(p) => p.supports_pair(token_in, token_out),
            Self::UniswapV3(p) => p.supports_pair(token_in, token_out),
            Self::Curve(p) => p.supports_pair(token_in, token_out),
            Self::Identity(p) => p.supports_pair(token_in, token_out),
            Self::Aave(p) => p.supports_pair(token_in, token_out),
            Self::Sky(p) => p.supports_pair(token_in, token_out),
        }
    }
    pub fn metadata(&self) -> PoolMetadata {
        match self {
            Self::UniswapV2(p) => p.metadata(),
            Self::UniswapV3(p) => p.metadata(),
            Self::Curve(p) => p.metadata(),
            Self::Identity(p) => p.metadata(),
            Self::Aave(p) => p.metadata(),
            Self::Sky(p) => p.metadata(),
        }
    }
    pub fn pool_type(&self) -> PoolType {
        match self {
            Self::UniswapV2(p) => p.pool_type(),
            Self::UniswapV3(p) => p.pool_type(),
            Self::Curve(p) => p.pool_type(),
            Self::Identity(p) => p.pool_type(),
            Self::Aave(p) => p.pool_type(),
            Self::Sky(p) => p.pool_type(),
        }
    }
    pub fn is_stale(&self) -> bool {
        match self {
            Self::UniswapV2(p) => p.is_stale(),
            Self::UniswapV3(p) => p.is_stale(),
            Self::Curve(p) => p.is_stale(),
            Self::Identity(p) => p.is_stale(),
            Self::Aave(p) => p.is_stale(),
            Self::Sky(p) => p.is_stale(),
        }
    }
    pub fn reserves(&self) -> (U256, U256) {
        match self {
            Self::UniswapV2(p) => p.reserves(),
            Self::UniswapV3(p) => p.reserves(),
            Self::Curve(p) => p.reserves(),
            Self::Identity(p) => p.reserves(),
            Self::Aave(p) => p.reserves(),
            Self::Sky(p) => p.reserves(),
        }
    }
    pub fn compute_delta(&self, p0: f64, p1: f64) -> (f64, f64) {
        match self {
            Self::UniswapV2(p) => p.compute_delta(p0, p1),
            Self::UniswapV3(p) => p.compute_delta(p0, p1),
            Self::Curve(p) => p.compute_delta(p0, p1),
            Self::Identity(p) => p.compute_delta(p0, p1),
            Self::Aave(p) => p.compute_delta(p0, p1),
            Self::Sky(p) => p.compute_delta(p0, p1),
        }
    }

    pub fn tokens(&self) -> &[Address] {
        match self {
            Self::UniswapV2(p) => p.tokens(),
            Self::UniswapV3(p) => p.tokens(),
            Self::Curve(p) => p.tokens(),
            Self::Identity(p) => p.tokens(),
            Self::Aave(p) => p.tokens(),
            Self::Sky(p) => p.tokens(),
        }
    }

    pub async fn refresh<P: Provider>(&mut self, provider: &P) -> Result<(), ArlandaError> {
        match self {
            Self::UniswapV2(p) => p.refresh(provider).await,
            Self::UniswapV3(p) => p.refresh(provider).await,
            Self::Curve(p) => p.refresh(provider).await,
            Self::Identity(p) => p.refresh(provider).await,
            Self::Aave(p) => p.refresh(provider).await,
            Self::Sky(p) => p.refresh(provider).await,
        }
    }

    pub async fn eth_call_quote<P: Provider>(&self, provider: &P, token_in: Address, token_out: Address, amount_in: U256) -> Result<QuoteResponse, ArlandaError> {
        match self {
            Self::UniswapV2(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::UniswapV3(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Curve(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Identity(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Aave(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
            Self::Sky(p) => p.eth_call_quote(provider, token_in, token_out, amount_in).await,
        }
    }

    pub async fn balance_of<P: Provider>(&self, provider: &P, token: Address) -> Result<U256, ArlandaError> {
        match self {
            Self::UniswapV2(p) => p.balance_of(provider, token).await,
            Self::UniswapV3(p) => p.balance_of(provider, token).await,
            Self::Curve(p) => p.balance_of(provider, token).await,
            Self::Identity(p) => p.balance_of(provider, token).await,
            Self::Aave(p) => p.balance_of(provider, token).await,
            Self::Sky(p) => p.balance_of(provider, token).await,
        }
    }
}
