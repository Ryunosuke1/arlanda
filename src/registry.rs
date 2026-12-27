//! Config-driven DEX registry, expressed as Rust constants.
//!
//! The key observation is that most minor-chain DEXes are *forks* of a small set
//! of math families (Uniswap V2/V3/V4, Solidly/Velodrome, Curve). The Rust math
//! lives once per family; each on-chain *instance* (SushiSwap, PancakeSwap,
//! Aerodrome, …) is just a [`DexEntry`] — its family, subgraph id, and the
//! addresses that differ per deployment (e.g. the V3 QuoterV2).
//!
//! The registry data lives in [`crate::constants`] as `&'static [DexEntry]`
//! arrays per [`ChainConfig`](crate::constants::ChainConfig), so onboarding a
//! fork is a one-row constant edit (compile-time checked, no runtime parsing).
//! [`build_discoveries`] turns a chain's entries into discovery drivers.

use alloy::primitives::Address;

use crate::engine::Chain;
use crate::discovery::AnyDiscovery;
use crate::discovery::uniswap_v2::UniswapV2Discovery;
use crate::discovery::uniswap_v3::UniswapV3Discovery;
use crate::discovery::uniswap_v4::UniswapV4Discovery;
use crate::discovery::curve::CurveDiscovery;
use crate::discovery::velodrome_v2_messari::VelodromeV2MessariDiscovery;
use crate::discovery::velodrome_slipstream::VelodromeSlipstreamDiscovery;
use crate::discovery::onchain_v2::UniswapV2FactoryDiscovery;
use crate::discovery::onchain_v3::UniswapV3FactoryDiscovery;
use crate::discovery::onchain_v4::UniswapV4OnchainDiscovery;
use crate::discovery::klayswap::KlaySwapDiscovery;
use crate::discovery::onchain_solidly::SolidlySwapFactoryDiscovery;
use crate::discovery::syncswap::SyncSwapDiscovery;
use crate::discovery::izumi::IzumiDiscovery;
use crate::discovery::maverick::MaverickDiscovery;
use crate::discovery::liquidity_book::LiquidityBookDiscovery;
use crate::discovery::sky::SkyDiscovery;
use crate::discovery::balancer::BalancerDiscovery;
use crate::discovery::messari_v3::MessariV3Discovery;
use crate::discovery::geckoterminal_v3::GeckoTerminalV3Discovery;
use crate::discovery::geckoterminal_v4::GeckoTerminalV4Discovery;
use crate::discovery::curve_factory::{CurveStableNgFactoryDiscovery, CurveTricryptoNgFactoryDiscovery, CurveTwocryptoNgFactoryDiscovery};
use crate::discovery::fluid::FluidDiscovery;
use crate::discovery::pancake_infinity::PancakeInfinityDiscovery;
use crate::discovery::onchain_slipstream::SlipstreamOnchainDiscovery;
use crate::discovery::algebra::AlgebraDiscovery;
use crate::discovery::metric::MetricDiscovery;
use crate::pools::AlgebraVariant;

/// The swap-math family a DEX belongs to. This is the only thing that needs a
/// Rust implementation; every fork of a family is expressed purely as a
/// [`DexEntry`] constant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DexFamily {
    /// Constant-product x*y=k (Uniswap V2 and all its forks).
    UniswapV2,
    /// Concentrated liquidity (Uniswap V3 and forks, e.g. PancakeSwap V3).
    UniswapV3,
    /// Uniswap-V3-fork served by a Messari-schema subgraph (e.g. SushiSwap V3)
    /// instead of a Uniswap-schema one. Same on-chain pool/quoter as UniswapV3.
    UniswapV3Messari,
    /// Uniswap V4 singleton PoolManager + hooks.
    UniswapV4,
    /// Solidly/Velodrome V2 stable+volatile pools (Messari-standardized schema).
    /// Covers Aerodrome, Velodrome V2, Thena, Ramses, …
    SolidlyV2,
    /// Velodrome/Aerodrome Slipstream concentrated liquidity (V3-style schema).
    Slipstream,
    /// Aero Slipstream CLFactory `allPools` enumeration (no quoter/event scan).
    SlipstreamEnum,
    /// Curve StableSwap pools.
    Curve,
    /// Curve Tricrypto-NG (CryptoSwap) pools — on-chain factory enumeration.
    CurveCrypto,
    /// Curve Twocrypto-NG (2-coin CryptoSwap) pools — on-chain factory enumeration.
    CurveTwocrypto,
    /// KLAYswap (Ozys) — custom constant-product AMM on Kaia, factory-enumerated.
    KlaySwap,
    /// SyncSwap (ZKsync's largest DEX) — vault-based, non-standard pool ABI.
    /// Enumerated from its PoolMaster (`factory` carries the master address);
    /// classic pools become UniswapV2 (xy=k), stable pools VelodromeV2Stable.
    SyncSwap,
    /// iZiSwap (iZUMi) — a Discretized-Liquidity AMM on ZKsync. Subgraph-discovered
    /// (`subgraph_id` carries the full GraphQL URL); quoted via the iZiSwap Quoter
    /// (`quoter`) at validation time, V3-style virtual reserves for cycle-finding.
    Izumi,
    /// Maverick V2 — a bin AMM on ZKsync. On-chain factory enumeration (`factory`);
    /// quoted via MaverickV2Quoter (`quoter`), CP approximation for cycle-finding.
    Maverick,
    /// Sky Protocol + Spark fixed-rate legs (PSM 1:1, ERC-4626 savings vaults).
    /// Synthetic — discovered from the chain config's token addresses, no
    /// subgraph or factory. Superseded by `Linear` (same discovery, emitting
    /// generalized linear legs); kept for config compatibility.
    Sky,
    /// Linear mint/redeem legs (ERC-4626 / PSM / LST-LRT wrap / Aave aToken).
    /// Synthetic + on-chain enumeration (Aave reserves), no subgraph.
    Linear,
    /// Uniswap-V3-fork discovered by GeckoTerminal pool enumeration with
    /// on-chain `factory()` verification. `subgraph_id` carries the
    /// "network/dex" GeckoTerminal slugs, `factory` the expected factory.
    /// For chains whose subgraphs have no allocations and whose
    /// `eth_getLogs` range cap makes a PoolCreated scan impractical (Monad).
    UniswapV3GeckoTerminal,
    /// Uniswap V4 discovered by GeckoTerminal pool enumeration with
    /// PoolId-hash verification of the reconstructed PoolKey.
    /// `subgraph_id` carries the "network/dex" GeckoTerminal slugs,
    /// `factory` the PoolManager singleton. For chains whose
    /// `eth_getLogs` range cap makes an `Initialize` scan impractical
    /// (Monad: 100 blocks over a ~100M-block history).
    UniswapV4GeckoTerminal,
    /// Balancer V2 weighted pools, discovered via the Vault's `PoolRegistered`
    /// event scan; `factory` carries the Vault address, `from_block` its deploy.
    Balancer,
    /// Liquidity Book bin AMM (Trader Joe V2.1/V2.2, Merchant Moe).
    /// Factory index enumeration (`getLBPairAtIndex`) + reserves value
    /// filter; exact quote via the pair's `getSwapOut`, LBQuoter in `quoter`.
    LiquidityBook,
    /// Fluid DEX T1 (smart collateral/debt); `factory` carries the
    /// DexReservesResolver (pool list + reserves + estimateSwapIn quotes).
    Fluid,
    /// PancakeSwap Infinity CLAMM; `factory` carries the CLPoolManager
    /// singleton (Initialize scan from `from_block`), `quoter` the CLQuoter.
    PancakeInfinity,
    /// Algebra CL (QuickSwap V3 / Camelot V3 / THENA Fusion / KittenSwap /
    /// nest) — GeckoTerminal enumeration + on-chain factory verification;
    /// `subgraph_id` carries the "network/dex" GT slugs, `factory` the
    /// expected factory, `quoter`/`router` the venue periphery, and
    /// `algebra_variant`/`algebra_deployer` the ABI generation. NOT a V3
    /// fork at the ABI level (no fee-tier pool key, globalState instead
    /// of slot0, dynamic/directional fee — see pools::algebra).
    Algebra,
    /// Metric propAMM (oracle-guided bin AMM) — metadata-API healthy-pool
    /// discovery where the public API serves the chain (`subgraph_id`
    /// carries the numeric chain id), factory `idxToPool` enumeration
    /// elsewhere (`subgraph_id` empty); on-chain verification either way.
    /// `factory`/`quoter`/`router` are the SDK v1 deployment (identical
    /// CREATE2/CREATE3 addresses on every chain).
    Metric,
}

