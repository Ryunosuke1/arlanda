//! Persistent-cache topology snapshot (de)serialization.
use crate::pool::AnyPool;
use super::Chain;

#[cfg(feature = "persistent-cache")]
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct TopologySnapshot {
    pub(super) version: u32,
    pub(super) chain: Chain,
    pub(super) profit_token: String,
    pub(super) discovery_targets: usize,
    pub(super) block: u64,
    pub(super) pools: Vec<(String, serde_json::Value)>,
}

#[cfg(feature = "persistent-cache")]
pub(super) fn pool_to_tagged(pool: &AnyPool) -> Option<(String, serde_json::Value)> {
    macro_rules! tag {
        ($name:literal, $p:expr) => {
            match serde_json::to_value($p) {
                Ok(v) => Some(($name.to_string(), v)),
                Err(e) => {
                    tracing::warn!("persistent cache: pool serialize failed tag={} err={e}", $name);
                    None
                }
            }
        };
    }
    match pool {
        AnyPool::UniswapV2(p) => tag!("uniswap_v2", p),
        AnyPool::UniswapV3(p) => tag!("uniswap_v3", p),
        AnyPool::UniswapV4(p) => tag!("uniswap_v4", p),
        AnyPool::Curve(p) => tag!("curve", p),
        AnyPool::Identity(p) => tag!("identity", p),
        AnyPool::Aave(p) => tag!("aave", p),
        AnyPool::Sky(p) => tag!("sky", p),
        AnyPool::VelodromeV1Volatile(p) => tag!("velodrome_v1_volatile", p),
        AnyPool::VelodromeV1Stable(p) => tag!("velodrome_v1_stable", p),
        AnyPool::VelodromeV2Volatile(p) => tag!("velodrome_v2_volatile", p),
        AnyPool::VelodromeV2Stable(p) => tag!("velodrome_v2_stable", p),
        AnyPool::VelodromeSlipstream(p) => tag!("velodrome_slipstream", p),
        AnyPool::KlaySwap(p) => tag!("klayswap", p),
        AnyPool::Balancer(p) => tag!("balancer", p),
        AnyPool::Liquidation(p) => tag!("liquidation", p),
        AnyPool::IziSwap(p) => tag!("iziswap", p),
        AnyPool::Maverick(p) => tag!("maverick", p),
        AnyPool::LiquidityBook(p) => tag!("liquidity_book", p),
        AnyPool::Fluid(p) => tag!("fluid", p),
        AnyPool::PancakeInfinity(p) => tag!("pancake_infinity", p),
        AnyPool::Linear(p) => tag!("linear", p),
        AnyPool::Algebra(p) => tag!("algebra", p),
        AnyPool::Metric(p) => tag!("metric", p),
        AnyPool::Cosmos(_) => None,
    }
}

#[cfg(feature = "persistent-cache")]
pub(super) fn pool_from_tagged(tag: &str, v: serde_json::Value) -> Option<AnyPool> {
    use crate::pools::*;
    macro_rules! untag {
        ($t:ty, $variant:expr) => {
            serde_json::from_value::<$t>(v).ok().map($variant)
        };
    }
    match tag {
        "uniswap_v2" => untag!(UniswapV2Pool, AnyPool::UniswapV2),
        "uniswap_v3" => untag!(UniswapV3Pool, AnyPool::UniswapV3),
        "uniswap_v4" => untag!(UniswapV4Pool, AnyPool::UniswapV4),
        "curve" => untag!(CurvePool, AnyPool::Curve),
        "identity" => untag!(IdentityPool, AnyPool::Identity),
        "aave" => untag!(AavePool, AnyPool::Aave),
        "sky" => untag!(SkyPool, AnyPool::Sky),
        "velodrome_v1_volatile" => untag!(VelodromeV1VolatilePool, AnyPool::VelodromeV1Volatile),
        "velodrome_v1_stable" => untag!(VelodromeV1StablePool, AnyPool::VelodromeV1Stable),
        "velodrome_v2_volatile" => untag!(VelodromeV2VolatilePool, AnyPool::VelodromeV2Volatile),
        "velodrome_v2_stable" => untag!(VelodromeV2StablePool, AnyPool::VelodromeV2Stable),
        "velodrome_slipstream" => untag!(VelodromeSlipstreamPool, AnyPool::VelodromeSlipstream),
        "klayswap" => untag!(KlaySwapPool, AnyPool::KlaySwap),
        "balancer" => untag!(BalancerPool, AnyPool::Balancer),
        "liquidation" => untag!(LiquidationPool, AnyPool::Liquidation),
        "iziswap" => untag!(IziSwapPool, AnyPool::IziSwap),
        "maverick" => untag!(MaverickPool, AnyPool::Maverick),
        "liquidity_book" => untag!(LiquidityBookPool, AnyPool::LiquidityBook),
        "fluid" => untag!(FluidPool, AnyPool::Fluid),
        "pancake_infinity" => untag!(PancakeInfinityPool, AnyPool::PancakeInfinity),
        "linear" => untag!(LinearPool, AnyPool::Linear),
        "algebra" => untag!(AlgebraPool, AnyPool::Algebra),
        "metric" => untag!(MetricPool, AnyPool::Metric),
        _ => None,
    }
}