/// One DEX deployment on a chain. `const`-constructible so it can live in a
/// `&'static [DexEntry]` in [`crate::constants`].
#[derive(Debug, Clone, Copy)]
pub struct DexEntry {
    /// Human label for logging (e.g. "pancakeswap_v3"). Not load-bearing.
    pub name: &'static str,
    pub family: DexFamily,
    /// The Graph (decentralized gateway) subgraph id used for pool discovery.
    /// The full URL is built at runtime with the API key. Empty string = no
    /// default; the entry is only active when `env_override` supplies a URL.
    pub subgraph_id: &'static str,
    /// QuoterV2 address for `uniswap_v3` forks where it differs from mainnet.
    /// Ignored by non-V3 families.
    pub quoter: Option<Address>,
    /// Swap router, when the executor needs a fork-specific target. Optional;
    /// reserved for the execution layer.
    pub router: Option<Address>,
    /// Environment variable that, when set and non-empty, overrides the subgraph
    /// URL for this entry (operator knob). `None` = no override.
    pub env_override: Option<&'static str>,
    /// Factory address for **on-chain enumeration** discovery (used when the DEX
    /// has no usable subgraph). When `Some`, the entry is discovered on-chain
    /// (V2: `allPairs`; V3: `PoolCreated` scan; V4: the PoolManager singleton's
    /// `Initialize` scan) and `subgraph_id`/`env_override` are ignored.
    pub factory: Option<Address>,
    /// For on-chain V3/V4 enumeration: the factory's deploy block / the
    /// PoolManager's first-`Initialize` block, where the event scan starts.
    /// Ignored for V2 and subgraph entries.
    pub from_block: u64,
    /// Ramses V3 semantics for on-chain V3 discovery: the fork's QuoterV2
    /// keys pools by tickSpacing (not fee) and the pool fee is dynamic.
    /// Ignored by non-V3 families.
    pub quote_by_tick_spacing: bool,
    /// Max blocks per `eth_getLogs` request for on-chain V3/V4 scans.
    /// Default 10_000; raise only where every default endpoint accepts a
    /// wider range (Sonic publicnode: 50_000) to cut window count on
    /// high-block-height chains.
    pub block_page: u64,
    /// Solidly Route shape for execution: true = Velodrome/Aerodrome
    /// `{from,to,stable,factory}`, false = original Solidly/Ramses
    /// `{from,to,stable}`. Ignored by non-Solidly families.
    pub solidly_route_factory: bool,
    /// Algebra ABI generation (`globalState` shape / quoter form).
    /// Ignored by non-Algebra families.
    pub algebra_variant: Option<AlgebraVariant>,
    /// Algebra deployer param carried by quoter/router calls, when the
    /// venue's periphery requires it (`Some(Address::ZERO)` on
    /// KittenSwap). Ignored by non-Algebra families.
    pub algebra_deployer: Option<Address>,
}

impl DexEntry {
    /// Convenience constructor for the common case (no router, no env override).
    pub const fn new(
        name: &'static str,
        family: DexFamily,
        subgraph_id: &'static str,
        quoter: Option<Address>,
    ) -> Self {
        Self { name, family, subgraph_id, quoter, router: None, env_override: None, factory: None, from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None }
    }

    /// Like [`new`](Self::new) but with an env var that overrides the subgraph URL.
    pub const fn with_env(
        name: &'static str,
        family: DexFamily,
        subgraph_id: &'static str,
        quoter: Option<Address>,
        env_override: &'static str,
    ) -> Self {
        Self { name, family, subgraph_id, quoter, router: None, env_override: Some(env_override), factory: None, from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None }
    }

    /// On-chain V2-fork enumeration from a factory (no subgraph needed).
    pub const fn onchain_v2(name: &'static str, factory: Address) -> Self {
        Self {
            name, family: DexFamily::UniswapV2, subgraph_id: "", quoter: None,
            router: None, env_override: None, factory: Some(factory), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// On-chain V3-fork discovery via `PoolCreated` scan from `from_block`,
    /// attaching `quoter` (the fork's QuoterV2) to every pool.
    pub const fn onchain_v3(name: &'static str, factory: Address, quoter: Address, from_block: u64) -> Self {
        Self {
            name, family: DexFamily::UniswapV3, subgraph_id: "", quoter: Some(quoter),
            router: None, env_override: None, factory: Some(factory), from_block, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// On-chain V3-fork discovery whose QuoterV2 is UNVERIFIED — `env` names an
    /// env var (e.g. `ARC_V3_QUOTER`) that supplies/overrides the quoter address
    /// at runtime. `quoter` is an optional baked default (`None` = the V3 leg is
    /// skipped until the env is set). Discovery (PoolCreated scan) runs regardless
    /// of the quoter; only the exact-quote validation needs it.
    pub const fn onchain_v3_env(
        name: &'static str,
        factory: Address,
        quoter: Option<Address>,
        from_block: u64,
        env: &'static str,
    ) -> Self {
        Self {
            name, family: DexFamily::UniswapV3, subgraph_id: "", quoter,
            router: None, env_override: Some(env), factory: Some(factory), from_block, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// GeckoTerminal-enumerated V3-fork discovery. `slug` is
    /// "network/dex" (e.g. "monad/uniswap-v3-monad"); candidates are
    /// verified on-chain against `factory`. `quoter` may be `None` while
    /// unverified — the entry is then skipped (validation needs a quoter)
    /// until one is wired.
    pub const fn geckoterminal_v3(
        name: &'static str,
        slug: &'static str,
        factory: Address,
        quoter: Option<Address>,
    ) -> Self {
        Self {
            name, family: DexFamily::UniswapV3GeckoTerminal, subgraph_id: slug, quoter,
            router: None, env_override: None, factory: Some(factory), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// GeckoTerminal-enumerated V4 discovery. `slug` is "network/dex"
    /// (e.g. "monad/uniswap-v4-monad"); candidates are admitted only when
    /// a reconstructed PoolKey hashes to the enumerated PoolId.
    /// `pool_manager` is carried in `factory` (identity/logging; the
    /// engine refresh reads it via extsload).
    pub const fn geckoterminal_v4(name: &'static str, slug: &'static str, pool_manager: Address) -> Self {
        Self {
            name, family: DexFamily::UniswapV4GeckoTerminal, subgraph_id: slug, quoter: None,
            router: None, env_override: None, factory: Some(pool_manager), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// Algebra CL discovery via GeckoTerminal enumeration + on-chain
    /// factory verification. `slug` is "network/dex" (e.g.
    /// "polygon_pos/quickswap_v3"). `quoter` may be `None` while the
    /// venue periphery is unverified (THENA Fusion) — the entry is then
    /// skipped until a quoter/router pair is wired, same policy as
    /// `geckoterminal_v3`. Attach the SwapRouter via `with_router`
    /// (required: execution must hit this venue's router).
    pub const fn algebra_gt(
        name: &'static str,
        slug: &'static str,
        factory: Address,
        quoter: Option<Address>,
        variant: AlgebraVariant,
        deployer: Option<Address>,
    ) -> Self {
        Self {
            name, family: DexFamily::Algebra, subgraph_id: slug, quoter,
            router: None, env_override: None, factory: Some(factory), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: Some(variant), algebra_deployer: deployer,
        }
    }

    /// On-chain V4 discovery via the PoolManager `Initialize` scan from
    /// `from_block` (the manager's first-Initialize block). `pool_manager` is
    /// carried in `factory` (the singleton event emitter). For chains whose V4
    /// subgraph is unusable; chains with a healthy subgraph keep the
    /// `with_env(.., DexFamily::UniswapV4, ..)` subgraph entry instead. The V4
    /// Quoter/StateView are resolved per-chain from `constants` at
    /// validation/refresh time, so no quoter is carried here.
    pub const fn onchain_v4(name: &'static str, pool_manager: Address, from_block: u64) -> Self {
        Self {
            name, family: DexFamily::UniswapV4, subgraph_id: "", quoter: None,
            router: None, env_override: None, factory: Some(pool_manager), from_block, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// On-chain Slipstream CLFactory discovery via `CLPoolCreated` scan
    /// (Velodrome/Aerodrome superchain deployments without a usable
    /// subgraph). Pools quote through the fork's int24-tickSpacing Quoter
    /// with dynamic-fee refresh; bounded scans use `CL_FROM_BLOCK`.
    pub const fn onchain_slipstream(name: &'static str, factory: Address, quoter: Address, from_block: u64) -> Self {
        Self {
            name, family: DexFamily::Slipstream, subgraph_id: "", quoter: Some(quoter),
            router: None, env_override: None, factory: Some(factory), from_block, quote_by_tick_spacing: true, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// KLAYswap factory enumeration (custom AMM; on-chain `estimatePos` quotes).
    pub const fn klayswap(name: &'static str, factory: Address) -> Self {
        Self {
            name, family: DexFamily::KlaySwap, subgraph_id: "", quoter: None,
            router: None, env_override: None, factory: Some(factory), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// On-chain Solidly/Velodrome-fork factory enumeration (Equilibre on Kava;
    /// no usable subgraph). Volatile + stable pairs split by the pair's `stable()`.
    pub const fn onchain_solidly(name: &'static str, factory: Address) -> Self {
        Self {
            name, family: DexFamily::SolidlyV2, subgraph_id: "", quoter: None,
            router: None, env_override: None, factory: Some(factory), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// SyncSwap PoolMaster enumeration (ZKsync). `master` is the global pool
    /// registry shared by the Classic + Stable factories; pools self-describe
    /// their type via `poolType()`. No subgraph.
    pub const fn syncswap(name: &'static str, master: Address) -> Self {
        Self {
            name, family: DexFamily::SyncSwap, subgraph_id: "", quoter: None,
            router: None, env_override: None, factory: Some(master), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// iZiSwap (iZUMi) subgraph discovery on ZKsync. `subgraph_url` is the full
    /// GraphQL endpoint (stored in `subgraph_id`); `quoter` is the iZiSwap Quoter;
    /// `env` overrides the URL at runtime.
    pub const fn izumi(name: &'static str, subgraph_url: &'static str, quoter: Address, env: &'static str) -> Self {
        Self {
            name, family: DexFamily::Izumi, subgraph_id: subgraph_url, quoter: Some(quoter),
            router: None, env_override: Some(env), factory: None, from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// Maverick V2 on-chain factory enumeration. `factory` is the MaverickV2Factory;
    /// `quoter` is the MaverickV2Quoter used for exact eth_call quotes.
    pub const fn maverick(name: &'static str, factory: Address, quoter: Address) -> Self {
        Self {
            name, family: DexFamily::Maverick, subgraph_id: "", quoter: Some(quoter),
            router: None, env_override: None, factory: Some(factory), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// Liquidity Book (Trader Joe / Merchant Moe) on-chain discovery.
    /// `factory` is the LBFactory (index enumeration), `quoter` the
    /// version's LBQuoter; attach the LBRouter via `with_router`.
    pub const fn liquidity_book(name: &'static str, factory: Address, quoter: Address) -> Self {
        Self {
            name, family: DexFamily::LiquidityBook, subgraph_id: "", quoter: Some(quoter),
            router: None, env_override: None, factory: Some(factory), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// Sky + Spark synthetic legs (PSM 1:1 + ERC-4626 savings vaults). Built from
    /// the chain config's token addresses; needs neither subgraph nor factory.
    pub const fn sky(name: &'static str) -> Self {
        Self {
            name, family: DexFamily::Sky, subgraph_id: "", quoter: None,
            router: None, env_override: None, factory: None, from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// Linear mint/redeem legs (ERC-4626 / PSM / LST-LRT / Aave aToken).
    /// Static venues from constants + Aave reserves enumerated on-chain;
    /// needs neither subgraph nor factory.
    pub const fn linear(name: &'static str) -> Self {
        Self {
            name, family: DexFamily::Linear, subgraph_id: "", quoter: None,
            router: None, env_override: None, factory: None, from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// Balancer V2 — `vault` is the singleton Vault address (the swap/quote
    /// target and `PoolRegistered` emitter); `from_block` is the block of
    /// its first `PoolRegistered`, where the on-chain scan starts. The
    /// Balancer GraphQL API remains a runtime fallback (see
    /// `discovery::balancer`), not the primary listing source.
    pub const fn balancer(name: &'static str, vault: Address, from_block: u64) -> Self {
        Self {
            name, family: DexFamily::Balancer, subgraph_id: "", quoter: None,
            router: None, env_override: None, factory: Some(vault), from_block, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// On-chain Curve StableSwap-NG factory enumeration (no subgraph). `factory`
    /// is the NG factory; pools reuse the existing `CurvePool` + `get_dy` gate.
    pub const fn curve_onchain(name: &'static str, factory: Address) -> Self {
        Self {
            name, family: DexFamily::Curve, subgraph_id: "", quoter: None,
            router: None, env_override: None, factory: Some(factory), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// On-chain Curve Tricrypto-NG (CryptoSwap) factory enumeration.
    pub const fn curve_crypto_onchain(name: &'static str, factory: Address) -> Self {
        Self {
            name, family: DexFamily::CurveCrypto, subgraph_id: "", quoter: None,
            router: None, env_override: None, factory: Some(factory), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// On-chain Curve Twocrypto-NG (2-coin CryptoSwap) factory enumeration.
    pub const fn curve_twocrypto_onchain(name: &'static str, factory: Address) -> Self {
        Self {
            name, family: DexFamily::CurveTwocrypto, subgraph_id: "", quoter: None,
            router: None, env_override: None, factory: Some(factory), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// Fluid DEX T1 — `resolver` is the DexReservesResolver (enumeration,
    /// reserves, and exact estimateSwapIn quotes in one contract).
    pub const fn fluid(name: &'static str, resolver: Address) -> Self {
        Self {
            name, family: DexFamily::Fluid, subgraph_id: "", quoter: None,
            router: None, env_override: None, factory: Some(resolver), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// PancakeSwap Infinity CLAMM — Initialize scan of the CLPoolManager
    /// singleton from `from_block` (its deploy block), quoting via CLQuoter.
    pub const fn pancake_infinity(name: &'static str, pool_manager: Address, quoter: Address, from_block: u64) -> Self {
        Self {
            name, family: DexFamily::PancakeInfinity, subgraph_id: "", quoter: Some(quoter),
            router: None, env_override: None, factory: Some(pool_manager), from_block, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// On-chain Slipstream CLFactory enumeration (`allPools`), for Aero /
    /// Velodrome-Superchain deployments without a usable subgraph. The
    /// subgraph Slipstream entries (Base/Optimism) keep using
    /// `with_env(.., DexFamily::Slipstream, ..)`.
    pub const fn aero_slipstream(name: &'static str, factory: Address) -> Self {
        Self {
            name, family: DexFamily::SlipstreamEnum, subgraph_id: "", quoter: None,
            router: None, env_override: None, factory: Some(factory), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// Metric propAMM entry. `api_chain_id` is the numeric chain id as a
    /// string for metadata-API chains (Ethereum "1", BSC "56", Robinhood
    /// "4663", Base "8453"), or "" for factory-enumeration chains.
    pub const fn metric(
        name: &'static str,
        factory: Address,
        quoter: Address,
        router: Address,
        api_chain_id: &'static str,
    ) -> Self {
        Self {
            name, family: DexFamily::Metric, subgraph_id: api_chain_id, quoter: Some(quoter),
            router: Some(router), env_override: None, factory: Some(factory), from_block: 0, quote_by_tick_spacing: false, block_page: 10_000, solidly_route_factory: false, algebra_variant: None, algebra_deployer: None,
        }
    }

    /// Attach the execution-leg swap router for a V2/V3 fork (SushiSwap etc.).
    /// The router is carried on every discovered pool and into the executor's
    /// swap calldata, so the arb leg hits this fork's pool, not Uniswap's.
    pub const fn with_router(mut self, router: Address) -> Self {
        self.router = Some(router);
        self
    }

    /// Mark a Solidly entry as Velodrome/Aerodrome-style (Route carries the
    /// factory). Default is the original Solidly/Ramses Route shape.
    pub const fn with_solidly_route_factory(mut self) -> Self {
        self.solidly_route_factory = true;
        self
    }

    /// Enable Ramses V3 quoter semantics for on-chain V3 discovery: the
    /// fork's QuoterV2 keys pools by tickSpacing (not fee) and the pool fee
    /// is dynamic (live `fee()` is refreshed into `fee_ppm`).
    pub const fn with_quote_by_tick_spacing(mut self) -> Self {
        self.quote_by_tick_spacing = true;
        self
    }

    /// Widen the `eth_getLogs` page for on-chain V3 discovery (see
    /// [`DexEntry::block_page`]).
    pub const fn with_block_page(mut self, block_page: u64) -> Self {
        self.block_page = block_page;
        self
    }

    /// Resolve the subgraph URL: env override (if set & non-empty) wins,
    /// otherwise build from `subgraph_id`. `None` means the entry is inactive
    /// (no env override and no default subgraph id).
    fn resolve_url(&self, api_key: &str) -> Option<String> {
        if let Some(var) = self.env_override
            && let Ok(v) = std::env::var(var)
                && !v.is_empty() {
                    return Some(v);
                }
        if self.subgraph_id.is_empty() {
            None
        } else {
            Some(crate::constants::build_subgraph_url(self.subgraph_id, api_key))
        }
    }
}

/// Build the discovery drivers for a chain's DEX entries. Each active entry maps
/// to the existing `AnyDiscovery` variant for its family, with its subgraph URL
/// resolved (env override > subgraph id) and the quoter override for V3 forks.
/// Inactive entries (no URL available) are logged and skipped.
pub fn build_discoveries(dexes: &[DexEntry], api_key: &str, chain: Chain) -> Vec<AnyDiscovery> {
    let mut out = Vec::new();
    for dex in dexes {
        // Synthetic families need neither a subgraph nor a factory — they build
        // their pools from the chain config's token addresses.
        if dex.family == DexFamily::Sky || dex.family == DexFamily::Linear {
            tracing::info!("registry: {} (linear mint/redeem) synthetic discovery enabled", dex.name);
            out.push(AnyDiscovery::Sky(SkyDiscovery::new(chain)));
            continue;
        }
        // iZiSwap: subgraph-discovered, but `subgraph_id` carries the FULL GraphQL
        // URL (not a decentralized-gateway id), so handle it here rather than via
        // `resolve_url`. Env override wins over the baked default URL.
        if dex.family == DexFamily::Izumi {
            let url = dex.env_override
                .and_then(|v| std::env::var(v).ok())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| dex.subgraph_id.to_string());
            match dex.quoter {
                Some(q) => {
                    tracing::info!("registry: {} (iZiSwap) subgraph discovery enabled", dex.name);
                    out.push(AnyDiscovery::Izumi(IzumiDiscovery::new(&url, q)));
                }
                None => tracing::warn!("registry: {} (iZiSwap) skipped — no quoter set", dex.name),
            }
            continue;
        }
        // GeckoTerminal enumeration: `factory` carries the expected factory
        // for on-chain verification, not an enumeration source, so handle
        // before the factory branch. Needs a quoter for validation.
        if dex.family == DexFamily::UniswapV3GeckoTerminal {
            match (dex.factory, dex.quoter, dex.subgraph_id.split_once('/')) {
                (Some(factory), Some(quoter), Some((network, slug))) => {
                    tracing::info!("registry: {} (GeckoTerminal V3 {}/{}) discovery enabled", dex.name, network, slug);
                    let mut d = GeckoTerminalV3Discovery::new(network, slug, factory, quoter);
                    if let Some(r) = dex.router { d = d.with_router(r); }
                    if dex.quote_by_tick_spacing { d = d.with_quote_by_tick_spacing(); }
                    out.push(AnyDiscovery::GeckoTerminalV3(d));
                }
                (_, None, _) => tracing::warn!("registry: {} (GeckoTerminal V3) skipped — no quoter set", dex.name),
                _ => tracing::warn!("registry: {} (GeckoTerminal V3) skipped — bad slug/factory config", dex.name),
            }
            continue;
        }
        // GeckoTerminal V4 enumeration: `factory` carries the PoolManager
        // singleton, verification is the PoolId hash — handle before the
        // factory branch, like the V3 GeckoTerminal entries.
        if dex.family == DexFamily::UniswapV4GeckoTerminal {
            match (dex.factory, dex.subgraph_id.split_once('/')) {
                (Some(pool_manager), Some((network, slug))) => {
                    tracing::info!("registry: {} (GeckoTerminal V4 {}/{}) discovery enabled", dex.name, network, slug);
                    out.push(AnyDiscovery::GeckoTerminalV4(GeckoTerminalV4Discovery::new(network, slug, pool_manager)));
                }
                _ => tracing::warn!("registry: {} (GeckoTerminal V4) skipped — bad slug/pool-manager config", dex.name),
            }
            continue;
        }
        // Algebra: GT enumeration + factory verification, like the GT V3
        // entries; needs quoter + router + variant to be usable.
        if dex.family == DexFamily::Algebra {
            match (dex.factory, dex.quoter, dex.router, dex.algebra_variant, dex.subgraph_id.split_once('/')) {
                (Some(factory), Some(quoter), Some(router), Some(variant), Some((network, slug))) => {
                    tracing::info!("registry: {} (Algebra {:?} {}/{}) discovery enabled", dex.name, variant, network, slug);
                    out.push(AnyDiscovery::Algebra(AlgebraDiscovery {
                        network: network.to_string(),
                        dex: slug.to_string(),
                        factory,
                        variant,
                        deployer: dex.algebra_deployer,
                        quoter,
                        router,
                    }));
                }
                (_, None, _, _, _) => tracing::warn!("registry: {} (Algebra) skipped — quoter/router unverified", dex.name),
                _ => tracing::warn!("registry: {} (Algebra) skipped — bad slug/factory/router/variant config", dex.name),
            }
            continue;
        }
        // On-chain factory enumeration takes precedence (no subgraph needed).
        if let Some(factory) = dex.factory {
            let disc = match dex.family {
                DexFamily::UniswapV2 => {
                    let mut d = UniswapV2FactoryDiscovery::new(factory);
                    if let Some(r) = dex.router { d = d.with_router(r); }
                    Some(AnyDiscovery::UniswapV2Factory(d))
                }
                DexFamily::UniswapV3 => {
                    // The QuoterV2 may be UNVERIFIED on some chains (e.g. Arc's
                    // Synthra V3 fork); `env_override` names an env var that
                    // supplies/overrides the quoter address at runtime (e.g.
                    // ARC_V3_QUOTER). Env wins over the baked default.
                    let quoter = dex.env_override
                        .and_then(|v| std::env::var(v).ok())
                        .filter(|s| !s.trim().is_empty())
                        .and_then(|s| s.trim().parse::<Address>().ok())
                        .or(dex.quoter);
                    match quoter {
                        Some(q) => {
                            let mut d = UniswapV3FactoryDiscovery::new(factory, q, dex.from_block);
                            if dex.quote_by_tick_spacing { d = d.with_quote_by_tick_spacing(); }
                            if let Some(r) = dex.router { d = d.with_router(r); }
                            d.block_page = dex.block_page;
                            Some(AnyDiscovery::UniswapV3Factory(d))
                        }
                        None => {
                            tracing::warn!("registry: {} (onchain V3) skipped — no quoter set (set {})",
                                dex.name, dex.env_override.unwrap_or("a quoter env"));
                            None
                        }
                    }
                }
                DexFamily::UniswapV4 => {
                    // `factory` carries the V4 PoolManager singleton; scan its
                    // `Initialize` events from the first-Initialize block.
                    let mut d = UniswapV4OnchainDiscovery::new(factory, dex.from_block);
                    d.block_page = dex.block_page;
                    Some(AnyDiscovery::UniswapV4Onchain(d))
                }
                DexFamily::Slipstream => {
                    // On-chain CLFactory enumeration (no usable subgraph):
                    // same PoolCreated-scan machinery as V3 forks, with the
                    // CL event shape + int24-tickSpacing quoter semantics.
                    match dex.quoter {
                        Some(q) => {
                            let mut d = UniswapV3FactoryDiscovery::new(factory, q, dex.from_block)
                                .with_cl_event();
                            if let Some(r) = dex.router { d = d.with_router(r); }
                            d.block_page = dex.block_page;
                            Some(AnyDiscovery::UniswapV3Factory(d))
                        }
                        None => {
                            tracing::warn!("registry: {} (onchain Slipstream) skipped — no quoter set", dex.name);
                            None
                        }
                    }
                }
                DexFamily::KlaySwap => {
                    Some(AnyDiscovery::KlaySwap(KlaySwapDiscovery::new(factory)))
                }
                DexFamily::SolidlyV2 => {
                    Some(AnyDiscovery::SolidlySwapFactory(SolidlySwapFactoryDiscovery::new(factory).with_exec(dex.router, dex.solidly_route_factory)))
                }
                DexFamily::SyncSwap => {
                    // `factory` carries the SyncSwap PoolMaster address.
                    Some(AnyDiscovery::SyncSwap(SyncSwapDiscovery::new(factory)))
                }
                DexFamily::Maverick => {
                    // Maverick is opt-in (MAVERICK=1). Its cycle-finding price is a CP
                    // approximation over TOTAL pool balances, but a bin AMM's total
                    // balance ≠ its active-price liquidity, so the implied price can be
                    // far off → phantom candidate cycles that waste ranking slots (the
                    // on-chain calculateSwap Quoter still gates execution, so no false
                    // trades — but phantoms can crowd real cycles out of the candidate
                    // budget). Default-off until priced from active state; iZiSwap and
                    // Pancake V3 (accurate sqrtPrice) stay default-on.
                    let on = std::env::var("MAVERICK").map(|v| v == "1" || v == "true").unwrap_or(false);
                    match (on, dex.quoter) {
                        (false, _) => {
                            tracing::info!("registry: {} (Maverick) gated off — set MAVERICK=1 to enable (rough bin-AMM price heuristic)", dex.name);
                            None
                        }
                        (true, Some(q)) => Some(AnyDiscovery::Maverick(MaverickDiscovery::new(factory, q))),
                        (true, None) => {
                            tracing::warn!("registry: {} (Maverick) skipped — no quoter set", dex.name);
                            None
                        }
                    }
                }
                DexFamily::Balancer => {
                    // `factory` carries the Vault; scan its PoolRegistered
                    // logs from the first-registration block.
                    let mut d = BalancerDiscovery::new(factory, dex.from_block);
                    d.block_page = dex.block_page;
                    Some(AnyDiscovery::Balancer(d))
                }
                DexFamily::LiquidityBook => {
                    // Opt-out (LB=0): index enumeration + value filter is
                    // the heaviest discovery on spam-heavy factories, but
                    // pricing is exact (active-bin spot + bin traversal), so
                    // unlike Maverick this defaults ON.
                    let off = std::env::var("LB").map(|v| v == "0" || v == "false").unwrap_or(false);
                    match (off, dex.quoter, dex.router) {
                        (true, _, _) => {
                            tracing::info!("registry: {} (LiquidityBook) gated off via LB=0", dex.name);
                            None
                        }
                        (false, Some(q), Some(r)) => Some(AnyDiscovery::LiquidityBook(
                            LiquidityBookDiscovery::new(factory, q, r),
                        )),
                        _ => {
                            tracing::warn!("registry: {} (LiquidityBook) skipped — quoter/router not set", dex.name);
                            None
                        }
                    }
                }
                DexFamily::Curve => {
                    Some(AnyDiscovery::CurveFactory(CurveStableNgFactoryDiscovery::new(factory)))
                }
                DexFamily::CurveCrypto => {
                    Some(AnyDiscovery::CurveTricryptoFactory(CurveTricryptoNgFactoryDiscovery::new(factory)))
                }
                DexFamily::CurveTwocrypto => {
                    Some(AnyDiscovery::CurveTwocryptoFactory(CurveTwocryptoNgFactoryDiscovery::new(factory)))
                }
                DexFamily::Fluid => {
                    // `factory` carries the DexReservesResolver; the wrapped
                    // native maps Fluid's 0xEeee… sentinel into the graph.
                    Some(AnyDiscovery::Fluid(FluidDiscovery::new(
                        factory, crate::constants::get_config(chain).weth)))
                }
                DexFamily::PancakeInfinity => {
                    // `factory` carries the CLPoolManager singleton.
                    match dex.quoter {
                        Some(q) => {
                            let mut d = PancakeInfinityDiscovery::new(
                                factory, q, crate::constants::get_config(chain).weth, dex.from_block);
                            d.block_page = dex.block_page;
                            Some(AnyDiscovery::PancakeInfinity(d))
                        }
                        None => {
                            tracing::warn!("registry: {} (PancakeInfinity) skipped — no CLQuoter set", dex.name);
                            None
                        }
                    }
                }
                DexFamily::Metric => {
                    match (dex.quoter, dex.router) {
                        (Some(q), Some(r)) => Some(AnyDiscovery::Metric(MetricDiscovery::new(
                            factory, q, r,
                            crate::constants::METRIC_DATA_PROVIDER,
                            dex.subgraph_id.parse::<u64>().ok(),
                        ))),
                        _ => {
                            tracing::warn!("registry: {} (Metric) skipped — quoter/router not set", dex.name);
                            None
                        }
                    }
                }
                DexFamily::SlipstreamEnum => {
                    // On-chain CLFactory enumeration (Aero cross-chain);
                    // the DexEntry router (verified per factory) rides
                    // onto every pool for the execution leg.
                    Some(AnyDiscovery::SlipstreamOnchain(
                        SlipstreamOnchainDiscovery::new(factory).with_router(dex.router)))
                }
                other => {
                    tracing::warn!("registry: {} skipped — on-chain enumeration not supported for {:?}", dex.name, other);
                    None
                }
            };
            if let Some(disc) = disc {
                tracing::info!("registry: {} ({:?}) on-chain factory discovery enabled", dex.name, dex.family);
                out.push(disc);
            }
            continue;
        }
        let Some(url) = dex.resolve_url(api_key) else {
            tracing::info!("registry: {} ({:?}) skipped — no subgraph configured", dex.name, dex.family);
            continue;
        };
        let disc = match dex.family {
            DexFamily::UniswapV2 => AnyDiscovery::UniswapV2(UniswapV2Discovery::new(&url)),
            DexFamily::UniswapV3 => {
                let mut d = UniswapV3Discovery::new(&url);
                if let Some(q) = dex.quoter {
                    d = d.with_quoter(q);
                }
                AnyDiscovery::UniswapV3(d)
            }
            DexFamily::UniswapV3Messari => {
                let mut d = MessariV3Discovery::new(&url);
                if let Some(q) = dex.quoter {
                    d = d.with_quoter(q);
                }
                if let Some(r) = dex.router {
                    d = d.with_router(r);
                }
                AnyDiscovery::MessariV3(d)
            }
            DexFamily::UniswapV4 => AnyDiscovery::UniswapV4(UniswapV4Discovery::new(&url)),
            DexFamily::SolidlyV2 => {
                AnyDiscovery::VelodromeV2Messari(VelodromeV2MessariDiscovery::new(&url))
            }
            DexFamily::Slipstream => {
                AnyDiscovery::VelodromeSlipstream(VelodromeSlipstreamDiscovery::new(&url))
            }
            DexFamily::Curve => AnyDiscovery::Curve(CurveDiscovery::new(&url)),
            DexFamily::CurveCrypto => {
                tracing::warn!("registry: {} (CurveCrypto) needs a factory, not a subgraph — skipped", dex.name);
                continue;
            }
            DexFamily::CurveTwocrypto => {
                tracing::warn!("registry: {} (CurveTwocrypto) needs a factory, not a subgraph — skipped", dex.name);
                continue;
            }
            DexFamily::KlaySwap => {
                tracing::warn!("registry: {} (KlaySwap) needs a factory, not a subgraph — skipped", dex.name);
                continue;
            }
            DexFamily::SyncSwap => {
                tracing::warn!("registry: {} (SyncSwap) needs a PoolMaster address, not a subgraph — skipped", dex.name);
                continue;
            }
            DexFamily::Balancer => {
                tracing::warn!("registry: {} (Balancer) needs a Vault address, not a subgraph — skipped", dex.name);
                continue;
            }
            DexFamily::LiquidityBook => {
                tracing::warn!("registry: {} (LiquidityBook) needs a factory, not a subgraph — skipped", dex.name);
                continue;
            }
            DexFamily::SlipstreamEnum => {
                tracing::warn!("registry: {} (SlipstreamEnum) needs a factory, not a subgraph — skipped", dex.name);
                continue;
            }
            DexFamily::Izumi => unreachable!("Izumi handled before the factory/subgraph split"),
            DexFamily::Maverick => {
                tracing::warn!("registry: {} (Maverick) needs a factory, not a subgraph — skipped", dex.name);
                continue;
            }
            DexFamily::Fluid => {
                tracing::warn!("registry: {} (Fluid) needs a DexReservesResolver address, not a subgraph — skipped", dex.name);
                continue;
            }
            DexFamily::PancakeInfinity => {
                tracing::warn!("registry: {} (PancakeInfinity) needs a CLPoolManager address, not a subgraph — skipped", dex.name);
                continue;
            }
            DexFamily::Sky | DexFamily::Linear => unreachable!("Sky/Linear handled before the factory/subgraph split"),
            DexFamily::UniswapV3GeckoTerminal | DexFamily::UniswapV4GeckoTerminal | DexFamily::Algebra | DexFamily::Metric => unreachable!("GeckoTerminal/Algebra/Metric handled before the factory/subgraph split"),
        };
        tracing::info!("registry: {} ({:?}) discovery enabled", dex.name, dex.family);
        out.push(disc);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    const SAMPLE: &[DexEntry] = &[
        DexEntry::new(
            "uniswap_v3",
            DexFamily::UniswapV3,
            "FUbEPQw1oMghy39fwWBFY5fE6MXPXZQtjncQy2cXdrNS",
            Some(address!("3d4e44Eb1374240CE5F1B871ab261CD16335B76a")),
        ),
        DexEntry::new("aerodrome", DexFamily::Slipstream, "REPLACE_AERO_CL", None),
    ];

    #[test]
    fn builds_discoveries_per_family() {
        let disc = build_discoveries(SAMPLE, "test_key", Chain::Ethereum);
        assert_eq!(disc.len(), 2);
        assert!(matches!(disc[0], AnyDiscovery::UniswapV3(_)));
        assert!(matches!(disc[1], AnyDiscovery::VelodromeSlipstream(_)));
    }

    #[test]
    fn v3_entry_carries_quoter() {
        assert_eq!(SAMPLE[0].family, DexFamily::UniswapV3);
        assert!(SAMPLE[0].quoter.is_some());
        assert!(SAMPLE[1].quoter.is_none());
    }

    // Liquidity Book entries on Avalanche/Arbitrum/BSC/Mantle must build
    // LiquidityBook discoveries (factory+quoter+router all wired).
    #[test]
    fn liquidity_book_entries_build_discoveries() {
        for (config, chain, expected) in [
            (&crate::constants::AVALANCHE_CONFIG, Chain::Avalanche, 2),
            (&crate::constants::ARBITRUM_CONFIG, Chain::Arbitrum, 2),
            (&crate::constants::BSC_CONFIG, Chain::Bsc, 1),
            (&crate::constants::MANTLE_CONFIG, Chain::Mantle, 1),
        ] {
            let lb_entries: Vec<_> = config.dexes.iter()
                .filter(|d| d.family == DexFamily::LiquidityBook)
                .collect();
            assert_eq!(lb_entries.len(), expected, "{:?}", chain);
            for d in &lb_entries {
                assert!(d.factory.is_some_and(|f| !f.is_zero()));
                assert!(d.quoter.is_some_and(|q| !q.is_zero()));
                assert!(d.router.is_some_and(|r| !r.is_zero()));
            }
            let disc = build_discoveries(config.dexes, "k", chain);
            let lb_disc = disc.iter()
                .filter(|d| matches!(d, AnyDiscovery::LiquidityBook(_)))
                .count();
            assert_eq!(lb_disc, expected, "{:?}", chain);
        }
    }

    // Mantle V3 execution wiring (2026-12-27): Agni/FusionX/Fluxion
    // routers are deadline-form; Uniswap V3 carries its own SwapRouter02
    // (canonical 0x68b3…45 has no code on Mantle). Missing any of these
    // reverted every Mantle leg (CONFIRM executed 0/3072).
    #[test]
    fn mantle_v3_router_wiring() {
        for r in [crate::constants::MANTLE_AGNI_V3_ROUTER,
                  crate::constants::MANTLE_FUSIONX_V3_ROUTER,
                  crate::constants::MANTLE_FLUXION_V3_ROUTER] {
            assert!(crate::constants::is_deadline_v3_router(r));
        }
        assert!(!crate::constants::is_deadline_v3_router(crate::constants::MANTLE_UNIV3_ROUTER));
        assert_eq!(crate::constants::uniswap_v3_router(Chain::Mantle),
                   crate::constants::MANTLE_UNIV3_ROUTER);
        assert!(crate::constants::MANTLE_CONFIG.dexes.iter()
            .find(|d| d.name == "uniswap_v3")
            .is_some_and(|d| d.router == Some(crate::constants::MANTLE_UNIV3_ROUTER)));
    }

    #[test]
    fn empty_registry_yields_no_discoveries() {
        assert!(build_discoveries(&[], "k", Chain::Ethereum).is_empty());
    }

    // Parity guards: the real chain configs must produce the same discovery set
    // the old hardcoded wiring did (env vars unset → defaults from subgraph ids).
    #[test]
    fn sepolia_config_yields_v3_v4_and_curve_twocrypto() {
        let disc = build_discoveries(crate::constants::SEPOLIA_CONFIG.dexes, "k", Chain::Sepolia);
        // + linear mint/redeem (wrapped-native leg) since 2026-12-28.
        assert_eq!(disc.len(), 4);
        assert!(matches!(disc[0], AnyDiscovery::Sky(_)));
        assert!(matches!(disc[1], AnyDiscovery::UniswapV3(_)));
        assert!(matches!(disc[2], AnyDiscovery::UniswapV4(_)));
        assert!(matches!(disc[3], AnyDiscovery::CurveTwocryptoFactory(_)));
    }

    // Ethereum now wires Metric propAMM (metadata API) + Uniswap V2/V3/V4
    // (subgraph) + SushiSwap V2/V3 (on-chain) + Sky/Spark (synthetic) +
    // Balancer V2 (on-chain Vault), in array order.
    #[test]
    fn ethereum_config_yields_full_venue_set() {
        let disc = build_discoveries(crate::constants::ETHEREUM_CONFIG.dexes, "k", Chain::Ethereum);
        assert_eq!(disc.len(), 16);
        assert!(matches!(disc[0], AnyDiscovery::Metric(_)));
        assert!(matches!(disc[1], AnyDiscovery::UniswapV2(_)));
        assert!(matches!(disc[2], AnyDiscovery::UniswapV3(_)));
        assert!(matches!(disc[3], AnyDiscovery::UniswapV4Onchain(_)));
        assert!(matches!(disc[4], AnyDiscovery::UniswapV2Factory(_)));
        assert!(matches!(disc[5], AnyDiscovery::MessariV3(_)));
        assert!(matches!(disc[6], AnyDiscovery::Balancer(_)));
        assert!(matches!(disc[7], AnyDiscovery::Sky(_))); // linear mint/redeem
        assert!(matches!(disc[8], AnyDiscovery::CurveFactory(_)));
        assert!(matches!(disc[9], AnyDiscovery::CurveTricryptoFactory(_)));
        assert!(matches!(disc[10], AnyDiscovery::CurveTwocryptoFactory(_))); // twocrypto/FXSwap
        assert!(matches!(disc[11], AnyDiscovery::UniswapV3Factory(_)));   // pancake v3
        assert!(matches!(disc[12], AnyDiscovery::UniswapV2Factory(_)));  // shibaswap
        assert!(matches!(disc[13], AnyDiscovery::UniswapV2Factory(_)));  // fraxswap
        assert!(matches!(disc[14], AnyDiscovery::Fluid(_)));            // fluid dex
        assert!(matches!(disc[15], AnyDiscovery::SlipstreamOnchain(_))); // aero slipstream
    }

    // Base's V3 family spans three discovery variants: its Uniswap V3 is
    // served by a MESSARI-schema subgraph (DexFamily::UniswapV3Messari ->
    // AnyDiscovery::MessariV3), while the PancakeSwap V3 / SushiSwap V3
    // entries added by the 2026-12-01 thin-chain expansion are on-chain
    // (AnyDiscovery::UniswapV3Factory). That expansion also added Uniswap
    // V4, so the config now has three V3-family discoveries and one V4 —
    // and still no V2 in either variant. The other Base entries are
    // Aerodrome Slipstream (VelodromeSlipstream) + Aerodrome basic
    // (SolidlySwapFactory).
    // Monad: all V3 venues are GeckoTerminal-enumerated (dead subgraphs +
    // 100-block eth_getLogs cap). Swyrl/Pangolin have no verified quoter yet
    // and are skipped, leaving Uniswap/PancakeSwap/OctoSwap. The 2026-12-16
    // coverage batch added Curve x3 + OctoSwap Classic V2 + LFJ V1
    // (enumeration-based, no getLogs). Uniswap V4 (Batch 4) is also
    // GeckoTerminal-enumerated: its Initialize scan at the 100-block cap
    // is ~1M windows and stalled discovery at 0 ticks (2026-12-20/21).
    #[test]
    fn monad_config_yields_geckoterminal_v3_venues() {
        let disc = build_discoveries(crate::constants::MONAD_CONFIG.dexes, "k", Chain::Monad);
        // 9 venues + Metric + linear mint/redeem (wrapped-native).
        assert_eq!(disc.len(), 11);
        assert_eq!(disc.iter().filter(|d| matches!(d, AnyDiscovery::Metric(_))).count(), 1);
        assert_eq!(disc.iter().filter(|d| matches!(d, AnyDiscovery::Sky(_))).count(), 1);
        assert_eq!(disc.iter().filter(|d| matches!(d, AnyDiscovery::GeckoTerminalV3(_))).count(), 3);
        assert_eq!(disc.iter().filter(|d| matches!(d, AnyDiscovery::GeckoTerminalV4(_))).count(), 1);
        assert!(!disc.iter().any(|d| matches!(d, AnyDiscovery::UniswapV4Onchain(_))));
    }

    // Ink: Velodrome V2 (Solidly factory) + Slipstream CL (on-chain
    // CLPoolCreated scan, emitted as UniswapV3Factory) + Uniswap V4
    // (on-chain Initialize scan) + InkySwap V2 (factory enumeration).
    // 2026-12-16 batch added Curve x2 + Uniswap V3/V2 + Tydro linear (9).
    // 2026-12-23 added Aero MetaDEX03 Slipstream enum (10).
    #[test]
    fn ink_config_yields_velodrome_v4_and_inkyswap() {
        let disc = build_discoveries(crate::constants::INK_CONFIG.dexes, "k", Chain::Ink);
        assert_eq!(disc.len(), 10);
        assert_eq!(disc.iter().filter(|d| matches!(d, AnyDiscovery::SlipstreamOnchain(_))).count(), 1);
        assert!(matches!(disc[0], AnyDiscovery::SolidlySwapFactory(_)));
        assert!(matches!(disc[1], AnyDiscovery::UniswapV3Factory(_)));
        assert!(matches!(disc[2], AnyDiscovery::UniswapV4Onchain(_)));
        assert!(matches!(disc[3], AnyDiscovery::UniswapV2Factory(_)));
    }

    // X Layer: Metric factory enumeration + Uniswap V3 + V4 on-chain scans
    // (100-block getLogs cap) + PotatoSwap V2 factory enumeration.
    #[test]
    fn xlayer_config_yields_uniswap_and_potatoswap() {
        let disc = build_discoveries(crate::constants::XLAYER_CONFIG.dexes, "k", Chain::XLayer);
        assert_eq!(disc.len(), 5);
        // Metric + linear mint/redeem (wrapped-native) + 3 Uniswap.
        assert_eq!(disc.len(), 5);
        assert!(matches!(disc[0], AnyDiscovery::Metric(_)));
        assert!(matches!(disc[1], AnyDiscovery::Sky(_)));
        assert!(matches!(disc[2], AnyDiscovery::UniswapV3Factory(_)));
        assert!(matches!(disc[3], AnyDiscovery::UniswapV4Onchain(_)));
        assert!(matches!(disc[4], AnyDiscovery::UniswapV2Factory(_)));
        assert!(crate::constants::XLAYER_CONFIG.dexes.iter()
            .filter(|d| d.factory.is_some() && d.from_block > 0)
            .all(|d| d.block_page == 100));
    }

    // HyperEVM: Project X / HyperSwap V3 are GeckoTerminal-enumerated
    // (official RPC 100 req/min + getLogs cap), HyperSwap V2 is factory
    // enumeration, nest / KittenSwap are Algebra GT discoveries, Ramses
    // V3 (quoter/router unidentified) and Uniswap V3 (no GeckoTerminal
    // dex / no WHYPE-USDC pool) are quoter-less, skipped.
    #[test]
    fn hyperevm_config_yields_gt_v3_and_hyperswap_v2() {
        let disc = build_discoveries(crate::constants::HYPEREVM_CONFIG.dexes, "k", Chain::HyperEvm);
        // 5 pre-Metric venues + Metric factory enumeration.
        assert_eq!(disc.len(), 6);
        assert_eq!(disc.iter().filter(|d| matches!(d, AnyDiscovery::Metric(_))).count(), 1);
        assert_eq!(disc.iter().filter(|d| matches!(d, AnyDiscovery::GeckoTerminalV3(_))).count(), 2);
        assert_eq!(disc.iter().filter(|d| matches!(d, AnyDiscovery::Algebra(_))).count(), 2);
        assert_eq!(disc.iter().filter(|d| matches!(d, AnyDiscovery::UniswapV2Factory(_))).count(), 1);
        // Project X router is deadline-form; HyperSwap V2 router is Camelot-form.
        assert!(crate::constants::is_deadline_v3_router(crate::constants::HYPEREVM_PROJECTX_SWAP_ROUTER));
        assert!(crate::constants::is_camelot_v2_router(crate::constants::HYPEREVM_HYPERSWAP_V2_ROUTER));
        assert!(!crate::constants::is_deadline_v3_router(crate::constants::HYPEREVM_HYPERSWAP_SWAP_ROUTER02));
    }

    // Algebra entries: QuickSwap V3 (Polygon) + Camelot V3 (Arbitrum)
    // build Algebra discoveries; THENA Fusion (BSC) is quoter-less
    // (periphery unverified) and must be skipped, not simulated.
    #[test]
    fn algebra_entries_build_discoveries_except_thena() {
        for (config, chain, expected) in [
            (&crate::constants::POLYGON_CONFIG, Chain::Polygon, 1),
            (&crate::constants::ARBITRUM_CONFIG, Chain::Arbitrum, 1),
            (&crate::constants::BSC_CONFIG, Chain::Bsc, 0),
        ] {
            let entries: Vec<_> = config.dexes.iter()
                .filter(|d| d.family == DexFamily::Algebra)
                .collect();
            assert_eq!(entries.len(), 1, "{:?}", chain);
            assert!(entries[0].algebra_variant.is_some());
            let disc = build_discoveries(config.dexes, "k", chain);
            assert_eq!(
                disc.iter().filter(|d| matches!(d, AnyDiscovery::Algebra(_))).count(),
                expected, "{:?}", chain
            );
        }
    }

    // Metric propAMM entries on all 11 wired chains build exactly one
    // Metric discovery each; API chains carry the numeric chain id in
    // subgraph_id, factory-enumeration chains carry "".
    #[test]
    fn metric_entries_build_discoveries_on_all_wired_chains() {
        for (config, chain, api_id) in [
            (&crate::constants::ETHEREUM_CONFIG, Chain::Ethereum, "1"),
            (&crate::constants::BSC_CONFIG, Chain::Bsc, "56"),
            (&crate::constants::BASE_CONFIG, Chain::Base, "8453"),
            (&crate::constants::ROBINHOOD_CONFIG, Chain::Robinhood, "4663"),
            (&crate::constants::ARBITRUM_CONFIG, Chain::Arbitrum, ""),
            (&crate::constants::POLYGON_CONFIG, Chain::Polygon, ""),
            (&crate::constants::AVALANCHE_CONFIG, Chain::Avalanche, ""),
            (&crate::constants::HYPEREVM_CONFIG, Chain::HyperEvm, ""),
            (&crate::constants::MONAD_CONFIG, Chain::Monad, ""),
            (&crate::constants::XLAYER_CONFIG, Chain::XLayer, ""),
            (&crate::constants::ELYSIUM_CONFIG, Chain::Elysium, ""),
        ] {
            let entries: Vec<_> = config.dexes.iter()
                .filter(|d| d.family == DexFamily::Metric)
                .collect();
            assert_eq!(entries.len(), 1, "{:?}", chain);
            assert_eq!(entries[0].subgraph_id, api_id, "{:?}", chain);
            assert!(entries[0].factory.is_some_and(|f| !f.is_zero()));
            assert!(entries[0].quoter.is_some_and(|q| !q.is_zero()));
            assert!(entries[0].router.is_some_and(|r| !r.is_zero()));
            let disc = build_discoveries(config.dexes, "k", chain);
            assert_eq!(
                disc.iter().filter(|d| matches!(d, AnyDiscovery::Metric(_))).count(),
                1, "{:?}", chain
            );
        }
    }

    #[test]
    fn base_config_default_has_v3_family_and_v4_no_v2() {
        let disc = build_discoveries(crate::constants::BASE_CONFIG.dexes, "k", Chain::Base);
        let v3 = disc.iter()
            .filter(|d| matches!(d, AnyDiscovery::UniswapV3(_) | AnyDiscovery::MessariV3(_) | AnyDiscovery::UniswapV3Factory(_)))
            .count();
        assert_eq!(v3, 3);
        // Base's V4 subgraph gateway allocation is unhealthy, so its entry is
        // on-chain (UniswapV4Onchain) rather than the subgraph variant.
        let v4 = disc.iter()
            .filter(|d| matches!(d, AnyDiscovery::UniswapV4(_) | AnyDiscovery::UniswapV4Onchain(_)))
            .count();
        assert_eq!(v4, 1);
        assert!(!disc.iter().any(|d| matches!(d, AnyDiscovery::UniswapV2(_) | AnyDiscovery::UniswapV2Factory(_))));
    }
}
