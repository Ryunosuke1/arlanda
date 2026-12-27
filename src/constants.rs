use alloy::primitives::{address, Address};
use std::collections::HashSet;
use crate::engine::Chain;
use crate::registry::{DexEntry, DexFamily};
use crate::pools::AlgebraVariant;

/// Configuration for a specific blockchain network.
#[derive(Debug, Clone, Copy)]
pub struct ChainConfig {
    pub chain: Chain,
    pub weth: Address,
    pub usdc: Address,
    /// Optional USDS address for Sky Protocol
    pub usds: Option<Address>,
    /// Optional sUSDS address for Sky Protocol
    pub susds: Option<Address>,
    /// Default RPC endpoints for this chain
    pub default_rpc_endpoints: &'static [&'static str],
    /// The chain's DEX deployments — the single source of truth for discovery.
    /// Onboard a minor-chain fork by adding a [`DexEntry`] row here: no new code,
    /// as long as it's a known [`DexFamily`](crate::registry::DexFamily). Each
    /// entry's subgraph URL resolves from its `env_override` (if set) else its
    /// `subgraph_id`. Built into discoveries by [`crate::registry::build_discoveries`].
    pub dexes: &'static [DexEntry],
}

// --- Algebra venues (QuickSwap V3 / Camelot V3 / THENA Fusion /
// KittenSwap / nest) ---
// Algebra is a non-standard CL family (no fee-tier pool key, globalState
// instead of slot0, dynamic/directional fee) that mid-tier arb bots
// generally skip — exactly the long tail Arlanda covers. All addresses
// verified on-chain 2026-12-23: pool `factory()` matches, quoter
// `factory()` matches + live quotes both directions, router `factory()`
// matches + exactInputSingle selector present in bytecode (classic
// 0xbc651188; KittenSwap Integral-with-deployer 0x1679c792).
/// QuickSwap V3 (Algebra classic) factory on Polygon.
pub const POLYGON_QUICKSWAP_V3_FACTORY: Address = address!("411b0fAcC3489691f28ad58c47006AF5E3Ab3A28");
/// QuickSwap V3 quoter (flat quoteExactInputSingle -> (amountOut, fee)).
pub const POLYGON_QUICKSWAP_V3_QUOTER: Address = address!("a15F0D7377B2A0C0c10db057f641beD21028FC89");
/// QuickSwap V3 SwapRouter (classic exactInputSingle, no deployer).
pub const POLYGON_QUICKSWAP_V3_ROUTER: Address = address!("f5b509bB0909a69B1c207E495f687a596C168E12");
/// Camelot V3 (Algebra, directional fee) factory on Arbitrum.
pub const ARB_CAMELOT_V3_FACTORY: Address = address!("1a3c9B1d2F0529D97f2afC5136Cc23e58f1FD35B");
/// Camelot V3 quoter (flat classic form despite 8-word globalState).
pub const ARB_CAMELOT_V3_QUOTER: Address = address!("0Fc73040b26E9bC8514fA028D998E73A254Fa76E");
/// Camelot V3 SwapRouter (classic exactInputSingle, no deployer).
pub const ARB_CAMELOT_V3_ROUTER: Address = address!("1F721E2E82F6676FCE4eA07A5958cF098D339e18");
/// THENA Fusion (Algebra classic) factory on BSC — verified via pool
/// `factory()`. Quoter/router NOT yet identified (official docs carry no
/// contracts page; not found 2026-12-23), so the entry is quoter-less
/// and skipped until the periphery is wired.
pub const BSC_THENA_FUSION_FACTORY: Address = address!("306f06c147f064a010530292a1eb6737c3e378e4");
/// nest (Algebra Integral) factory on HyperEVM (proxy; official docs).
pub const HYPEREVM_NEST_FACTORY: Address = address!("F77Bd082c627aA54591cF2f2EaA811fd1AB3b1F3");
/// nest QuoterV2 (struct params WITHOUT deployer, 6-word return).
pub const HYPEREVM_NEST_QUOTER_V2: Address = address!("Bea20609A4772311c5b81F814Cd4f9ECaEF5DFAd");
/// nest SwapRouter (classic exactInputSingle, no deployer).
pub const HYPEREVM_NEST_ROUTER: Address = address!("aA26B8e5Cadd04430c32787eCC3AA325e99681e9");
/// KittenSwap Algebra (Integral) factory on HyperEVM.
pub const HYPEREVM_KITTENSWAP_FACTORY: Address = address!("5f95E92c338e6453111Fc55ee66D4AafccE661A7");
/// KittenSwap QuoterV2 (struct params WITH deployer = address(0)).
pub const HYPEREVM_KITTENSWAP_QUOTER_V2: Address = address!("c58874216AFe47779ADED27B8AAd77E8Bd6eBEBb");
/// KittenSwap SwapRouter (Integral exactInputSingle with deployer).
pub const HYPEREVM_KITTENSWAP_ROUTER: Address = address!("4e73E421480a7E0C24fB3c11019254edE194f736");

// --- Batch-2 venues: Fluid DEX / PancakeSwap Infinity / Aero Slipstream ---
// All addresses verified on-chain 2026-12-15 (code existence + live
// enumeration/quote reads; see src/pools/fluid.rs,
// src/pools/pancake_infinity.rs, src/discovery/onchain_slipstream.rs).
/// Fluid DexReservesResolver — same address on Ethereum/Arbitrum/Base/
/// Polygon/BNB (official Instadapp deployments.md). Pool counts at
/// verification: ETH 51, ARB 23, Base 18, Polygon 8, BSC 5.
pub const FLUID_DEX_RESERVES_RESOLVER: Address = address!("05Bd8269A20C472b148246De20E6852091BF16Ff");
/// PancakeSwap Infinity CLPoolManager — same address on BSC + Base.
/// BSC deploy block 47,214,308 (archive getCode binary search).
pub const PANCAKE_INFINITY_CL_POOL_MANAGER: Address = address!("a0FfB9c1CE1Fe56963B0321B32E7A0302114058b");
/// PancakeSwap Infinity CLQuoter — same address on BSC + Base.
pub const PANCAKE_INFINITY_CL_QUOTER: Address = address!("d0737C9762912dD34c3271197E362Aa736Df0926");
/// PancakeSwap Infinity Vault (custody + flash accounting; the execution
/// leg locks it directly instead of routing via UniversalRouter/Permit2) —
/// same address on BSC + Base (official infinity-periphery
/// `script/config/{bsc,base}-mainnet.json`; code present and
/// `isAppRegistered(CLPoolManager) == true` re-verified on-chain
/// 2026-12-15 on both chains).
pub const PANCAKE_INFINITY_VAULT: Address = address!("238a358808379702088667322f80aC48bAd5e6c4");
/// Infinity Vault for `chain`, `None` where Infinity CL is not wired.
pub fn pancake_infinity_vault(chain: Chain) -> Option<Address> {
    match chain {
        Chain::Bsc | Chain::Base => Some(PANCAKE_INFINITY_VAULT),
        _ => None,
    }
}
/// Metric propAMM SDK v1 deployment — identical CREATE2/CREATE3 addresses
/// on every chain (official `@metric.xyz/metric-omm-sdk-v1` 0.9.0
/// `addresses.ts`, cross-checked against the public metadata API fields
/// and on-chain code/quote reads 2026-12-27; see src/pools/metric.rs for
/// the GitBook address-set discrepancy note).
pub const METRIC_FACTORY: Address = address!("2a53833cc95548cf52c7b159110e22D3a9018f32");
pub const METRIC_QUOTER: Address = address!("3A2fAa92eeC77A0Cc435760A710D7cE13F000D7c");
pub const METRIC_SIMPLE_ROUTER: Address = address!("fbE0C77E5Ac02bAd241fd430307478Eb91A8A92B");
pub const METRIC_DATA_PROVIDER: Address = address!("9831026ce8D3C797D629A34D3200195194861116");
pub const BSC_PANCAKE_INFINITY_FROM_BLOCK: u64 = 47_214_308;
/// Conservative pre-launch bound for the Base Infinity Initialize scan
/// (manager has no code at 30M, code at 33M; launched 2025-07-22).
pub const BASE_PANCAKE_INFINITY_FROM_BLOCK: u64 = 30_000_000;
/// Aero Slipstream CLFactory on Ethereum (148 pools at verification;
/// factory deploy block 26,238,245). Aero = unified Aerodrome+Velodrome,
/// launched 2026-10-22 across Ethereum/Base/Arbitrum/OP/Ink/Arc/Robinhood.
pub const ETHEREUM_AERO_CL_FACTORY: Address = address!("f4fd2e6c5b60c5b365cd1b96dd6245e6d60414c2");
/// Aero Slipstream CLFactory on Arbitrum (82 pools; read back from a live
/// WETH/USDC pool's `factory()`, deploy block 516,796,567).
pub const ARBITRUM_AERO_CL_FACTORY: Address = address!("88a60ee77392577c355c0acb2a8d476d5a4ec03a");
/// Aero Slipstream CLFactory on Base (789 pools; deploy block 52,881,649).
/// The legacy Aerodrome factories stay on the subgraph driver.
pub const BASE_AERO_CL_FACTORY: Address = address!("9cb220581b91b0c83223012fe69688b92ad07a76");
/// Aero Slipstream CLFactory on Robinhood Chain (180 pools).
pub const ROBINHOOD_AERO_CL_FACTORY: Address = address!("c63d7338c178e805c544b8f897066bd3bbcbe136");
/// Aero Slipstream CLFactory on Elysium (31 pools).
pub const ELYSIUM_AERO_CL_FACTORY: Address = address!("efd7a089d3057f05189b05f74ffcf30610c42891");
/// Aero (MetaDEX03) Slipstream CLFactory on Ink — the post-merger factory,
/// distinct from the legacy Velodrome superchain leaf factory wired as
/// `velodrome_cl` in INK_CONFIG. Verified on-chain 2026-12-23: the
/// deterministic Aero SwapRouter (`AERO_CL_SWAP_ROUTER`) on Ink returns
/// `factory()` == this address and `WETH9()` == the WETH predeploy, and
/// `allPoolsLength()` = 44. Legacy Slipstream leg is compatible as-is
/// (same CLFactory enumeration + tickSpacing-keyed SwapRouter).
pub const INK_AERO_CL_FACTORY: Address = address!("7660bf2adefc687c22906112ca323d60a00358cf");
/// Velodrome Superchain LeafCLPoolFactory on Unichain (same address on
/// Mode/Lisk/Fraxtal/Metal/Superseed/Ink/Soneium/Swell/Celo per
/// velodrome-finance/superchain-slipstream; 0 pools on Unichain at
/// verification — wired so future pools are picked up).
pub const UNICHAIN_VELODROME_CL_FACTORY: Address = address!("718E46d0962A66942E233760a8bd6038Ce54EdCD");
/// Curve factories on Unichain (official deployments; verified 2026-12-16).
pub const UNICHAIN_CURVE_STABLE_FACTORY: Address = address!("604388Bb1159AFd21eB5191cE22b4DeCdEE2Ae22");
pub const UNICHAIN_CURVE_TWOCRYPTO_FACTORY: Address = address!("c9Fe0C63Af9A39402e8a5514f9c43Af0322b665F");
pub const UNICHAIN_CURVE_TRICRYPTO_FACTORY: Address = address!("5702BDB1Ec244704E3cBBaAE11a0275aE5b07499");
/// Velodrome V2 leaf PoolFactory on Unichain (superchain deterministic,
/// same as Ink; verified 2026-12-16: allPoolsLength=17).
pub const UNICHAIN_VELODROME_V2_FACTORY: Address = address!("31832f2a97Fd20664D76Cc421207669b55CE4BC0");
/// Velodrome leaf router (superchain deterministic; same address on
/// Unichain/Ink/Soneium). Route is {from,to,stable} WITHOUT factory
/// (verified 2026-12-16: getAmountsOut route3 succeeds, route4 reverts;
/// factory() == leaf factory, weth() == WETH predeploy).
pub const VELODROME_LEAF_ROUTER: Address = address!("3a63171DD9BebF4D07BC782FECC7eb0b890C2A45");
/// Aero Slipstream SwapRouter — same deterministic address on Ethereum /
/// Arbitrum / Base / Robinhood (official dromos-labs/metadex-slipstream-
/// public `deployment-addresses/cl-{ethereum,arbitrum,base,robinhood}.json`;
/// constructor args are (clFactory, WETH) per chain). Verified on-chain
/// 2026-12-15 on all four chains: `factory()` returns that chain's Aero
/// CLFactory above, `WETH9()` the chain WETH, and `exactInputSingle`
/// eth_call simulations (state-override funded, no broadcast) succeeded in
/// BOTH directions on a live pool per chain. Elysium's factory also
/// answers at this address (`factory()` == ELYSIUM_AERO_CL_FACTORY,
/// `WETH9()` == WHYPE, verified 2026-12-15) — see the Elysium DexEntry.
pub const AERO_CL_SWAP_ROUTER: Address = address!("9Ee35Bf1bd69a03c6F0393582030fCe8Bb93D418");
/// Legacy Aerodrome Slipstream generations on Base (aerodrome-finance/
/// slipstream README): initial / GaugeCaps / GaugesV3 CLFactory, each with
/// its own single-factory SwapRouter. The Base subgraph mixes pools from
/// all three (plus the Aero factory above), so execution routing is
/// resolved per pool by `factory()` — see `slipstream_router_for_factory`.
pub const BASE_AERO_LEGACY_CL_FACTORY: Address = address!("5e7BB104d84c7CB9B682AaC2F3d509f5F406809A");
pub const BASE_AERO_LEGACY_CL_ROUTER: Address = address!("BE6D8f0d05cC4be24d5167a3eF062215bE6D18a5");
pub const BASE_AERO_GAUGECAPS_CL_FACTORY: Address = address!("aDe65c38CD4849aDBA595a4323a8C7DdfE89716a");
pub const BASE_AERO_GAUGECAPS_CL_ROUTER: Address = address!("cbBb8035cAc7D4B3Ca7aBb74cF7BdF900215Ce0D");
pub const BASE_AERO_GAUGESV3_CL_FACTORY: Address = address!("f8f2eB4940CFE7d13603DDDD87f123820Fc061Ef");
pub const BASE_AERO_GAUGESV3_CL_ROUTER: Address = address!("698Cb2b6dd822994581fEa6eA4Fc755d1363A92F");
/// Legacy Velodrome Slipstream generations on Optimism (velodrome-finance/
/// slipstream README): initial / GaugesV2 CLFactory + SwapRouter. The OP
/// subgraph likewise mixes both generations.
pub const OP_VELO_LEGACY_CL_FACTORY: Address = address!("Cc0bDDB707055e04e497aB22a59c2aF4391cd12F");
pub const OP_VELO_GAUGESV2_CL_FACTORY: Address = address!("e13Dd1fbA721Aa81a1826D9523AC9BC7d260c879");
pub const OP_VELO_GAUGESV2_CL_ROUTER: Address = address!("bA3aEe516399388C779463183d00bB579f5041Ca");

/// Slipstream SwapRouter for a pool's CLFactory on `chain`, or `None` when
/// the factory is unknown/unverified (the execution leg is then skipped —
/// fail closed, never fall back to a sibling factory's router). This is
/// the per-pool resolution the subgraph discovery applies via each pool's
/// on-chain `factory()`; enum-discovered pools carry their DexEntry router
/// directly. Ink/Soneium Slipstream pools are UniswapV3-typed (router on
/// the pool via `with_router` in their DexEntry) and do not use this map.
pub fn slipstream_router_for_factory(chain: Chain, factory: Address) -> Option<Address> {
    match (chain, factory) {
        (Chain::Ethereum, ETHEREUM_AERO_CL_FACTORY)
        | (Chain::Arbitrum, ARBITRUM_AERO_CL_FACTORY)
        | (Chain::Base, BASE_AERO_CL_FACTORY)
        | (Chain::ArcMainnet, ARC_MAINNET_AERO_CL_FACTORY)
        | (Chain::Ink, INK_AERO_CL_FACTORY)
        | (Chain::Robinhood, ROBINHOOD_AERO_CL_FACTORY) => Some(AERO_CL_SWAP_ROUTER),
        (Chain::Base, BASE_AERO_LEGACY_CL_FACTORY) => Some(BASE_AERO_LEGACY_CL_ROUTER),
        (Chain::Base, BASE_AERO_GAUGECAPS_CL_FACTORY) => Some(BASE_AERO_GAUGECAPS_CL_ROUTER),
        (Chain::Base, BASE_AERO_GAUGESV3_CL_FACTORY) => Some(BASE_AERO_GAUGESV3_CL_ROUTER),
        (Chain::Optimism, OP_VELO_LEGACY_CL_FACTORY) => Some(VELODROME_CL_SWAP_ROUTER_OP),
        (Chain::Optimism, OP_VELO_GAUGESV2_CL_FACTORY) => Some(OP_VELO_GAUGESV2_CL_ROUTER),
        _ => None,
    }
}

// --- Ethereum Mainnet ---
pub const ETHEREUM_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Ethereum,
    weth: address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"),
    usdc: address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"),
    usds: Some(address!("dC035D45d973E3EC169d2276DDab16f1e407384F")),
    susds: Some(address!("a3931d71877C0E7a3148CB7Eb4463524FEc27fbD")),
    // Mixed HTTP+WSS defaults (all verified live from Muse's VM on
    // 2026-12-09: eth_chainId over HTTP / WS handshake + eth_chainId over WSS).
    default_rpc_endpoints: &[
        "https://rpc.mevblocker.io",
        "https://ethereum-rpc.publicnode.com",
        "wss://ethereum-rpc.publicnode.com",
        "https://eth.drpc.org",
        "wss://eth.drpc.org",
    ],
    dexes: &[
        // Metric propAMM (oracle-guided bins; metadata API chain 1, on-chain verified).
        DexEntry::metric("metric", METRIC_FACTORY, METRIC_QUOTER, METRIC_SIMPLE_ROUTER, "1"),
        DexEntry::with_env("uniswap_v2", DexFamily::UniswapV2, "A3Np3RQbaBA6oKJgiwDJeo5T3zrYfGHPWFYayMwtNDum", None, "SUBGRAPH_URL"),
        DexEntry::with_env("uniswap_v3", DexFamily::UniswapV3, "5zvR82QoaXYFyDEKLZ9t6v9adgnptxYpKpSbxtgVENFV", None, "V3_SUBGRAPH_URL"),
        // Uniswap V4 via on-chain PoolManager `Initialize` scan (moved
        // on-chain 2026-12-08; the subgraph id DiYPVdyg… remains a one-line
        // revert to the subgraph driver).
        DexEntry::onchain_v4("uniswap_v4", UNISWAP_V4_POOL_MANAGER, ETHEREUM_V4_FROM_BLOCK),
        // SushiSwap — V2 enumerated on-chain (fast); V3 via Messari subgraph.
        // Each carries its own swap router so the execution leg hits Sushi's pool.
        DexEntry::onchain_v2("sushiswap_v2", SUSHISWAP_V2_FACTORY).with_router(SUSHISWAP_V2_ROUTER),
        DexEntry::with_env("sushiswap_v3", DexFamily::UniswapV3Messari, SUSHISWAP_V3_SUBGRAPH_ID, Some(SUSHISWAP_V3_QUOTER_V2), "SUSHI_V3_SUBGRAPH_URL").with_router(SUSHISWAP_V3_ROUTER),
        // Sky + Spark: fixed-rate PSM (USDS/DAI ↔ USDC 1:1) and ERC-4626 savings
        // vault legs (sUSDS↔USDS, sDAI↔DAI). Synthetic — no subgraph/factory.
        // Balancer V2 weighted pools — on-chain Vault `PoolRegistered` scan
        // (GraphQL API fallback; see discovery::balancer).
        DexEntry::balancer("balancer_v2", BALANCER_V2_VAULT, ETHEREUM_BALANCER_FROM_BLOCK),
        DexEntry::linear("linear_mint_redeem"),
        // Curve StableSwap-NG — on-chain factory enumeration (crvUSD/USDe/GHO/…).
        DexEntry::curve_onchain("curve_stableswap_ng", CURVE_STABLE_NG_FACTORY),
        // Curve Tricrypto-NG (CryptoSwap) — WETH/WBTC/USDT/crvUSD volatile pools.
        DexEntry::curve_crypto_onchain("curve_tricrypto_ng", CURVE_TRICRYPTO_NG_FACTORY),
        // Twocrypto-NG incl. FXSwap pools (shared factory, official Curve
        // deployments; FXSwap version v2.1.0d, get_dy/exchange compatible).
        DexEntry::curve_twocrypto_onchain("curve_twocrypto_ng", CURVE_TWOCRYPTO_NG_FACTORY),
        // PancakeSwap V3 (on-chain PoolCreated scan; quoter is Uniswap-compatible)
        // + thin UniswapV2 forks (ShibaSwap, Fraxswap), each with its swap router.
        DexEntry::onchain_v3("pancakeswap_v3", PANCAKESWAP_V3_FACTORY, PANCAKESWAP_V3_QUOTER_V2, PANCAKESWAP_V3_FROM_BLOCK).with_router(PANCAKESWAP_V3_ROUTER),
        DexEntry::onchain_v2("shibaswap", SHIBASWAP_FACTORY).with_router(SHIBASWAP_ROUTER),
        DexEntry::onchain_v2("fraxswap_v2", FRAXSWAP_V2_FACTORY).with_router(FRAXSWAP_V2_ROUTER),
        // Fluid DEX T1 (smart collateral/debt) — resolver enumeration +
        // estimateSwapIn exact quotes; execution via pool swapIn (sentinel 20).
        DexEntry::fluid("fluid_dex", FLUID_DEX_RESERVES_RESOLVER),
        // Aero Slipstream CL (Aerodrome/Velodrome unified deployment) —
        // CLFactory allPools enumeration + verified SwapRouter leg.
        DexEntry::aero_slipstream("aero_slipstream", ETHEREUM_AERO_CL_FACTORY).with_router(AERO_CL_SWAP_ROUTER),
    ],
};

// --- Arbitrum One ---
pub const ARBITRUM_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Arbitrum,
    weth: address!("82aF49447D8a07e3bd95BD0d56f35241523fBab1"),
    usdc: address!("af88d065e77c8cC2239327C5EDb3A432268e5831"),
    usds: None,
    susds: None,
    // Mixed HTTP+WSS defaults (verified live from Muse's VM on 2026-12-09).
    // The previous keyed defaults are GONE: the bundled Alchemy app answers
    // 403 for Arbitrum and the per-chain drpc.live host reset every probe —
    // both replaced by verified public endpoints.
    default_rpc_endpoints: &[
        "https://arb1.arbitrum.io/rpc",
        "https://arbitrum-one-rpc.publicnode.com",
        "wss://arbitrum-one-rpc.publicnode.com",
        "wss://arbitrum-rpc.publicnode.com",
        "https://arbitrum.drpc.org",
        "wss://arbitrum.drpc.org",
    ],
    dexes: &[
        // Metric propAMM (oracle-guided bins; factory enumeration, on-chain verified).
        DexEntry::metric("metric", METRIC_FACTORY, METRIC_QUOTER, METRIC_SIMPLE_ROUTER, ""),
        DexEntry::with_env("uniswap_v3", DexFamily::UniswapV3, "FQ6JYszEKApsBpAmiHesRsd9Ygc6mzmpNRANeVQFYoVX", None, "V3_SUBGRAPH_URL"),
        // Uniswap V4 via on-chain PoolManager `Initialize` scan. The official
        // subgraph deployment (G5TsTKNi…) is unusable — it carries pools whose
        // token0 entity was never created, which nulls the whole discovery
        // query — so discovery moved on-chain 2026-12-08 (the subgraph entry
        // remains a one-line revert if the deployment is ever fixed).
        DexEntry::onchain_v4("uniswap_v4", ARBITRUM_V4_POOL_MANAGER, ARBITRUM_V4_FROM_BLOCK),
        // SushiSwap V2 enumerated on-chain (~33k pairs via `allPairs`).
        DexEntry::onchain_v2("sushiswap_v2", ARB_SUSHISWAP_V2_FACTORY).with_router(ARB_SUSHISWAP_V2_ROUTER),
        // SushiSwap V3 + PancakeSwap V3 via on-chain `PoolCreated` scans
        // (factories/quoters verified on-chain 2026-12-01).
        DexEntry::onchain_v3("sushiswap_v3", ARB_SUSHISWAP_V3_FACTORY, ARB_SUSHISWAP_V3_QUOTER_V2, ARB_SUSHISWAP_V3_FROM_BLOCK),
        DexEntry::onchain_v3("pancakeswap_v3", PANCAKESWAP_V3_FACTORY, PANCAKESWAP_V3_QUOTER_V2, ARB_PANCAKESWAP_V3_FROM_BLOCK).with_router(ARB_PANCAKESWAP_V3_ROUTER),
        // Balancer V2 — canonical Vault, on-chain `PoolRegistered` scan.
        // Wide page: arb1.arbitrum.io accepts a 10M-block getLogs span
        // (measured 2026-12-15; a 10M window answers in ~2-10s), and the
        // scan splits windows that narrower-cap endpoints refuse. At the
        // default 10k page the 224,873 -> head range would be ~53k windows.
        DexEntry::balancer("balancer_v2", BALANCER_V2_VAULT, ARBITRUM_BALANCER_FROM_BLOCK).with_block_page(1_000_000),
        // Trader Joe Liquidity Book V2.2 + V2.1 — index enumeration +
        // reserves value filter (113 / 533 pairs at wiring).
        DexEntry::liquidity_book("traderjoe_lb_v22", LFJ_LB_V22_FACTORY, LFJ_LB_V22_QUOTER)
            .with_router(LFJ_LB_V22_ROUTER),
        DexEntry::liquidity_book("traderjoe_lb_v21", LFJ_LB_V21_FACTORY, LFJ_LB_V21_QUOTER)
            .with_router(LFJ_LB_V21_ROUTER),
        // Fluid DEX T1 + Aero Slipstream CL (see Ethereum notes).
        DexEntry::fluid("fluid_dex", FLUID_DEX_RESERVES_RESOLVER),
        DexEntry::aero_slipstream("aero_slipstream", ARBITRUM_AERO_CL_FACTORY).with_router(AERO_CL_SWAP_ROUTER),
        DexEntry::linear("linear_mint_redeem"),
        // Ramses CL (fee-keyed UniV3 semantics on Arbitrum, verified
        // 2026-12-20: quoter/router factory() match, WETH/USDC quote) +
        // Ramses Solidly V2 (313 pairs, getFee 30/5 in 0.01% units).
        DexEntry::onchain_v3("ramses_v3", ARB_RAMSES_CL_FACTORY, ARB_RAMSES_CL_QUOTER_V2, ARB_RAMSES_CL_FROM_BLOCK)
            .with_router(ARB_RAMSES_CL_ROUTER),
        DexEntry::onchain_solidly("ramses_v2", ARB_RAMSES_V2_FACTORY)
            .with_router(ARB_RAMSES_V2_ROUTER),
        // Curve NG factories — addresses read from Curve's AddressProvider
        // (0x5ffe…5E98, ids 11/12/13) and verified on-chain 2026-12-22:
        // stableswap pool_count=329, twocrypto=144, tricrypto=57.
        DexEntry::curve_onchain("curve_stableswap_ng", ARB_CURVE_STABLE_FACTORY),
        DexEntry::curve_twocrypto_onchain("curve_twocrypto_ng", CURVE_TWOCRYPTO_NG_FACTORY),
        DexEntry::curve_crypto_onchain("curve_tricrypto_ng", ARB_CURVE_TRICRYPTO_FACTORY),
        // Camelot V3 — Algebra CL with direction-dependent dynamic fee
        // (feeZto/feeOtz, ~$1.06M/day). GT enumeration + factory
        // verification. (Camelot AMMv4 is a separate deployment, not
        // this entry.)
        DexEntry::algebra_gt("camelot_v3", "arbitrum/camelot-v3", ARB_CAMELOT_V3_FACTORY, Some(ARB_CAMELOT_V3_QUOTER), AlgebraVariant::DirectionalFee, None)
            .with_router(ARB_CAMELOT_V3_ROUTER),
    ],
};

/// Curve factories on Arbitrum (AddressProvider ids 12/11; twocrypto is the
/// canonical CURVE_TWOCRYPTO_NG_FACTORY). See ARBITRUM_CONFIG note.
pub const ARB_CURVE_STABLE_FACTORY: Address = address!("9af14d26075f142eb3f292d5065eb3faa646167b");
pub const ARB_CURVE_TRICRYPTO_FACTORY: Address = address!("bc0797015fcfc47d9c1856639cae50d0e69fbee8");

pub const ARB_RAMSES_CL_FACTORY: Address = address!("AA2cd7477c451E703f3B9Ba5663334914763edF8");
pub const ARB_RAMSES_CL_QUOTER_V2: Address = address!("AA20EFF7ad2F523590dE6c04918DaAE0904E3b20");
pub const ARB_RAMSES_CL_ROUTER: Address = address!("AA23611badAFB62D37E7295A682D21960ac85A90");
pub const ARB_RAMSES_CL_FROM_BLOCK: u64 = 501_348_256;
pub const ARB_RAMSES_V2_FACTORY: Address = address!("AAA20D08e59F6561f242b08513D36266C5A29415");
pub const ARB_RAMSES_V2_ROUTER: Address = address!("AAA87963EFeB6f7E0a2711F397663105Acb1805e");

// --- Arbitrum DEX addresses (verified on-chain 2026-12-01) ---
/// SushiSwap V2 factory on Arbitrum (Sushi's standard multi-chain deployment;
/// `allPairsLength` = 33,000 at verification time).
pub const ARB_SUSHISWAP_V2_FACTORY: Address = address!("c35DADB65012eC5796536bD9864eD8773aBc74C4");
/// SushiSwap V2 router on Arbitrum (`factory()` -> the factory above).
pub const ARB_SUSHISWAP_V2_ROUTER: Address = address!("1b02dA8Cb0d097eB8D57A175b88c7D8b47997506");
/// SushiSwap V3 factory on Arbitrum.
pub const ARB_SUSHISWAP_V3_FACTORY: Address = address!("1af415a1eba07a4986a52b6f2e7de7003d82231e");
/// SushiSwap V3 QuoterV2 on Arbitrum. Verified: `factory()` -> Sushi V3
/// factory; `quoteExactInputSingle` returns sane quotes (QuoterV2 ABI).
pub const ARB_SUSHISWAP_V3_QUOTER_V2: Address = address!("0524e833ccd057e4d7a296e3aaab9f7675964ce1");
/// First `PoolCreated` block of the Sushi V3 factory (log binary search).
pub const ARB_SUSHISWAP_V3_FROM_BLOCK: u64 = 76_082_155;
/// PancakeSwap V3 SmartRouter on Arbitrum (factory/quoter are the cross-chain
/// canonical `PANCAKESWAP_V3_FACTORY` / `PANCAKESWAP_V3_QUOTER_V2`). Like the
/// Ethereum SmartRouter, its `exactInputSingle` keeps the deadline param.
pub const ARB_PANCAKESWAP_V3_ROUTER: Address = address!("32226588378236Fd0c7c4053999F88aC0e5cAc77");
/// First `PoolCreated` block of the Pancake V3 factory on Arbitrum.
pub const ARB_PANCAKESWAP_V3_FROM_BLOCK: u64 = 101_036_145;

// --- Optimism ---
pub const OPTIMISM_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Optimism,
    weth: address!("4200000000000000000000000000000000000006"),
    usdc: address!("0b2C639c533813f4Aa9D7837CAf62653d097Ff85"),
    usds: None,
    susds: None,
    // Mixed HTTP+WSS endpoints → alloy FallbackLayer load-balances the heavy
    // refresh/validation burst across them and routes around throttled ones.
    // All verified live from Muse's VM on 2026-12-09 (the per-chain
    // drpc.live keyed host reset every probe and was dropped). RPC_URLS (csv)
    // overrides at runtime.
    default_rpc_endpoints: &[
        "https://mainnet.optimism.io",
        "https://optimism-rpc.publicnode.com",
        "wss://optimism-rpc.publicnode.com",
        "https://optimism.drpc.org",
        "wss://optimism.drpc.org",
        "https://op-pokt.nodies.app",
    ],
    dexes: &[
        DexEntry::with_env("uniswap_v3", DexFamily::UniswapV3, "Cghf4LfVqPiFw6fp6Y5X5Ubc8UpmUhSfJL82zwiBFLaj", None, "V3_SUBGRAPH_URL"),
        // Uniswap V4 via on-chain PoolManager `Initialize` scan (moved
        // on-chain 2026-12-08 like Base/Arbitrum; the subgraph id
        // 6RBtsmGU… remains a one-line revert).
        DexEntry::onchain_v4("uniswap_v4", OPTIMISM_V4_POOL_MANAGER, OPTIMISM_V4_FROM_BLOCK),
        DexEntry::with_env("velodrome_slipstream", DexFamily::Slipstream, "BsBDqDf6rJJyxKACZrCHAa8Gaf384cmL2hxfLaDuB8XM", None, "VELODROME_SUBGRAPH_URL"),
        DexEntry::with_env("velodrome_v2", DexFamily::SolidlyV2, "A4Y1A82YhSLTn998BVVELC8eWzhi992k4ZitByvssxqA", None, "VELODROME_V2_SUBGRAPH_URL"),
        // Balancer V2 (incl. Beets pools on the canonical Vault) — on-chain
        // `PoolRegistered` scan from the Vault's first-code block; GraphQL
        // API fallback already maps Optimism (discovery::balancer).
        DexEntry::balancer("balancer_v2", BALANCER_V2_VAULT, OPTIMISM_BALANCER_FROM_BLOCK),
        DexEntry::linear("linear_mint_redeem"),
    ],
};

// --- Base ---
/// Uniswap V3 on Base — canonical QuoterV2 + SwapRouter02 (both verified on-chain
/// to carry code at chainId 0x2105). Used by the Messari-schema V3 discovery for
/// accurate on-chain quotes (the Base V3 subgraph's TVL field is unreliable).
pub const BASE_UNIV3_QUOTER_V2: Address   = address!("3d4e44eb1374240ce5f1b871ab261cd16335b76a");
pub const BASE_UNIV3_SWAP_ROUTER: Address = address!("2626664c2603336e57b271c5c0b26f421741e481");
/// Aerodrome PoolFactory (Solidly vAMM/sAMM) on Base — ~28k pools, enumerated
/// on-chain (no usable subgraph for the basic pools). Cap the scan to the most
/// recent N with SOLIDLY_MAX_POOLS, or the uncapped scan will hammer the RPC.
pub const AERODROME_POOL_FACTORY: Address = address!("420dd381b31aef6683db6b902084cb0ffece40da");

pub const BASE_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Base,
    weth: address!("4200000000000000000000000000000000000006"),
    usdc: address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"),
    usds: None,
    susds: None,
    // The keyed Alchemy app does NOT have Base enabled and base.drpc.live was
    // unresponsive — both removed. Mixed HTTP+WSS public endpoints, all
    // verified live from Muse's VM on 2026-12-09 (eth_chainId=0x2105).
    // RPC_URLS (csv) overrides.
    default_rpc_endpoints: &[
        "https://mainnet.base.org",
        "https://base-rpc.publicnode.com",
        "wss://base-rpc.publicnode.com",
        "https://base.drpc.org",
        "wss://base.drpc.org",
        "https://base.publicnode.com",
    ],
    dexes: &[
        // Metric propAMM (oracle-guided bins; metadata API chain 8453, on-chain verified).
        DexEntry::metric("metric", METRIC_FACTORY, METRIC_QUOTER, METRIC_SIMPLE_ROUTER, "8453"),
        // Aerodrome Slipstream (CL) — ~90% of Base concentrated-liquidity volume.
        // The "Aerodrome Base Full" subgraph uses the Uniswap-V3 schema (no
        // `tickSpacing` field); the Slipstream discovery detects that and falls back
        // to a tickSpacing-less query, defaulting the spacing downstream (only the
        // execution leg consumes it — CL quoting is off-chain from sqrtPrice/liquidity).
        DexEntry::with_env("aerodrome_slipstream", DexFamily::Slipstream, "GENunSHWLBXm59mBSgPzQ8metBEp9YDfdqwFr91Av1UM", None, "VELODROME_SUBGRAPH_URL"),
        // Uniswap V3 on Base — only a Messari-schema subgraph (`liquidityPools`) is
        // queryable on the gateway, so use the Messari family + on-chain QuoterV2 for
        // accurate quotes, and carry SwapRouter02 for the execution leg.
        DexEntry::with_env("uniswap_v3", DexFamily::UniswapV3Messari, "FUbEPQw1oMghy39fwWBFY5fE6MXPXZQtjncQy2cXdrNS", Some(BASE_UNIV3_QUOTER_V2), "V3_SUBGRAPH_URL").with_router(BASE_UNIV3_SWAP_ROUTER),
        // Aerodrome basic (Solidly vAMM/sAMM) — no usable subgraph, so enumerate the
        // PoolFactory on-chain. ~28k pools: SOLIDLY_MAX_POOLS caps the scan to the
        // most-recent N (where meme pairs live). This is where most Base meme
        // liquidity actually sits (the CL subgraph above is blue-chip).
        DexEntry::onchain_solidly("aerodrome_v2", AERODROME_POOL_FACTORY).with_solidly_route_factory(),
        // Uniswap V4 via The Graph (`uniswap-v4-base` subgraph).
        // Uniswap V4 via on-chain PoolManager `Initialize` scan (moved
        // on-chain 2026-12-08 — the subgraph deployment HNCFA9Ty… is correctly
        // identified but its gateway indexer allocation is unhealthy ("bad
        // indexers"), so it returned 0 pools; the subgraph entry remains a
        // one-line revert).
        DexEntry::onchain_v4("uniswap_v4", BASE_V4_POOL_MANAGER, BASE_V4_FROM_BLOCK),
        // PancakeSwap V3 + SushiSwap V3 via on-chain `PoolCreated` scans
        // (factories/quoters verified on-chain 2026-12-01).
        DexEntry::onchain_v3("pancakeswap_v3", PANCAKESWAP_V3_FACTORY, PANCAKESWAP_V3_QUOTER_V2, BASE_PANCAKESWAP_V3_FROM_BLOCK).with_router(BASE_PANCAKESWAP_V3_ROUTER),
        DexEntry::onchain_v3("sushiswap_v3", BASE_SUSHISWAP_V3_FACTORY, BASE_SUSHISWAP_V3_QUOTER_V2, BASE_SUSHISWAP_V3_FROM_BLOCK),
        // Fluid DEX T1 — resolver enumeration + estimateSwapIn quotes.
        DexEntry::fluid("fluid_dex", FLUID_DEX_RESERVES_RESOLVER),
        // Aero Slipstream (new unified factory) — allPools enumeration;
        // engine dedup absorbs overlap with the Aerodrome subgraph set.
        DexEntry::aero_slipstream("aero_slipstream", BASE_AERO_CL_FACTORY).with_router(AERO_CL_SWAP_ROUTER),
        // PancakeSwap Infinity CLAMM — CLPoolManager Initialize scan +
        // CLQuoter exact quotes; execution via Vault lock + CLPoolManager.swap (sentinel 21).
        DexEntry::pancake_infinity("pancakeswap_infinity_cl", PANCAKE_INFINITY_CL_POOL_MANAGER, PANCAKE_INFINITY_CL_QUOTER, BASE_PANCAKE_INFINITY_FROM_BLOCK),
        DexEntry::linear("linear_mint_redeem"),
        // Curve NG factories — AddressProvider ids 12/13/11, verified
        // on-chain 2026-12-27 (stableswap 764 / twocrypto 279 /
        // tricrypto 95 pools). See BASE_CURVE_*_FACTORY notes.
        DexEntry::curve_onchain("curve_stableswap_ng", BASE_CURVE_STABLE_FACTORY),
        DexEntry::curve_twocrypto_onchain("curve_twocrypto_ng", BASE_CURVE_TWOCRYPTO_FACTORY),
        DexEntry::curve_crypto_onchain("curve_tricrypto_ng", BASE_CURVE_TRICRYPTO_FACTORY),
        // NOTE: no Balancer V2 entry on Base — measured 2026-12-27:
        // PoolRegistered scan found 22 registered pools, 0 weighted
        // (discovery models weighted only), so the entry would pay a
        // genesis scan for zero pools. Re-add if weighted pools appear
        // or stable-pool modeling lands.
    ],
};

// --- Base DEX addresses (verified on-chain 2026-12-01) ---
/// PancakeSwap V3 SmartRouter on Base (factory/quoter are the cross-chain
/// canonical `PANCAKESWAP_V3_FACTORY` / `PANCAKESWAP_V3_QUOTER_V2`).
/// Verified: `factory()` -> Pancake V3 factory.
pub const BASE_PANCAKESWAP_V3_ROUTER: Address = address!("678Aa4bF4E210cf2166753e054d5b7c31cc7fa86");
/// Conservative pre-launch bound for the Pancake V3 `PoolCreated` scan
/// (Pancake V3 launched on Base Oct 2023). Exact first-`PoolCreated` block
/// not yet pinned — public Base RPCs refuse old-range `eth_getLogs` from
/// this environment; refine when an archive RPC is available.
pub const BASE_PANCAKESWAP_V3_FROM_BLOCK: u64 = 2_000_000;
/// SushiSwap V3 factory on Base (WETH/USDC pools verified via `getPool`).
pub const BASE_SUSHISWAP_V3_FACTORY: Address = address!("c35DADB65012eC5796536bD9864eD8773aBc74C4");
/// SushiSwap V3 QuoterV2 on Base. Verified: `factory()` -> Sushi V3 factory;
/// `quoteExactInputSingle` returns sane quotes.
pub const BASE_SUSHISWAP_V3_QUOTER_V2: Address = address!("b1e835dc2785b52265711e17fccb0fd018226a6e");
/// Conservative pre-launch bound for the Sushi V3 `PoolCreated` scan
/// (Sushi V3 reached Base in late 2023); see the Pancake note above.
pub const BASE_SUSHISWAP_V3_FROM_BLOCK: u64 = 4_000_000;

// --- ZKsync Era (chain 324) ---
// UniV2-fork factories (verified on-chain: factory() reverse-lookup from live
// WETH/USDC.e pools; each answers allPairsLength()/allPairs() + getReserves()).
// Multicall3 is at the canonical address on ZKsync, so on-chain enumeration works.
// SyncSwap (largest TVL) uses a non-standard vault interface — wired separately.
pub const ZKSYNC_KOI_FACTORY: Address     = address!("40be1cba6c5b47cdf9da7f963b6f761f4c60627d");
pub const ZKSYNC_SPACEFI_FACTORY: Address = address!("0700fb51560cfc8f896b2c812499d17c5b0bf6a7");
pub const ZKSYNC_GEMSWAP_FACTORY: Address = address!("065c8703132f2a38be3d2dbf7be6be455930560c");
// PancakeSwap V3 on ZKsync (UniV3 fork; all addresses verified on-chain by name).
// Discovered via SUBGRAPH (the on-chain PoolCreated scan spans 62M+ blocks and overruns
// public-RPC eth_getLogs limits — unstable: hangs or returns 0). The Graph decentralized
// network hosts "exchange v3 zksync" (standard Uniswap-V3 schema: pools{token0,token1,
// feeTier,...}); same QuoterV2 as Uniswap V3, fee tiers 100/500/2500/10000. Resolved with
// the baked gateway key; override the endpoint with ZKSYNC_PANCAKE_V3_SUBGRAPH if desired.
pub const ZKSYNC_PANCAKESWAP_V3_FACTORY: Address   = address!("1bb72e0cbbea93c08f535fc7856e0338d7f7a8ab");
pub const ZKSYNC_PANCAKESWAP_V3_QUOTER_V2: Address = address!("3d146fce6c1006857750cbe8af44f76a28041ccc");
pub const ZKSYNC_PANCAKESWAP_V3_FROM_BLOCK: u64    = 8_639_214;
// The Graph decentralized-network subgraph id for PancakeSwap V3 on ZKsync Era.
pub const ZKSYNC_PANCAKESWAP_V3_SUBGRAPH_ID: &str  = "3dKr3tYxTuwiRLkU9vPj3MvZeUmeuGgWURbFC72ZBpYY";
// SyncSwap — ZKsync's largest DEX ($23M+). Vault-based; enumerated from its global
// PoolMaster (poolsLength/pools(i)). poolType 1=classic→UniswapV2, 2=stable→Solidly.
pub const ZKSYNC_SYNCSWAP_MASTER: Address = address!("bb05918e9b4ba9fe2c8384d223f0844867909ffb");
// iZiSwap (iZUMi) on ZKsync — a Discretized-Liquidity (point-based CL) AMM, #2 by
// volume on the chain. Discovered via the iZUMi ZKsync subgraph (free Studio
// endpoint; izumi-fork schema pools{tokenX,tokenY,feeTier}); exact amount-out via
// the Quoter (no-limit variant). Factory 0x575Bfc57…6957 (unused — subgraph lists pools).
pub const ZKSYNC_IZISWAP_QUOTER: Address = address!("30c089574551516e5f1169c32c6d429c92bf3cd7");
pub const ZKSYNC_IZUMI_SUBGRAPH: &str = "https://api.studio.thegraph.com/query/24334/izumi-zksync-subgraph/version/latest";
// Maverick V2 on ZKsync — bin AMM. Factory enumeration + MaverickV2Quoter.calculateSwap.
pub const ZKSYNC_MAVERICK_V2_FACTORY: Address = address!("7a6902af768a06bdfab4f076552036bf68d1dc56");
pub const ZKSYNC_MAVERICK_V2_QUOTER: Address  = address!("3e1c4b57c9d9624f2841f07c6328d3c25ca30c79");

pub const ZKSYNC_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Zksync,
    weth: address!("5aea5775959fbc2557cc8789bc1bf90a239d9a91"),
    // USDC.e (bridged) — the unit every listed pool quotes in. Native USDC exists
    // too but the deep liquidity / the cross-DEX dislocations are on USDC.e.
    usdc: address!("3355df6d4c9c3035724fd0e3914de96a5a83aaf4"),
    usds: None,
    susds: None,
    // Mixed HTTP+WSS (verified live from Muse's VM on 2026-12-09).
    default_rpc_endpoints: &[
        "https://mainnet.era.zksync.io",
        "wss://mainnet.era.zksync.io/ws",
        "https://zksync.drpc.org",
        "wss://zksync.drpc.org",
    ],
    dexes: &[
        DexEntry::onchain_v2("koi", ZKSYNC_KOI_FACTORY),
        DexEntry::onchain_v2("spacefi", ZKSYNC_SPACEFI_FACTORY),
        DexEntry::onchain_v2("gemswap", ZKSYNC_GEMSWAP_FACTORY),
        // PancakeSwap V3 via subgraph (UniV3 family + ZKsync QuoterV2). The on-chain
        // PoolCreated scan is unstable on public RPCs (62M-block range), so we use the
        // decentralized-network subgraph; ZKSYNC_PANCAKE_V3_SUBGRAPH overrides the URL.
        DexEntry::with_env("pancakeswap_v3", DexFamily::UniswapV3, ZKSYNC_PANCAKESWAP_V3_SUBGRAPH_ID, Some(ZKSYNC_PANCAKESWAP_V3_QUOTER_V2), "ZKSYNC_PANCAKE_V3_SUBGRAPH"),
        DexEntry::syncswap("syncswap", ZKSYNC_SYNCSWAP_MASTER),
        // iZiSwap (iZUMi DL-AMM, #2 by volume) — subgraph + eth_call Quoter. Custom
        // CL pool type (AnyPool::IziSwap); V3-style virtual reserves for cycle-finding.
        DexEntry::izumi("iziswap", ZKSYNC_IZUMI_SUBGRAPH, ZKSYNC_IZISWAP_QUOTER, "ZKSYNC_IZUMI_SUBGRAPH"),
        // Maverick V2 (bin AMM) — on-chain factory enumeration + calculateSwap Quoter.
        DexEntry::maverick("maverick_v2", ZKSYNC_MAVERICK_V2_FACTORY, ZKSYNC_MAVERICK_V2_QUOTER),
    ],
};

// --- Circle Arc testnet (chain id 5042002, EVM L1) ---
// Plain EVM (alloy/Multicall3/revm all work) — wired like ZKsync's on-chain
// factory venues, NO EraVM caveat. Monitor-only (no execution path). Multicall3
// is at the canonical address. USDC is the native gas token, exposed as a 6-dec
// ERC-20 at 0x3600…0000; EURC (0x89b5…d72a, 6 dec) is the most-traded base.
//
// DEX #1: a UniswapV2 fork (factory verified on-chain — pools answer
// factory()/token0()/token1(), emit standard Sync/Swap). Enumerated via
// allPairsLength/allPairs (no log scan), so V2 discovery is robust.
//
// DEX #2: "Synthra" — a UniswapV3 fork (factory verified on-chain:
// SynthraV3Factory, pools answer factory()/token0()/token1()/fee(), fee tier
// 3000, standard V3 Swap). Its QuoterV2 is UNVERIFIED: the explorer name-search
// surfaces several QuoterV2/SwapRouter contracts but none whose factory() returns
// the Synthra factory, and the factory's deploy era (~block 8.2M) is too deep to
// page the deployer's tx history to. So the quoter is left env-overridable via
// `ARC_V3_QUOTER` (set it to the verified Synthra QuoterV2 to enable exact V3
// quotes; discovery/PoolCreated scan runs regardless).
//
// `eth_getLogs` is capped at a 10k-block range on Arc; `onchain_v3` already pages
// in 10k chunks. The chain head is ~45.7M and the V3 factory deployed at block
// 8_195_415, so a from-deploy scan is ~3.7k windows (slow but correct). For a fast
// partial scan set `V3_FROM_BLOCK=<head-N>` (e.g. head-200000). V2 needs no scan.
// arc_v2 is "AxphaAMMFactory" (verified on Blockscout) — a UniswapV2 fork, NOT
// UnitFlow. arc_v3 is "SynthraV3Factory". UnitFlow is a wholly separate DEX
// (its own V2.5/V3 forks) wired below; no double-wiring.
pub const ARC_V2_FACTORY: Address      = address!("63830a168bba4bdfc7b83e17b462d1ae86f9ce0a");
pub const ARC_V3_FACTORY: Address      = address!("0fb6eeda6e90e90797083861a75d15752a27f59c");
/// SynthraV3Factory deploy block (verified via the factory's creation tx on the
/// Blockscout explorer) — the correct lower bound for the PoolCreated scan.
pub const ARC_V3_FROM_BLOCK: u64       = 8_195_415;
/// Arc USDC — native gas token, ERC-20 interface, **6 decimals** (NOT 18). Base
/// + profit token. The `PROFIT_TOKEN` env can swap in EURC for testing.
pub const ARC_USDC: Address            = address!("3600000000000000000000000000000000000000");
/// Arc EURC (6 decimals) — the most-traded base in the live pools.
pub const ARC_EURC: Address            = address!("89b50855aa3be2f677cd6303cec089b5f319d72a");

// --- Curve on Arc testnet (verified LIVE + active: 2807 StableSwap + 320
// CryptoSwap exchange logs / 10k blocks via on-chain probe) ---
// Both factories enumerate via `pool_count()` + `pool_list(i)` (no event scan,
// so no from_block needed). The exact get_dy gate runs on-chain per pool.
//
// StableSwap-NG factory (verified, Blockscout name "factory"): pools answer
// `coins(i)`/`A()`/int128 `get_dy`; `get_coins(pool)` returns a dynamic
// `address[]` — exactly the shape CurveStableNgFactoryDiscovery reads. The NG
// pools (e.g. 0x269b…fcfe, 0x74d8…25d4, 0x86e5…2474) do NOT expose `factory()`;
// this is the deployer that created them (pool_count() = 0xb70 ≈ 2928 pools).
pub const ARC_CURVE_STABLE_NG_FACTORY: Address = address!("8271e06E5887FE5ba05234f5315c19f3Ec90E8aD");
// CryptoSwap factory (verified: pool 0x05b2…84de's factory() returns it).
// It is **Twocrypto-NG**, not Tricrypto: `get_coins(pool)` returns a fixed
// `address[2]` (2 words, no array header) and `coins(2)` reverts → 2-coin pools.
// pool_count() = 0x20f ≈ 527 pools; crypto get_dy is uint256-indexed.
pub const ARC_CURVE_TWOCRYPTO_NG_FACTORY: Address = address!("e7fbd704b938cb8fe26313c3464d4b7b7348c88c");

// --- UnitFlow Finance on Arc testnet (multi-AMM DEX, app.unitflow.finance) ---
// Distinct from arc_v2 (Axpha) / arc_v3 (Synthra). Addresses from
// docs.unitflow.finance/docs/dev/contracts, each verified on-chain.
//
// V2.5 factory "ArcFlowV25Factory" (verified): standard allPairsLength()/
// allPairs(i) UniV2 enumeration (allPairsLength = 0x63d1 ≈ 25553 pairs).
pub const ARC_UNITFLOW_V2_FACTORY: Address = address!("d67F63A4F26a497b364d1C82e6747Aec8B5743a5");
// V3 factory "UnitFlowV3Factory" (verified): UniV3 fork — feeAmountTickSpacing
// 500→10, 3000→60. Its Quoter (below) is VERIFIED — Quoter.factory() returns
// this factory, so exact V3 quotes are enabled by default (unlike Synthra).
pub const ARC_UNITFLOW_V3_FACTORY: Address = address!("Ab6A8AAb7d490007634ef59d424b5d89688a1971");
// UnitFlow V3 Quoter (verified: factory() == ARC_UNITFLOW_V3_FACTORY).
pub const ARC_UNITFLOW_V3_QUOTER: Address  = address!("121aeB6DEf00F6F67665008CaC1C19805886ed1a");
// UnitFlowV3Factory deploy block (creation tx 0xbb78…b16e on Blockscout) — the
// lower bound for the 10k-paged PoolCreated scan (head ~45.7M → ~1.2k windows).
pub const ARC_UNITFLOW_V3_FROM_BLOCK: u64  = 34_039_102;

pub const ARC_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Arc,
    // Arc has no WETH; USDC (native gas token) is the unit every pool quotes in.
    weth: ARC_USDC,
    usdc: ARC_USDC,
    usds: None,
    susds: None,
    // NOTE (2026-12-09): rpc.testnet.arc.network did not answer a single
    // probe from Muse's VM that day (connection reset on both https and
    // wss, 4 attempts) although it served the November wiring runs. It is
    // the chain's only public endpoint, so it stays as the sole default —
    // flagged here rather than silently presented as verified.
    default_rpc_endpoints: &["https://rpc.testnet.arc.network"],
    dexes: &[
        // UniswapV2 fork — robust on-chain allPairs enumeration (no log scan).
        DexEntry::onchain_v2("arc_v2", ARC_V2_FACTORY),
        // Synthra V3 fork — PoolCreated scan (10k-chunk paged). QuoterV2 UNVERIFIED:
        // supply it via ARC_V3_QUOTER to enable exact V3 quotes. Discovery runs
        // without it; without a quoter the V3 leg is skipped at build_discoveries.
        DexEntry::onchain_v3_env("arc_v3", ARC_V3_FACTORY, None, ARC_V3_FROM_BLOCK, "ARC_V3_QUOTER"),
        // Curve StableSwap-NG — factory enumeration (pool_count/pool_list, no scan).
        // int128 get_dy gate; 2-coin pools only. EURC/USDC/arc-token stable pairs.
        DexEntry::curve_onchain("arc_curve_stableswap_ng", ARC_CURVE_STABLE_NG_FACTORY),
        // Curve Twocrypto-NG (CryptoSwap, 2-coin) — factory enumeration. uint256
        // get_dy gate; emits the single [0,1] crypto pair per pool.
        DexEntry::curve_twocrypto_onchain("arc_curve_twocrypto_ng", ARC_CURVE_TWOCRYPTO_NG_FACTORY),
        // UnitFlow V2.5 fork — on-chain allPairs enumeration (no log scan).
        DexEntry::onchain_v2("unitflow_v2", ARC_UNITFLOW_V2_FACTORY),
        // UnitFlow V3 fork — PoolCreated scan (10k-chunk paged). Quoter VERIFIED
        // (baked default), still overridable via UNITFLOW_V3_QUOTER.
        DexEntry::onchain_v3_env("unitflow_v3", ARC_UNITFLOW_V3_FACTORY, Some(ARC_UNITFLOW_V3_QUOTER), ARC_UNITFLOW_V3_FROM_BLOCK, "UNITFLOW_V3_QUOTER"),
    ],
};

// --- Monad (mainnet, chain id 143, ~400ms blocks, no global public mempool) ---
// Verified addresses: Uniswap V3 (official) + OctoSwap V2/V3 (native). Discovery
// is on-chain (factory enumeration) since no decentralized subgraph IDs are
// published yet. Set WS_RPC_URL=wss://rpc1.monad.xyz (or a keyed endpoint) for the
// event-driven mode — Monad's 400ms blocks make block-driven the right model
// (there is no public mempool to watch for pending-tx MEV).
/// PancakeSwap V3 QuoterV2 on Monad (official docs; verified on-chain
/// 2026-12-13: bytecode 8,331 B, `factory()` = PancakeV3Factory
/// 0x0BFb…1865, live WMON/USDC fee-500 quote returned).
pub const MONAD_PANCAKE_V3_QUOTER_V2: Address = address!("B048Bbc1Ee6b733FFfCFb9e9CeF7375518e25997");
/// OctoSwap V3 (CL) QuoterV2 on Monad (official docs.octo.exchange;
/// verified on-chain 2026-12-13: bytecode 8,314 B, `factory()` = Factory CL
/// 0x30Db…D9CB, live WMON/USDC fee-500 quote returned).
pub const MONAD_OCTOSWAP_V3_QUOTER_V2: Address = address!("F27Ba2b4ee5580Cb2A14FDF98CB981FF0ae149F4");
/// Official Uniswap V3 QuoterV2 on Monad (verified on-chain 2026-12-13:
/// `factory()` = 0x204f…0498, live WMON/USDC quote returned).
pub const MONAD_UNISWAP_V3_QUOTER_V2: Address = address!("661E93cca42AfacB172121EF892830cA3b70F08d");
// V3 factories on Monad — used to verify GeckoTerminal-enumerated pool
// candidates on-chain (`factory()` must match). Each confirmed 2026-12-14
// via the venue quoter's `factory()` and/or a live pool's `factory()`.
pub const MONAD_UNISWAP_V3_FACTORY: Address = address!("204FAca1764B154221e35c0d20aBb3c525710498");
pub const MONAD_PANCAKE_V3_FACTORY: Address = address!("0BFbCF9fa4F9c56B0F40a671Ad40E0805A091865");
pub const MONAD_OCTOSWAP_V3_FACTORY: Address = address!("30Db57a29acf3641dfC3885af2e5F1f5a408d9CB");
// V3 swap routers on Monad — wired per-venue via DexEntry::with_router so
// execution legs hit the pool's own router. Without them the leg falls
// back to the Ethereum-canonical SwapRouter02 0x68b3…45, whose Monad code
// (2,109 B, no factory()/WETH9()) is not a router at all, so every V3 leg
// reverted (measured 2026-12-27: Monad CONFIRM executed 0 across ~5k
// confirms). Each verified on-chain 2026-12-27: factory() matches the
// venue factory above and WETH9() = WMON. Selector probe of the bytecode:
// Uniswap SwapRouter02 and Pancake SmartRouter carry only the
// no-deadline exactInputSingle (0x04e45aaf); OctoSwap Router CL carries
// only the deadline form (0x414bf389) — see is_deadline_v3_router.
/// Official Uniswap SwapRouter02 on Monad (Uniswap deployments docs).
pub const MONAD_UNISWAP_V3_ROUTER: Address = address!("fe31f71c1b106eac32f1a19239c9a9a72ddfb900");
/// PancakeSwap V3 SmartRouter on Monad (MonadScan label; factory() match).
pub const MONAD_PANCAKE_V3_ROUTER: Address = address!("21114915Ac6d5A2e156931e20B20b038dEd0Be7C");
/// OctoSwap Router CL on Monad (official docs.octo.exchange contracts).
pub const MONAD_OCTOSWAP_CL_ROUTER: Address = address!("Bfd2cf709A17c4eEE8DaaF3B96E134408881259e");
pub const MONAD_SWYRL_V3_FACTORY: Address = address!("02a898F85a6984213Ac6d2577ff3406394172abf");
pub const MONAD_PANGOLIN_V3_FACTORY: Address = address!("44805F92db5bb31B54632A55fC4b2b7E885B0e0e");
// Curve on Monad (official docs.curve.finance deployments; verified
// on-chain 2026-12-16: stableswap pool_count=34, twocrypto=13 with a live
// WMON/USDC get_dy, tricrypto=1 whose get_dy reverts — unseeded, the
// discovery get_dy gate skips it). Factory enumeration needs no getLogs,
// which matters on Monad (public RPC caps eth_getLogs at 100 blocks).
pub const MONAD_CURVE_STABLE_FACTORY: Address = address!("8271e06E5887FE5ba05234f5315c19f3Ec90E8aD");
pub const MONAD_CURVE_TWOCRYPTO_FACTORY: Address = address!("e7FBd704B938cB8fe26313C3464D4b7B7348c88C");
pub const MONAD_CURVE_TRICRYPTO_FACTORY: Address = address!("6E28493348446503db04A49621d8e6C9A40015FB");
// OctoSwap Classic (V2) on Monad (official docs.octo.exchange; verified
// 2026-12-16: allPairsLength=67, router.factory() matches, WMON/USDC
// reserves live).
pub const MONAD_OCTOSWAP_V2_FACTORY: Address = address!("Ce104732685B9D7b2F07A09d828F6b19786cdA32");
pub const MONAD_OCTOSWAP_V2_ROUTER: Address = address!("60fd5Aa15Debd5ffdEfB5129FD9FD8A34d80d608");
// LFJ (Trader Joe) V1 on Monad (official docs.lfj.gg; verified 2026-12-16:
// allPairsLength=16, WMON/USDC pair with reserves). LB factory has 78
// pairs but the LBQuoter's official mainnet listing is unconfirmed, so LB
// stays unwired until the quoter source is verified.
pub const MONAD_LFJ_V1_FACTORY: Address = address!("e32D45C2B1c17a0fE0De76f1ebFA7c44B7810034");
/// LFJ V1 router on Monad (developers.lfj.gg; factory()/wNative()
/// verified on-chain 2026-12-16). Standard V2 path router.
pub const MONAD_LFJ_V1_ROUTER: Address = address!("4faCe5b0EF2757Ceb9151D14C036A1135931C70E");

pub const MONAD_V4_POOL_MANAGER: Address = address!("188d586Ddcf52439676Ca21A244753fA19F9Ea8e");
pub const MONAD_V4_QUOTER: Address = address!("a222Dd357A9076d1091Ed6Aa2e16C9742dD26891");
pub const MONAD_V4_STATE_VIEW: Address = address!("77395F3b2E73aE90843717371294fa97cC419D64");
/// First-`Initialize` block of the Monad V4 PoolManager. Kept for a bounded
/// `onchain_v4` scan (see the MONAD_CONFIG entry for why the default route
/// is GeckoTerminal enumeration instead).
pub const MONAD_V4_FROM_BLOCK: u64 = 29_255_895;

pub const MONAD_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Monad,
    weth: address!("3bd359C1119dA7Da1D913D1C4D2B7c461115433A"), // WMON
    usdc: address!("754704Bc059F8C67012fEd69BC8A327a5aafb603"), // native USDC (Circle)
    usds: None,
    susds: None,
    // Mixed HTTP+WSS (verified live from Muse's VM on 2026-12-09).
    default_rpc_endpoints: &[
        "https://rpc1.monad.xyz",
        "wss://rpc1.monad.xyz",
        "https://rpc.monad.xyz",
        "wss://rpc.monad.xyz",
        "https://monad-mainnet.drpc.org",
    ],
    // Discovery: GeckoTerminal pool enumeration + on-chain factory
    // verification (see discovery::geckoterminal_v3). The previous subgraph
    // IDs (pancake 3HDDn1…, swyrl 6PzPWp…, pangolin 4DYq4V…, octo Av8Vjm…)
    // all died with "subgraph not found: no allocations", and eth_getLogs is
    // capped at 100 blocks/request on the public RPC and dRPC free tier
    // (measured 2026-12-14; head ~130.5M), so a PoolCreated scan is ~1M
    // requests — impractical. GeckoTerminal only enumerates candidates;
    // factory/token/fee/decimals are read on-chain.
    dexes: &[
        // Metric propAMM (oracle-guided bins; factory enumeration, on-chain verified).
        DexEntry::metric("metric", METRIC_FACTORY, METRIC_QUOTER, METRIC_SIMPLE_ROUTER, ""),
        // Linear mint/redeem legs: wrapped-native wrap/unwrap
        // (+ Aave aTokens where a Pool is registered).
        DexEntry::linear("linear_mint_redeem"),
        // Quoters verified on-chain 2026-12-13 (bytecode, `factory()` match,
        // live WMON/USDC quoteExactInputSingle). Without them the pool default
        // is the mainnet QuoterV2, whose Monad code is not a quoter, so every
        // V3 validation eth_call fails (same failure as Sepolia pre-PR #51).
        DexEntry::geckoterminal_v3("uniswap_v3", "monad/uniswap-v3-monad", MONAD_UNISWAP_V3_FACTORY, Some(MONAD_UNISWAP_V3_QUOTER_V2)).with_router(MONAD_UNISWAP_V3_ROUTER),
        DexEntry::geckoterminal_v3("pancakeswap_v3", "monad/pancakeswap-v3-monad", MONAD_PANCAKE_V3_FACTORY, Some(MONAD_PANCAKE_V3_QUOTER_V2)).with_router(MONAD_PANCAKE_V3_ROUTER),
        DexEntry::geckoterminal_v3("octoswap_v3", "monad/octoswap-cl", MONAD_OCTOSWAP_V3_FACTORY, Some(MONAD_OCTOSWAP_V3_QUOTER_V2)).with_router(MONAD_OCTOSWAP_CL_ROUTER),
        // Swyrl / Pangolin (Monad) quoters: no official source found
        // 2026-12-13/14, left None (unverifiable) rather than guessed — the
        // registry skips quoter-less entries, so these activate as soon as a
        // verified quoter is wired here.
        DexEntry::geckoterminal_v3("swyrl_v3", "monad/swyrl-cl", MONAD_SWYRL_V3_FACTORY, None),
        DexEntry::geckoterminal_v3("pangolin_v3", "monad/pangolin-v3-monad", MONAD_PANGOLIN_V3_FACTORY, None),
        // Curve factories (enumeration, no getLogs) + V2 forks. Added
        // 2026-12-16 coverage batch; see address comments above.
        DexEntry::curve_onchain("curve_stableswap_ng", MONAD_CURVE_STABLE_FACTORY),
        DexEntry::curve_twocrypto_onchain("curve_twocrypto_ng", MONAD_CURVE_TWOCRYPTO_FACTORY),
        DexEntry::curve_crypto_onchain("curve_tricrypto_ng", MONAD_CURVE_TRICRYPTO_FACTORY),
        DexEntry::onchain_v2("octoswap_v2", MONAD_OCTOSWAP_V2_FACTORY).with_router(MONAD_OCTOSWAP_V2_ROUTER),
        DexEntry::onchain_v2("lfj_v1", MONAD_LFJ_V1_FACTORY).with_router(MONAD_LFJ_V1_ROUTER),
        // Uniswap V4 (official deployments list; PM code 24,009B verified
        // 2026-12-20). NOT an Initialize scan: at the public RPC's
        // 100-block getLogs cap, MONAD_V4_FROM_BLOCK..head (~132M) is
        // ~1.03M windows, which stalled monad-wmon discovery at 0 ticks
        // from the Batch 4 merge (2026-12-20) on VM and Mac. GeckoTerminal
        // enumerates candidates instead (same route as the V3 venues
        // above); each is admitted only when a reconstructed PoolKey
        // hashes to the enumerated PoolId. Measured 2026-12-21: 155/200
        // enumerated pools verified, 98.9% of enumerated reserve USD;
        // hooked/exotic-key pools are skipped (see
        // discovery::geckoterminal_v4). A bounded Initialize scan remains
        // available by switching this entry back to onchain_v4 with
        // V4_FROM_BLOCK / V4_SCAN_MAX_WINDOWS set.
        DexEntry::geckoterminal_v4("uniswap_v4", "monad/uniswap-v4-monad", MONAD_V4_POOL_MANAGER),
    ],
};

// --- Unichain (mainnet, chain id 130, ~1s blocks, OP Stack L2) ---
// Uniswap V2/V3/V4 are all native first-party deployments at the deterministic
// `0x1f9840...0000000{2,3,4}` factory/PoolManager addresses. WETH follows the OP
// Stack predeploy convention. V2/V3 discovery is on-chain (Uniswap factories are
// genesis-pre-deployed here, so `from_block: 0` is correct; the `eth_getLogs`
// chunker handles paging). V4 discovery is left to env override for now.
pub const UNICHAIN_V2_FACTORY: Address      = address!("1f98400000000000000000000000000000000002");
pub const UNICHAIN_V2_ROUTER02: Address     = address!("284f11109359a7e1306c3e447ef14d38400063ff");
pub const UNICHAIN_V3_FACTORY: Address      = address!("1f98400000000000000000000000000000000003");
pub const UNICHAIN_V3_SWAP_ROUTER02: Address = address!("73855d06De49d0fE4A9c42636Ba96c62da12FF9C");
pub const UNICHAIN_V3_QUOTER_V2: Address    = address!("385A5cf5F83e99f7BB2852b6A19C3538b9FA7658");
pub const UNICHAIN_V4_POOL_MANAGER: Address = address!("1f98400000000000000000000000000000000004");
pub const UNICHAIN_V4_QUOTER: Address       = address!("333E3C607b141b18FF6De9F258db6e77fE7491e0");
pub const UNICHAIN_V4_STATE_VIEW: Address   = address!("86e8631A016f9068C3F085faF484eE3F5fdee8f2");

pub const UNICHAIN_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Unichain,
    weth: address!("4200000000000000000000000000000000000006"), // WETH (OP Stack predeploy)
    usdc: address!("078D782b760474a361dDA0AF3839290b0EF57AD6"), // native USDC (Circle)
    usds: None,
    susds: None,
    // Mixed HTTP+WSS endpoints → FallbackLayer load-balances the
    // refresh/validation burst and routes around throttled ones. All verified
    // live from Muse's VM on 2026-12-09. RPC_URLS (csv) overrides at runtime.
    default_rpc_endpoints: &[
        "https://unichain.rpc.pinax.network",
        // Official public RPC (Uniswap-operated).
        "https://mainnet.unichain.org",
        // Verified public endpoints (answer eth_getLogs for incremental refresh).
        "https://unichain-rpc.publicnode.com",
        "wss://unichain-rpc.publicnode.com",
        "https://unichain.gateway.tenderly.co",
        // dRPC public (back-up; may 429 on heavy log scans).
        "https://unichain.drpc.org",
    ],
    dexes: &[
        // Linear mint/redeem legs: wrapped-native wrap/unwrap
        // (+ Aave aTokens where a Pool is registered).
        DexEntry::linear("linear_mint_redeem"),
        // All three Uniswap deployments via The Graph decentralized network
        // (Unichain-specific subgraph ids verified 2026-06, indexed up-to-date,
        // no indexing errors). Subgraph is preferred over on-chain because:
        //   - V2 has ~1.04M pairs; on-chain `allPairs` enumeration is ~5k+
        //     multicall roundtrips and impractical on a public RPC.
        //   - V3 PoolCreated scan from genesis is ~3 min wall clock vs ~3s
        //     for the subgraph query.
        // Each entry carries its execution router so swap legs route through
        // the chain-specific deployment.
        DexEntry::with_env("uniswap_v2", DexFamily::UniswapV2,
            "8vvhJXc9Fi2xpc3wXtRpYrWVYfcxThU973HhBukmFh83", None, "SUBGRAPH_URL")
            .with_router(UNICHAIN_V2_ROUTER02),
        DexEntry::with_env("uniswap_v3", DexFamily::UniswapV3,
            "BCfy6Vw9No3weqVq9NhyGo4FkVCJep1ZN9RMJj5S32fX", Some(UNICHAIN_V3_QUOTER_V2), "V3_SUBGRAPH_URL")
            .with_router(UNICHAIN_V3_SWAP_ROUTER02),
        DexEntry::with_env("uniswap_v4", DexFamily::UniswapV4,
            "EoCvJ5tyMLMJcTnLQwWpjAtPdn74PcrZgzfcT5bYxNBH", None, "V4_SUBGRAPH_URL"),
        // Velodrome Superchain Slipstream (LeafCLPoolFactory) — allPools
        // enumeration; 0 pools at wiring (2026-12-15), future pools are
        // picked up automatically. Execution router NOT wired: the
        // superchain-leaf SwapRouter candidate (Ink's INK_VELODROME_CL_ROUTER
        // address) could not be verified on Unichain 2026-12-15 (public +
        // Alchemy RPCs unreachable from the VM) and with 0 pools there is
        // nothing to simulate against — wire it only after a `factory()`
        // match + swap simulation on a live pool.
        DexEntry::aero_slipstream("velodrome_slipstream", UNICHAIN_VELODROME_CL_FACTORY),
        // Curve on Unichain (official docs.curve.finance deployments;
        // verified on-chain 2026-12-16: stableswap pool_count=30,
        // twocrypto=12, tricrypto=32, live get_dy on sampled pools; empty
        // pools are dropped by the discovery get_dy gate).
        DexEntry::curve_onchain("curve_stableswap_ng", UNICHAIN_CURVE_STABLE_FACTORY),
        DexEntry::curve_twocrypto_onchain("curve_twocrypto_ng", UNICHAIN_CURVE_TWOCRYPTO_FACTORY),
        DexEntry::curve_crypto_onchain("curve_tricrypto_ng", UNICHAIN_CURVE_TRICRYPTO_FACTORY),
        // Velodrome V2 leaf PoolFactory (superchain deterministic address,
        // same as Ink; verified 2026-12-16: allPoolsLength=17,
        // getPool(WETH,USDC,volatile) live). Router not yet verified —
        // discovery/quote only until a factory() match + swap simulation.
        DexEntry::onchain_solidly("velodrome_v2", UNICHAIN_VELODROME_V2_FACTORY).with_router(VELODROME_LEAF_ROUTER),
    ],
};

// --- Polygon ---
pub const POLYGON_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Polygon,
    weth: address!("7ceB23fD6bC0adD59E62ac25578270cFf1b9f619"),
    usdc: address!("3c499c542cEF5E3811e1192ce70d8cC03d5c3359"),
    usds: None,
    susds: None,
    // Mixed HTTP+WSS (verified live from Muse's VM on 2026-12-09). The
    // previous keyed defaults are GONE: the bundled Alchemy app answers 403
    // for Polygon and the per-chain drpc.live host reset every probe.
    default_rpc_endpoints: &[
        // QuickNode public endpoint first: the only public Polygon RPC
        // verified (2026-12-15) to serve archive `eth_getLogs` in 10k-block
        // windows (publicnode demands a personal token for archive ranges,
        // drpc free caps ranges at 100 blocks) — the V4 Initialize scan
        // below needs exactly that.
        "https://rpc-mainnet.matic.quiknode.pro",
        "https://polygon-bor-rpc.publicnode.com",
        "wss://polygon-bor-rpc.publicnode.com",
        "https://polygon.drpc.org",
        "wss://polygon.drpc.org",
    ],
    dexes: &[
        // Metric propAMM (oracle-guided bins; factory enumeration, on-chain verified).
        DexEntry::metric("metric", METRIC_FACTORY, METRIC_QUOTER, METRIC_SIMPLE_ROUTER, ""),
        DexEntry::with_env("uniswap_v3", DexFamily::UniswapV3, "3hCPRGf4z88VC5rsBKU5AA9FBBq5nF3jbKJG7VZCbhjm", None, "V3_SUBGRAPH_URL"),
        // QuickSwap V2 — Polygon's dominant V2. Uniswap V2 itself is not
        // deployed on Polygon; the previous "uniswap_v2" entry carried a
        // placeholder subgraph id ("763927...") and could never return pools.
        // Enumerated on-chain (~137k pairs via `allPairs`).
        DexEntry::onchain_v2("quickswap_v2", POLYGON_QUICKSWAP_V2_FACTORY).with_router(POLYGON_QUICKSWAP_V2_ROUTER),
        // SushiSwap V2 (standard multi-chain factory; ~11k pairs) + V3
        // (factory/quoter verified on-chain 2026-12-01).
        DexEntry::onchain_v2("sushiswap_v2", POLYGON_SUSHISWAP_V2_FACTORY).with_router(POLYGON_SUSHISWAP_V2_ROUTER),
        DexEntry::onchain_v3("sushiswap_v3", POLYGON_SUSHISWAP_V3_FACTORY, POLYGON_SUSHISWAP_V3_QUOTER_V2, POLYGON_SUSHISWAP_V3_FROM_BLOCK),
        // Balancer V2 — canonical Vault, on-chain `PoolRegistered` scan
        // (GraphQL API fallback).
        DexEntry::balancer("balancer_v2", BALANCER_V2_VAULT, POLYGON_BALANCER_FROM_BLOCK),
        // Fluid DEX T1 — resolver enumeration + estimateSwapIn quotes.
        DexEntry::fluid("fluid_dex", FLUID_DEX_RESERVES_RESOLVER),
        DexEntry::linear("linear_mint_redeem"),
        // Uniswap V4 via on-chain PoolManager `Initialize` scan (wired
        // 2026-12-15 once a public archive getLogs endpoint was verified —
        // see the endpoint note above).
        DexEntry::onchain_v4("uniswap_v4", POLYGON_V4_POOL_MANAGER, POLYGON_V4_FROM_BLOCK),
        // QuickSwap V3 — Algebra classic CL (Polygon's main Algebra
        // venue, ~$2.66M/day). GT enumeration + factory verification;
        // dynamic fee read from globalState, exact quotes via quoter.
        DexEntry::algebra_gt("quickswap_v3", "polygon_pos/quickswap_v3", POLYGON_QUICKSWAP_V3_FACTORY, Some(POLYGON_QUICKSWAP_V3_QUOTER), AlgebraVariant::Classic, None)
            .with_router(POLYGON_QUICKSWAP_V3_ROUTER),
        // Ramses CL (RamsesX) — factory verified 2026-12-22 via the top
        // pool's `factory()` (USDC.e/USDC ts=1, fee=14) and archive
        // `eth_getCode` first-code block; GeckoTerminal lists 6 pools
        // (~$1.8M/24h). Quoter/router NOT yet verified (official docs
        // unreachable from the operator VM; the 5 sibling contracts
        // deployed with the factory all revert on both quote selectors),
        // so the quoter comes from POLYGON_RAMSES_QUOTER and the entry is
        // skipped until it is set. TickSpacing-keyed quote ABI expected
        // (Ramses periphery style, as Robinhood/Elysium).
        DexEntry::onchain_v3_env("ramses_v3", POLYGON_RAMSES_CL_FACTORY, None, POLYGON_RAMSES_CL_FROM_BLOCK, "POLYGON_RAMSES_QUOTER")
            .with_quote_by_tick_spacing(),
    ],
};

// --- Polygon DEX addresses (verified on-chain 2026-12-01) ---
/// QuickSwap V2 factory on Polygon (`allPairsLength` = 136,854 at
/// verification time).
pub const POLYGON_QUICKSWAP_V2_FACTORY: Address = address!("5757371414417b8C6CAad45bAeF941aBc7d3Ab32");
/// QuickSwap V2 router (`factory()` -> the factory above, verified).
pub const POLYGON_QUICKSWAP_V2_ROUTER: Address = address!("a5E0829CaCEd8fFDD4De3c43696c57F7D7A678ff");
/// SushiSwap V2 factory on Polygon (Sushi's standard multi-chain deployment;
/// `allPairsLength` = 11,119 at verification time).
pub const POLYGON_SUSHISWAP_V2_FACTORY: Address = address!("c35DADB65012eC5796536bD9864eD8773aBc74C4");
/// SushiSwap V2 router on Polygon (`factory()` -> the factory above).
pub const POLYGON_SUSHISWAP_V2_ROUTER: Address = address!("1b02dA8Cb0d097eB8D57A175b88c7D8b47997506");
/// SushiSwap V3 factory on Polygon (WETH/USDC.e pools verified via `getPool`).
pub const POLYGON_SUSHISWAP_V3_FACTORY: Address = address!("917933899c6a5f8e37f31e19f92cdbff7e8ff0e2");
/// SushiSwap V3 QuoterV2 on Polygon. Verified: `factory()` -> Sushi V3
/// factory; quotes are sane at small size (the WETH/USDC.e pools are thin).
pub const POLYGON_SUSHISWAP_V3_QUOTER_V2: Address = address!("b1e835dc2785b52265711e17fccb0fd018226a6e");
/// Conservative pre-launch bound for the Sushi V3 `PoolCreated` scan
/// (Sushi V3 launched May 2023). The exact first-`PoolCreated` block is not
/// yet pinned — public Polygon RPCs refuse old-range `eth_getLogs` from
/// this environment; refine when an archive RPC is available.
pub const POLYGON_SUSHISWAP_V3_FROM_BLOCK: u64 = 42_000_000;
/// Uniswap V4 PoolManager on Polygon (official deployments page; code
/// 24,009 B verified 2026-12-15, matching the other chains' PoolManagers).
pub const POLYGON_V4_POOL_MANAGER: Address = address!("67366782805870060151383f4bbff9dab53e5cd6");
/// Scan start for Polygon on-chain V4 discovery: the PoolManager's
/// deployment block (archive `eth_getCode`: no code at 66,980,383, code at
/// 66,980,384 — re-verified 2026-12-15). The first `Initialize` is later
/// (none in [deploy, deploy+500k); first observed 69,208,323), so starting
/// at deployment is exact and costs only the empty windows in between.
pub const POLYGON_V4_FROM_BLOCK: u64 = 66_980_384;
/// Ramses CL factory on Polygon (see POLYGON_CONFIG note; deployer
/// 0xaaa5…b9de, same block as 5 sibling contracts, none a quoter).
pub const POLYGON_RAMSES_CL_FACTORY: Address = address!("2bef16a0081565e72100d73cbe19b1bd2d802380");
/// Factory first-code block (archive `eth_getCode` binary search
/// 2026-12-22). PoolCreated scan from here is ~17M blocks / 10k windows
/// on the public QuickNode endpoint — expensive; a GeckoTerminal-seeded
/// variant may be preferable once the quoter is verified.
pub const POLYGON_RAMSES_CL_FROM_BLOCK: u64 = 82_177_771;

// --- Ethereum Sepolia (testnet) ---
pub const SEPOLIA_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Sepolia,
    weth: address!("fff9976782d46cc05630d1f6ebab18b2324d6b14"),
    usdc: address!("1c7d4b196cb0c7b01d743fbc6116a902379c7238"),
    usds: None,
    susds: None,
    // Mixed HTTP+WSS (verified live from Muse's VM on 2026-12-09;
    // sepolia.drpc.org answered 400 and rpc.sepolia.org 404 — both dropped).
    default_rpc_endpoints: &[
        "https://ethereum-sepolia-rpc.publicnode.com",
        "wss://ethereum-sepolia-rpc.publicnode.com",
        "https://sepolia.gateway.tenderly.co",
    ],
    dexes: &[
        // Linear mint/redeem legs: wrapped-native wrap/unwrap
        // (+ Aave aTokens where a Pool is registered).
        DexEntry::linear("linear_mint_redeem"),
        DexEntry::with_env("uniswap_v3", DexFamily::UniswapV3, "2vXTcbEvA3TGTufatwRVUXQjJZDKCHmzZmZKYYXxaeeR", Some(SEPOLIA_UNIV3_QUOTER_V2), "V3_SUBGRAPH_URL"),
        DexEntry::with_env("uniswap_v4", DexFamily::UniswapV4, "7KUyzQckjY261mNAtcBp6yof6Vfxhsge7M4K3CDFopdQ", None, "V4_SUBGRAPH_URL"),
        // Curve Twocrypto-NG is deployed on Sepolia at the same factory address;
        // enumerated on-chain so the engine can route through the seeded
        // USDC/WETH crypto pool (dislocation testing).
        DexEntry::curve_twocrypto_onchain("curve_twocrypto_ng", CURVE_TWOCRYPTO_NG_FACTORY_SEPOLIA),
    ],
};

/// Uniswap V3 QuoterV2 on Ethereum Sepolia (official deployment; verified
/// on-chain 2026-12-13: bytecode present, `factory()` returns the Sepolia
/// V3 factory). Without this the pool default is the mainnet QuoterV2
/// (`UNISWAP_V3_QUOTER_V2`), which has no code on Sepolia, so every V3
/// validation eth_call returns no data and all V3-leg cycles fail validation.
pub const SEPOLIA_UNIV3_QUOTER_V2: Address = address!("Ed1f6473345F45b75F8179591dd5bA1888cf2FB3");

/// Curve Twocrypto-NG factory on Sepolia (same deterministic address pattern;
/// verified on-chain to expose `pool_count`/`pool_list`/`get_coins -> address[2]`).
/// Uniswap V4 PoolManager on Ethereum Sepolia (official deployment;
/// verified on-chain 2026-12-14: 24,009 bytes of code). The mainnet
/// singleton `0x0000...4444` has NO code on Sepolia — PR #48's E2E harness
/// hardcoded it, so its seed/deploy steps could never succeed.
pub const SEPOLIA_V4_POOL_MANAGER: Address = address!("E03A1074c86CFeDd5C142C4F04F1a1536e203543");

pub const CURVE_TWOCRYPTO_NG_FACTORY_SEPOLIA: Address = address!("98EE851a00abeE0d95D08cF4Ca2BdCE32aeaAF7F");

// --- L2 Sepolia testnets + BSC testnet (testnet E2E expansion, 2026-12-14) ---
// Factory/QuoterV2 are the official Uniswap deployments (PancakeSwap V3 on
// BSC testnet); verified on-chain 2026-12-14: quoter.factory() matches the
// factory on every chain, and WETH/USDC pools exist at fee 100/500/3000
// (Base/Arb also 10000). Discovery is on-chain PoolCreated scan; from_block
// is a recent bound (heads are 50M-340M) — override with V3_FROM_BLOCK for a
// deeper scan. V3-only: no V4 venue wired on these testnets yet.
pub const ARBITRUM_SEPOLIA_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::ArbitrumSepolia,
    weth: address!("980B62Da83eFf3D4576C647993b0c1D7faf17c73"),
    usdc: address!("75faf114eafb1BDbe2F0316DF893fd58CE46AA4d"),
    usds: None,
    susds: None,
    default_rpc_endpoints: &["https://arbitrum-sepolia-rpc.publicnode.com"],
    dexes: &[
        DexEntry::onchain_v3("uniswap_v3", address!("248AB79Bbb9bC29bB72f7Cd42F17e054Fc40188e"), address!("2779a0CC1c3e0E44D2542EC3e79e3864Ae93Ef0B"), 330_000_000).with_block_page(50_000),
    ],
};
pub const BASE_SEPOLIA_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::BaseSepolia,
    weth: address!("4200000000000000000000000000000000000006"),
    usdc: address!("036CbD53842c5426634e7929541eC2318f3dCF7e"),
    usds: None,
    susds: None,
    default_rpc_endpoints: &["https://base-sepolia-rpc.publicnode.com"],
    dexes: &[
        DexEntry::onchain_v3("uniswap_v3", address!("4752ba5DBc23f44D87826276BF6Fd6b1C372aD24"), address!("C5290058841028F1614F3A6F0F5816cAd0df5E27"), 65_000_000).with_block_page(50_000),
    ],
};
pub const OPTIMISM_SEPOLIA_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::OptimismSepolia,
    weth: address!("4200000000000000000000000000000000000006"),
    usdc: address!("5fd84259d66Cd46123540766Be93DFE6D43130D7"),
    usds: None,
    susds: None,
    default_rpc_endpoints: &["https://optimism-sepolia-rpc.publicnode.com", "https://sepolia.optimism.io"],
    dexes: &[
        DexEntry::onchain_v3("uniswap_v3", address!("4752ba5DBc23f44D87826276BF6Fd6b1C372aD24"), address!("C5290058841028F1614F3A6F0F5816cAd0df5E27"), 45_000_000).with_block_page(50_000),
    ],
};
pub const BSC_TESTNET_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::BscTestnet,
    // WBNB / testnet USDT (PancakeSwap testnet deployments).
    weth: address!("ae13d989daC2f0dEbFf460aC112a837C89BAa7cd"),
    usdc: address!("eD24FC36d5Ee211Ea25A80239Fb8C4Cfd80f12Ee"),
    usds: None,
    susds: None,
    default_rpc_endpoints: &["https://bsc-testnet-rpc.publicnode.com"],
    dexes: &[
        DexEntry::onchain_v3("pancakeswap_v3", address!("0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865"), address!("bC203d7f83677c7ed3F7acEc959963E7F4ECC5C2"), 140_000_000).with_block_page(10_000),
    ],
};

// --- Avalanche Fuji testnet (chain id 43113, testnet E2E expansion 2026-12-15) ---
// No Uniswap V3/V4 on Fuji (mainnet factory/quoter/singleton addresses have
// no code there, verified 2026-12-15). Live venues are V2 forks: LFJ
// (Trader Joe) V1 factory allPairsLength=4,905, router factory() matches;
// Pangolin V2 factory allPairsLength=4,488. WAVAX/USDC pairs exist on both
// (LFJ test USDC 0xB607...; Pangolin pair is against Circle USDC 0x5425...).
// Execution uses the V4-independent DragonArbExecutor (no V4 PoolManager on
// Fuji), so only the LFJ router is wired as the chain V2 router — Pangolin
// legs would encode the wrong router, hence Pangolin is discovery-only
// until cycle_to_legs carries per-pool routers.
pub const FUJI_WAVAX: Address = address!("d00ae08403B9bbb9124bB305C09058E32C39A48c");
pub const FUJI_USDC: Address = address!("B6076C93701D6a07266c31066B298AeC6dd65c2d");
pub const FUJI_LFJ_V1_FACTORY: Address = address!("F5c7d9733e5f53abCC1695820c4818C59B457C2C");
pub const FUJI_LFJ_V1_ROUTER: Address = address!("d7f655E3376cE2D7A2b08fF01Eb3B1023191A901");
pub const FUJI_PANGOLIN_V2_FACTORY: Address = address!("E4A575550C2b460d2307b82dCd7aFe84AD1484dd");
pub const AVALANCHE_FUJI_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::AvalancheFuji,
    weth: FUJI_WAVAX,
    usdc: FUJI_USDC,
    usds: None,
    susds: None,
    default_rpc_endpoints: &[
        "https://api.avax-test.network/ext/bc/C/rpc",
        "https://avalanche-fuji-c-chain-rpc.publicnode.com",
    ],
    dexes: &[
        DexEntry::onchain_v2("traderjoe_v1", FUJI_LFJ_V1_FACTORY).with_router(FUJI_LFJ_V1_ROUTER),
        DexEntry::onchain_v2("pangolin_v2", FUJI_PANGOLIN_V2_FACTORY),
    ],
};

/// Testnet chain ids where E2E_TESTNET execution is allowed. Mainnet ids are
/// deliberately absent: the harness must never broadcast on mainnet.
pub fn is_testnet_chain(chain: Chain) -> bool {
    matches!(chain, Chain::Sepolia | Chain::ArbitrumSepolia | Chain::BaseSepolia | Chain::OptimismSepolia | Chain::BscTestnet | Chain::AvalancheFuji | Chain::KaiaKairos | Chain::KavaTestnet | Chain::TempoTestnet | Chain::Arc)
}
pub fn testnet_chain_id(chain: Chain) -> Option<u64> {
    match chain {
        Chain::Sepolia => Some(11155111),
        Chain::ArbitrumSepolia => Some(421614),
        Chain::BaseSepolia => Some(84532),
        Chain::OptimismSepolia => Some(11155420),
        Chain::BscTestnet => Some(97),
        Chain::AvalancheFuji => Some(43113),
        _ => None,
    }
}

// --- Kaia mainnet (formerly Klaytn; chain id 8217) ---
// DragonSwap (PancakeSwap V2/V3 fork) is the dominant DEX. Its subgraph has no
// indexer allocations on The Graph gateway, so its `dexes` use on-chain factory
// enumeration (see registry DiscoverySource::OnchainFactory) rather than a
// subgraph id. WKAIA reports symbol "WKLAY" on-chain (pre-rename) but is the
// canonical wrapped native. Addresses verified against the Kaia public RPC and
// the dragon-swap-klaytn/dragon-smart-contracts `deployments/cypress.json`.
pub const KAIA_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Kaia,
    weth: address!("19Aac5f612f524B754CA7e7c41cbFa2E981A4432"), // WKAIA (canonical wrapped native)
    usdc: address!("608792Deb376CCE1c9FA4D0E6B7b44f507CfFa6A"), // USDC (DragonSwap whitelist)
    usds: None,
    susds: None,
    // Mixed HTTP+WSS (verified live from Muse's VM on 2026-12-09;
    // rpc.ankr.com/kaia answered 403 — dropped).
    default_rpc_endpoints: &[
        "https://public-en.node.kaia.io",
        "wss://public-en.node.kaia.io/ws",
        "https://klaytn.drpc.org",
    ],
    // DragonSwap V2/V3 (PancakeSwap forks) via on-chain factory enumeration —
    // Kaia's subgraph has no indexer allocations. V3 scan starts at the factory
    // deploy block (145_315_248, binary-searched on-chain).
    dexes: &[
        DexEntry::onchain_v2("dragonswap_v2", DRAGONSWAP_V2_FACTORY),
        DexEntry::onchain_v3("dragonswap_v3", DRAGONSWAP_V3_FACTORY, DRAGONSWAP_V3_QUOTER_V2, 145_315_248),
        DexEntry::klayswap("klayswap", KLAYSWAP_FACTORY),
    ],
};

// --- Kaia Kairos testnet (formerly Baobab; chain id 1001) ---
// DragonSwap V2 is deployed at the SAME addresses as mainnet (factory present,
// ~6 dust test pairs). V3 factory is NOT at the mainnet address on Kairos, and
// KLAYswap is absent — so Kairos runs DragonSwap V2 only. Wrapped native
// (WKAIA-testnet) read from the V2 Router's WETH(). Used for execution testing.
pub const KAIA_KAIROS_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::KaiaKairos,
    weth: address!("043c471bEe060e00A56CcD02c0Ca286808a5A436"), // WKAIA (Kairos testnet)
    usdc: address!("043c471bEe060e00A56CcD02c0Ca286808a5A436"), // no canonical testnet USDC; reuse wrapped native
    usds: None,
    susds: None,
    // Mixed HTTP+WSS (verified live from Muse's VM on 2026-12-09;
    // rpc.ankr.com/kaia_testnet answered 403 — dropped).
    default_rpc_endpoints: &[
        "https://public-en-kairos.node.kaia.io",
        "wss://public-en-kairos.node.kaia.io/ws",
    ],
    dexes: &[
        DexEntry::onchain_v2("dragonswap_v2", DRAGONSWAP_V2_FACTORY),
    ],
};

// --- Kava EVM mainnet (chain id 2222) ---
// Kinetix Finance (Uniswap V2/V3 fork) is the main spot DEX; addresses from
// kinetixfi/v3-deploy-scripts. Equilibre (Solidly/ve(3,3) fork) is the other
// live DEX — added once an on-chain Solidly discovery exists. Discovery is
// on-chain factory enumeration (subgraph availability unconfirmed).
// NOTE: WKAVA + the V3 deploy block are pending on-chain verification.
pub const KAVA_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Kava,
    weth: address!("c86c7C0eFbd6A49B35E8714C5f59D99De09A225b"), // WKAVA (verified: symbol "WKAVA")
    usdc: address!("fa9343c3897324496a05fc75abed6bac29f8a40f"), // axlUSDC (6-dec; verified via Equilibre pairs)
    usds: None,
    susds: None,
    // Mixed HTTP+WSS (verified live from Muse's VM on 2026-12-09).
    default_rpc_endpoints: &[
        "https://evm.kava.io",
        "https://kava-evm.publicnode.com",
        "wss://kava-evm.publicnode.com",
        "https://rpc.ankr.com/kava_evm",
        "https://kava.drpc.org",
    ],
    dexes: &[
        DexEntry::onchain_v2("kinetix_v2", KINETIX_V2_FACTORY),
        // from_block 0 = scan from genesis. The Kava public RPC prunes historical
        // state (getCode/getLogs over old blocks return empty), so the deploy
        // block can't be binary-searched here; 0 is correct but slow on cold
        // start (cached after). Set the real deploy block via kavascan for speed.
        DexEntry::onchain_v3("kinetix_v3", KINETIX_V3_FACTORY, KINETIX_V3_QUOTER_V2, 0),
        DexEntry::onchain_solidly("equilibre", EQUILIBRE_FACTORY),
    ],
};

// --- Kava EVM testnet (chain id 2221) ---
// Skeleton: DEX deployments on Kava testnet are unverified, so `dexes` is empty
// until confirmed on-chain. Used for execution testing once an executor is
// deployed there.
pub const KAVA_TESTNET_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::KavaTestnet,
    weth: address!("c86c7C0eFbd6A49B35E8714C5f59D99De09A225b"), // TODO: verify testnet WKAVA
    usdc: address!("c86c7C0eFbd6A49B35E8714C5f59D99De09A225b"),
    usds: None,
    susds: None,
    default_rpc_endpoints: &["https://evm.testnet.kava.io"],
    dexes: &[],
};

// --- Tempo mainnet (Stripe/Paradigm payments L1; chain id 4217) ---
// Uniswap V2/V3 (deployed at launch) via on-chain factory enumeration — reuses
// the existing infra. Tempo has NO native gas token (gas paid in TIP-20
// stablecoins, tx type 0x54), so the loop anchors at pathUSD, and EXECUTION
// needs a fee-token adaptation (the standard EIP-1559 broadcast won't work).
// Addresses verified on-chain (V2 factory = 25 pairs, V3 factory/QuoterV2/router,
// Multicall3, pathUSD/WETH9 all present).
pub const TEMPO_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Tempo,
    weth: address!("20C0000000000000000000000000000000000000"), // pathUSD (quote token; arb anchor — Tempo has no ETH)
    usdc: address!("20C0000000000000000000000000000000000000"), // pathUSD
    usds: None,
    susds: None,
    // Mixed HTTP+WSS (verified live from Muse's VM on 2026-12-09).
    default_rpc_endpoints: &[
        "https://rpc.tempo.xyz",
        "wss://rpc.tempo.xyz",
    ],
    dexes: &[
        DexEntry::onchain_v2("uniswap_v2", TEMPO_UNIV2_FACTORY),
        DexEntry::onchain_v3("uniswap_v3", TEMPO_UNIV3_FACTORY, TEMPO_UNIV3_QUOTER_V2, 0),
    ],
};

// --- Tempo Moderato testnet (chain id 42431) ---
pub const TEMPO_TESTNET_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::TempoTestnet,
    weth: address!("20C0000000000000000000000000000000000000"),
    usdc: address!("20C0000000000000000000000000000000000000"),
    usds: None,
    susds: None,
    // Mixed HTTP+WSS (verified live from Muse's VM on 2026-12-09).
    default_rpc_endpoints: &[
        "https://rpc.moderato.tempo.xyz",
        "wss://rpc.moderato.tempo.xyz",
    ],
    dexes: &[], // verify testnet DEX deployments on-chain before wiring
};

// --- Osmosis mainnet (Cosmos SDK app-chain; chain id `osmosis-1`) ---
//
// Cosmos chain — NOT EVM. Pools are GAMM weighted-product AMMs read over the
// LCD (REST) API; there is no Multicall3, no swap router, and no Uniswap-style
// quoter. The `weth`/`usdc` Address fields are unused for Cosmos discovery
// (which keys tokens on `TokenId::cosmos(denom)`); they are set to the zero
// address as placeholders. The base/profit token is `uosmo` — resolved at the
// engine layer as `TokenId::cosmos("uosmo")`. `default_rpc_endpoints[0]` holds
// the LCD base URL (env-overridable via `OSMOSIS_LCD`); `dexes` is empty because
// Cosmos discovery is dispatched on `Chain::kind() == Cosmos`, not via the
// EVM `DexEntry`/`build_discoveries` registry.
pub const OSMOSIS_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Osmosis,
    weth: Address::ZERO,
    usdc: Address::ZERO,
    usds: None,
    susds: None,
    default_rpc_endpoints: &["https://lcd.osmosis.zone"],
    dexes: &[],
};

// --- Neutron mainnet (Cosmos SDK app-chain; chain id `neutron-1`) ---
//
// Cosmos chain — NOT EVM. The DEX is Astroport (a CosmWasm contract suite) read
// over the LCD (REST) API via CosmWasm smart queries against the Astroport
// factory; there is no Multicall3, no swap router, and no Uniswap-style quoter.
// The `weth`/`usdc` Address fields are unused for Cosmos discovery (which keys
// tokens on `TokenId::cosmos(denom)`); they are zeroed placeholders. The
// base/profit token is `untrn` — resolved at the engine layer as
// `TokenId::cosmos("untrn")`. `default_rpc_endpoints[0]` holds the LCD base URL
// (env-overridable via `NEUTRON_LCD`); `dexes` is empty because Cosmos
// discovery dispatches on `Chain::kind() == Cosmos`, not the EVM `DexEntry`
// registry. The default LCD is publicnode: it tolerates the Astroport
// discovery's CosmWasm query burst, whereas polkachu (`neutron-api.polkachu.com`)
// sustained-rate-limits it with HTTP 429 and `rest-kralum.neutron-1.neutron.org`
// times out. Raise `ASTROPORT_MAX_POOLS` past its default with a dedicated LCD.
pub const NEUTRON_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Neutron,
    weth: Address::ZERO,
    usdc: Address::ZERO,
    usds: None,
    susds: None,
    default_rpc_endpoints: &["https://neutron-rest.publicnode.com"],
    dexes: &[],
};

// --- Robinhood Chain mainnet (Arbitrum Orbit L2; chain id 4663, ETH gas) ---
// Launched 2026-07-01 with Uniswap v2/v3/v4 live from day one. The Graph has
// NO subgraphs for this chain (Substreams only), so discovery is on-chain
// factory enumeration, wired like Kaia/Tempo — no subgraph ids involved.
//
// Every address below is from Uniswap's official deployment docs
// (developers.uniswap.org v2/v3 deployment pages + governance proposal #99)
// and was verified against the chain's public RPC on 2026-11-27:
//   - V2 factory `allPairsLength()` = 155,781; V2 router `factory()`/`WETH()`
//     return the factory / aeWETH below.
//   - V3 QuoterV2 `factory()` returns the V3 factory; `getPool(WETH, USDG,
//     500)` returns the live pool 0x69Bf…8d9a.
//   - V3 SwapRouter02 and the V4 PoolManager carry code. V4 discovery is
//     wired on-chain (Initialize scan) since 2026-12-15 — no Graph subgraph
//     exists here, and none is needed.
// The chain's primary dollar quote is USDG (Paxos Global Dollar, 6 dec), which
// fills the `usdc` slot (cf. Tempo's pathUSD filling both slots).
pub const ROBINHOOD_WETH: Address = address!("0Bd7D308f8E1639FAb988df18A8011f41EAcAD73"); // aeWETH (Arbitrum-bridged WETH)
pub const ROBINHOOD_USDG: Address = address!("5fc5360D0400a0Fd4f2af552ADD042D716F1d168"); // USDG (6 dec)
pub const ROBINHOOD_UNIV2_FACTORY: Address = address!("8bceaa40b9acdfaedf85adf4ff01f5ad6517937f");
pub const ROBINHOOD_UNIV2_ROUTER: Address = address!("89e5db8b5aa49aa85ac63f691524311aeb649eba");
pub const ROBINHOOD_UNIV3_FACTORY: Address = address!("1f7d7550b1b028f7571e69a784071f0205fd2efa");
pub const ROBINHOOD_UNIV3_QUOTER_V2: Address = address!("33e885ed0ec9bf04ecfb19341582aadcb4c8a9e7");
pub const ROBINHOOD_UNIV3_SWAP_ROUTER: Address = address!("caf681a66d020601342297493863e78c959e5cb2");
pub const ROBINHOOD_V4_POOL_MANAGER: Address = address!("8366a39cc670b4001a1121b8f6a443a643e40951");
/// Scan start for Robinhood on-chain V4 discovery. The public RPC is
/// non-archive (`eth_getCode` at old blocks errors "historical state is not
/// available"), so the PoolManager deploy block is unverifiable; archive
/// `eth_getLogs` DOES answer, and a full 10k-window scan of [0, 1,010,000)
/// (2026-12-15) found the first `Initialize` at block 921,559 with no
/// earlier pool. Scanning from 0 is exact and costs only ~92 empty windows
/// against a ~13.8k-window full scan. `V4_FROM_BLOCK` bounds it for fast
/// partial scans.
pub const ROBINHOOD_V4_FROM_BLOCK: u64 = 0;
// Goo Exchange — permissionless Uniswap V3 fork for tokenized stocks, live
// 2026-09-26 (factory deploy block 73,266,708). Addresses from the official
// docs (goo.exchange/docs) and verified on-chain 2026-12-14: quoter/router
// `factory()` both return the factory below, `getPool(WETH, GOO, 10000)`
// returns the documented main pool 0x841f…d1e7, and QuoterV2 quotes both
// directions (0.001 WETH -> 947.48 GOO; 1,000 GOO -> 0.001034 WETH, i.e.
// round-trip loss within 2x the 1% fee). Pools are CREATE2 children of a
// separate pool deployer, but PoolCreated log discovery is unaffected.
// Non-standard fee tiers exist (0.25%/0.9%/10%/20%); discovery reads the
// fee from each PoolCreated event, so no tier list is hard-coded here.
// L3/L4 execution test not yet done — wiring + L1/L2 only.
pub const ROBINHOOD_GOO_FACTORY: Address = address!("221A6239E40709792b0d4bdc140fA36158CD41C7");
pub const ROBINHOOD_GOO_QUOTER_V2: Address = address!("c50FFD91B3876bB28557fCd419Bf7405f68a11Eb");
pub const ROBINHOOD_GOO_SWAP_ROUTER: Address = address!("16E5Ec75431AccB65bFcC7aEfFC1d2aeB44069b0");
pub const ROBINHOOD_GOO_FROM_BLOCK: u64 = 73_266_708;

pub const ROBINHOOD_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Robinhood,
    weth: ROBINHOOD_WETH,
    usdc: ROBINHOOD_USDG,
    usds: None,
    susds: None,
    // Public RPC only (rate-limited, per Robinhood docs "not recommended for
    // production"). RPC_URLS (csv) overrides at runtime — point it at a keyed
    // Alchemy/Chainstack/QuickNode endpoint for heavy scans. HTTP only: the
    // wss:// variant rejected the WS handshake (400) on 2026-12-09, so no
    // public WSS default exists for this chain.
    default_rpc_endpoints: &["https://rpc.mainnet.chain.robinhood.com"],
    dexes: &[
        // Metric propAMM (oracle-guided bins; metadata API chain 4663, on-chain verified).
        DexEntry::metric("metric", METRIC_FACTORY, METRIC_QUOTER, METRIC_SIMPLE_ROUTER, "4663"),
        // Uniswap V2 — on-chain allPairs enumeration (no log scan). 155k pairs
        // at wiring time: ONCHAIN_V2_MAX_POOLS caps to the newest N.
        DexEntry::onchain_v2("uniswap_v2", ROBINHOOD_UNIV2_FACTORY).with_router(ROBINHOOD_UNIV2_ROUTER),
        // Uniswap V3 — on-chain PoolCreated scan + verified QuoterV2.
        // TODO(robinhood-v3-from-block): the factory deploy block is UNVERIFIED
        // (the public RPC is non-archive and both explorers block automated
        // reads), so from_block = 0 (scan from genesis — correct, but ~12.4k
        // 10k-block windows at the 2026-11-27 head of ~124.2M). Set
        // V3_FROM_BLOCK for a fast partial scan; replace 0 with the real
        // deploy block once verified on an archive endpoint.
        DexEntry::onchain_v3("uniswap_v3", ROBINHOOD_UNIV3_FACTORY, ROBINHOOD_UNIV3_QUOTER_V2, 0),
        // Goo Exchange — Uni V3 fork (see constants above); PoolCreated scan
        // from its verified factory deploy block.
        DexEntry::onchain_v3("goo_exchange", ROBINHOOD_GOO_FACTORY, ROBINHOOD_GOO_QUOTER_V2, ROBINHOOD_GOO_FROM_BLOCK)
            .with_router(ROBINHOOD_GOO_SWAP_ROUTER),
        // Aero Slipstream CL — CLFactory allPools enumeration.
        DexEntry::aero_slipstream("aero_slipstream", ROBINHOOD_AERO_CL_FACTORY).with_router(AERO_CL_SWAP_ROUTER),
        // Uniswap V4 — on-chain PoolManager `Initialize` scan (see
        // ROBINHOOD_V4_FROM_BLOCK). This also surfaces Fables' hooked pools;
        // delta-overriding hooks are skipped unless V4_INCLUDE_HOOKED is set.
        DexEntry::onchain_v4("uniswap_v4", ROBINHOOD_V4_POOL_MANAGER, ROBINHOOD_V4_FROM_BLOCK),
        // Ramses CL — standard PoolCreated event, tickSpacing-keyed quoter
        // (verified 2026-12-22: factory getPool(WETH,USDG,ts) live for
        // ts 1/5/10/50, quoter quotes both directions at ts 1/5/50; the
        // ts-10 pool has zero liquidity and its quote reverts). ~674 pools
        // from the first PoolCreated at block 16,079,383 (2M-window log
        // scan); the public RPC accepts 500k-block getLogs windows.
        // Router execution leg NOT yet fork-verified (factory() reverts on
        // quoter/router, Ramses periphery style).
        DexEntry::onchain_v3("ramses_v3", ROBINHOOD_RAMSES_CL_FACTORY, ROBINHOOD_RAMSES_CL_QUOTER_V2, ROBINHOOD_RAMSES_CL_FROM_BLOCK)
            .with_quote_by_tick_spacing()
            .with_router(ROBINHOOD_RAMSES_CL_ROUTER)
            .with_block_page(500_000),
    ],
};

/// Ramses CL on Robinhood Chain (factory/quoter/router cross-checked
/// on-chain 2026-12-22; see ROBINHOOD_CONFIG note).
pub const ROBINHOOD_RAMSES_CL_FACTORY: Address = address!("e0c4ceb92d08ca985bb70fe0a22feb121a9854a8");
pub const ROBINHOOD_RAMSES_CL_QUOTER_V2: Address = address!("4730e03eb4a58a5e20244062d5f9a99bcf5770a6");
pub const ROBINHOOD_RAMSES_CL_ROUTER: Address = address!("fcbbe2af83f94e7e2a9c35a535b3a04719afd2ae");
pub const ROBINHOOD_RAMSES_CL_FROM_BLOCK: u64 = 16_000_000;

// --- Elysium mainnet (Kinetiq Hyperliquid L2; chain id 99901, HYPE gas) ---
// Launched 2026-11-09 as an Arbitrum Orbit chain settling to HyperEVM, with
// Uniswap v2/v3/v4 live from 2026-11-11. The Graph has NO subgraphs for this
// chain, so discovery is on-chain factory enumeration, wired like Robinhood.
//
// Every address below is from Uniswap's official deployment docs
// (developers.uniswap.org v3/v2 deployment pages + deployments.json,
// generated 2026-11-09) and was verified against the chain's public RPC on
// 2026-11-30:
//   - V2 factory `allPairsLength()` = 91; V2 router `WETH()` returns WHYPE.
//   - V3 factory creation block 256,055 (Blockscout contract-creation API);
//     V2 factory 256,053. QuoterV2 has code.
//   - V3 `getPool(WHYPE, USDC, {100,500,3000,10000})` is empty — no direct
//     WHYPE/USDC V3 pool; the V2 `getPair(WHYPE, USDC)` pair exists
//     (0x10f964b6…), so WHYPE↔USDC routes through V2.
//   - V4 PoolManager carries code; V4 discovery is wired on-chain
//     (Initialize scan) since 2026-12-15.
//   - Ramses V3 (factory 0x29cd8852…, deploy block 61,399) IS wired below:
//     QuoterV2 0xAdAe7544… verified 2026-12-07 — its constructor's deployer
//     (0x71775Fee…) points at the Ramses factory, and on-chain quotes work
//     (0.001 WHYPE → 0.061988 USDC via tickSpacing key 50). Ramses' quoter
//     keys pools by tickSpacing, NOT fee: its `quoteExactInputSingle` takes
//     `(address,address,uint256,int24,uint160)`, so the entry below uses
//     `with_quote_by_tick_spacing()`; the pool fee is dynamic (WHYPE/USDC:
//     creation fee 3000, live fee 350 — refreshed into `fee_ppm`).
//   - Aero CLFactory (0xefd7a089…, Slipstream factory, deploy block
//     1,947,859) is wired since 2026-12-15 via on-chain allPools
//     enumeration (31 pools; local CL closed-form quoting needs no Quoter).
//     The only `CLQuoter` (0xAFFd2FcE…) on the chain is an Infinity-type
//     quoter for a CLPoolManager (0x6D072123…), NOT for CLFactory pools —
//     do NOT wire it as Aero's quoter. No CL SwapRouter is configured, so
//     Aero legs are detection/validation only.
// The chain's dollar quote is canonical bridged USDC (6 dec, from the official
// bridge docs); WHYPE (18 dec) fills the `weth` slot.
pub const ELYSIUM_WHYPE: Address = address!("bA876237B0F021A6c6D852d6c26E107997cC5E81");
pub const ELYSIUM_USDC: Address = address!("b47c4C8F73F009CC0C0d3f92B388d13E293F0B65");
pub const ELYSIUM_UNIV2_FACTORY: Address = address!("BbBcC62853a5fA27b93d6Bab3E6F7ce841E25Df2");
pub const ELYSIUM_UNIV2_ROUTER: Address = address!("E783DE89a7F0408687f051e3E6D0BEb62719EbAd");
pub const ELYSIUM_UNIV3_FACTORY: Address = address!("1707327F626496A7b5b3872e7E4d2879Df7d7a9f");
pub const ELYSIUM_UNIV3_QUOTER_V2: Address = address!("204FAca1764B154221e35c0d20aBb3c525710498");
pub const ELYSIUM_UNIV3_SWAP_ROUTER: Address = address!("2d01411773c8C24805306E89A41F7855C3c4Fe65");
pub const ELYSIUM_V4_POOL_MANAGER: Address = address!("E2e105d3F7209A9DA11f83cCf3E7398a753823F1");
/// Scan start for Elysium on-chain V4 discovery: the PoolManager's
/// deployment block (archive `eth_getCode` binary search, 2026-12-15;
/// first `Initialize` at 265,295, inside the deploy window).
pub const ELYSIUM_V4_FROM_BLOCK: u64 = 256_083;
pub const ELYSIUM_UNIV3_FROM_BLOCK: u64 = 256_055;
// Ramses V3 on Elysium (verified 2026-12-07; see the header comment above).
pub const ELYSIUM_RAMSES_V3_FACTORY: Address = address!("29cd8852FF040CfE74fb20277A121eD1293AFb41");
pub const ELYSIUM_RAMSES_V3_QUOTER_V2: Address = address!("AdAe75447D112cfC401C952744de3E6d32456465");
pub const ELYSIUM_RAMSES_V3_FROM_BLOCK: u64 = 61_399;

pub const ELYSIUM_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Elysium,
    weth: ELYSIUM_WHYPE,
    usdc: ELYSIUM_USDC,
    usds: None,
    susds: None,
    // Public RPC (Conduit-operated). RPC_URLS (csv) overrides at runtime.
    // HTTP only: the wss:// variant answered 401 to the WS handshake on
    // 2026-12-09, so no public WSS default exists for this chain.
    default_rpc_endpoints: &["https://rpc.elysium.kinetiq.xyz"],
    dexes: &[
        // Metric propAMM (oracle-guided bins; factory enumeration, on-chain verified).
        DexEntry::metric("metric", METRIC_FACTORY, METRIC_QUOTER, METRIC_SIMPLE_ROUTER, ""),
        // Uniswap V2 — on-chain allPairs enumeration. Only 91 pairs at wiring
        // time, so no cap pressure.
        DexEntry::onchain_v2("uniswap_v2", ELYSIUM_UNIV2_FACTORY).with_router(ELYSIUM_UNIV2_ROUTER),
        // Uniswap V3 — on-chain PoolCreated scan from the verified factory
        // deploy block + verified QuoterV2.
        DexEntry::onchain_v3("uniswap_v3", ELYSIUM_UNIV3_FACTORY, ELYSIUM_UNIV3_QUOTER_V2, ELYSIUM_UNIV3_FROM_BLOCK),
        // Ramses V3 — standard Uni V3 PoolCreated event, so the same on-chain
        // discovery works; quoter keys pools by tickSpacing (see header
        // comment), hence `with_quote_by_tick_spacing()`.
        DexEntry::onchain_v3("ramses_v3", ELYSIUM_RAMSES_V3_FACTORY, ELYSIUM_RAMSES_V3_QUOTER_V2, ELYSIUM_RAMSES_V3_FROM_BLOCK)
            .with_quote_by_tick_spacing(),
        // Aero Slipstream CL — CLFactory allPools enumeration (31 pools at
        // wiring). No quoter needed: Slipstream quoting is the local CL
        // closed form. Execution router NOT wired yet: AERO_CL_SWAP_ROUTER
        // answers on Elysium with `factory()` == ELYSIUM_AERO_CL_FACTORY and
        // `WETH9()` == WHYPE (verified 2026-12-15), but the exactInputSingle
        // simulation could not be completed — the public RPC stopped
        // answering mid-verification. Add `.with_router(AERO_CL_SWAP_ROUTER)`
        // once a both-directions eth_call sim passes on a live pool.
        DexEntry::aero_slipstream("aero_slipstream", ELYSIUM_AERO_CL_FACTORY),
        // Uniswap V4 — on-chain PoolManager `Initialize` scan. Elysium's
        // DEX volume is mostly V4, so this is the chain's main venue.
        DexEntry::onchain_v4("uniswap_v4", ELYSIUM_V4_POOL_MANAGER, ELYSIUM_V4_FROM_BLOCK),
    ],
};

// --- HyperEVM mainnet (Hyperliquid EVM; chain id 999, HYPE gas) ---
// AMM volume is concentrated in Project X (~$53M/day at wiring), nest and
// KittenSwap (both Algebra — NOT modelled, no leg type), HyperSwap V3/V2
// and Ramses V3. The official RPC allows 100 req/min/IP, is latest-state
// only and caps `eth_getLogs` ranges (1,000 blocks measured 2026-12-22),
// so V3 discovery is GeckoTerminal enumeration + on-chain `factory()`
// verification (the Monad pattern), never a PoolCreated scan. V2 is
// factory enumeration (allPairs, no logs).
//
// Addresses verified on-chain 2026-12-22 (code present + factory()/WETH9()
// cross-checks + live quotes; sources: HyperSwap docs contracts pages,
// Uniswap official HyperEVM deployment docs, PerpMe integration docs for
// Project X — which publishes no docs of its own — and explorer labels
// for Ramses):
//   - WHYPE 0x5555…5555 (18 dec) fills the weth slot; native USDC
//     0xb88339CB… (6 dec) the usdc slot.
//   - HyperSwap V2: 3,357 pairs. Camelot-style: per-pair
//     token0/1FeePercent (300 = 0.3% on every sampled pair incl.
//     WHYPE/USDC, so the V2 model's fixed 0.3% holds on samples; the
//     factory owner can reconfigure per pair — revm validation is exact
//     regardless). Its router has NO stock swapExactTokensForTokens:
//     only the SupportingFeeOnTransfer form with a referrer arg
//     (selector-verified in bytecode), hence the Camelot V2 leg
//     (Dragon Kind 14 / sentinel 25, referrer = 0).
//   - HyperSwap V3 + SwapRouter02 (no-deadline exactInputSingle,
//     selector-verified) + QuoterV2 (live WHYPE/USDC quote OK; that
//     pool's active liquidity was 0 at wiring — venue is long-tail).
//   - Project X: V3 fork, fee tiers 100..20000 (WHYPE/USDC live at
//     100/500/1000/3000/10000/20000; 500 is the deep pool). Classic
//     SwapRouter (deadline-form exactInputSingle, selector-verified +
//     'AS' revert probe) — see `is_deadline_v3_router`. QuoterV2
//     factory()/WETH9() cross-check + both-direction quotes OK.
//   - Uniswap V3: official deployment; no WHYPE/USDC pool at any
//     standard tier at wiring (quoter reverts), long-tail only.
//   - Ramses V3: tickSpacing-keyed `getPool` (WHYPE/USDC ts=5 live,
//     dynamic fee), same semantics as Elysium. Quoter/router NOT yet
//     identified (no official address page found; deterministic
//     Ramses quoter addresses from other chains carry no code here),
//     so the entry is quoter-less and skipped until wired — pools are
//     NOT in the simulation set yet. Do not guess an address.
pub const HYPEREVM_WHYPE: Address = address!("5555555555555555555555555555555555555555");
pub const HYPEREVM_USDC: Address = address!("b88339CB7199b77E23DB6E890353E22632Ba630f");
pub const HYPEREVM_HYPERSWAP_V2_FACTORY: Address = address!("724412C00059bf7d6ee7d4a1d0D5cd4de3ea1C48");
pub const HYPEREVM_HYPERSWAP_V2_ROUTER: Address = address!("b4a9C4e6Ea8E2191d2FA5B380452a634Fb21240A");
pub const HYPEREVM_HYPERSWAP_V3_FACTORY: Address = address!("B1c0fa0B789320044A6F623cFe5eBda9562602E3");
pub const HYPEREVM_HYPERSWAP_V3_QUOTER_V2: Address = address!("03A918028f22D9E1473B7959C927AD7425A45C7C");
pub const HYPEREVM_HYPERSWAP_SWAP_ROUTER02: Address = address!("6D99e7f6747AF2cDbB5164b6DD50e40D4fDe1e77");
pub const HYPEREVM_PROJECTX_V3_FACTORY: Address = address!("Ff7B3e8C00e57ea31477c32A5B52a58Eea47b072");
pub const HYPEREVM_PROJECTX_V3_QUOTER_V2: Address = address!("239F11a7A3E08f2B8110D4CA9F6B95d4c8865258");
pub const HYPEREVM_PROJECTX_SWAP_ROUTER: Address = address!("1EbDFC75FfE3ba3de61E7138a3E8706aC841Af9B");
pub const HYPEREVM_UNIV3_FACTORY: Address = address!("f0db7b58379503491d857dB50AC9ece64c653918");
pub const HYPEREVM_UNIV3_QUOTER_V2: Address = address!("7DfD4F31be6814D2906BDE155c3e1B146EAc1468");
pub const HYPEREVM_UNIV3_SWAP_ROUTER02: Address = address!("7AdF4701AbCDBc5Dcf5Cb58B526f897e048F0D11");
pub const HYPEREVM_RAMSES_V3_FACTORY: Address = address!("07E60782535752be279929e2DFfDd136Db2e6b45");

pub const HYPEREVM_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::HyperEvm,
    weth: HYPEREVM_WHYPE,
    usdc: HYPEREVM_USDC,
    usds: None,
    susds: None,
    // dRPC first (archive + WS; the official endpoint is 100 req/min and
    // latest-state only, which breaks revm fork reads at a past block).
    // RPC_URLS (csv) overrides at runtime.
    default_rpc_endpoints: &[
        "https://hyperliquid.drpc.org",
        "wss://hyperliquid.drpc.org",
        "https://rpc.hyperliquid.xyz/evm",
        "https://rpc.hypurrscan.io",
        "https://rpc.purroofgroup.com",
    ],
    dexes: &[
        // Metric propAMM (oracle-guided bins; factory enumeration, on-chain verified).
        DexEntry::metric("metric", METRIC_FACTORY, METRIC_QUOTER, METRIC_SIMPLE_ROUTER, ""),
        // Project X — the chain's main AMM venue. GeckoTerminal
        // enumeration + factory verification; deadline-form router.
        DexEntry::geckoterminal_v3("project_x", "hyperevm/project-x", HYPEREVM_PROJECTX_V3_FACTORY, Some(HYPEREVM_PROJECTX_V3_QUOTER_V2))
            .with_router(HYPEREVM_PROJECTX_SWAP_ROUTER),
        // HyperSwap V3 — GeckoTerminal enumeration + factory verification.
        DexEntry::geckoterminal_v3("hyperswap_v3", "hyperevm/hyperswap-v3", HYPEREVM_HYPERSWAP_V3_FACTORY, Some(HYPEREVM_HYPERSWAP_V3_QUOTER_V2))
            .with_router(HYPEREVM_HYPERSWAP_SWAP_ROUTER02),
        // HyperSwap V2 — on-chain allPairs enumeration (3,357 pairs at
        // wiring; ONCHAIN_V2_MAX_POOLS caps to the newest N). Camelot
        // router form — see header comment.
        DexEntry::onchain_v2("hyperswap_v2", HYPEREVM_HYPERSWAP_V2_FACTORY)
            .with_router(HYPEREVM_HYPERSWAP_V2_ROUTER),
        // nest + KittenSwap — Algebra Integral CL venues (combined TVL
        // ~$21.8M at wiring). Both GT-enumerated + factory-verified;
        // nest periphery has no deployer param, KittenSwap's carries
        // deployer = address(0). NOTE: GT slug is kittenswap-algebra;
        // kittenswap-v3 is the deprecated slot0-style CL, not Algebra.
        DexEntry::algebra_gt("nest", "hyperevm/nest", HYPEREVM_NEST_FACTORY, Some(HYPEREVM_NEST_QUOTER_V2), AlgebraVariant::Integral, None)
            .with_router(HYPEREVM_NEST_ROUTER),
        DexEntry::algebra_gt("kittenswap_algebra", "hyperevm/kittenswap-algebra", HYPEREVM_KITTENSWAP_FACTORY, Some(HYPEREVM_KITTENSWAP_QUOTER_V2), AlgebraVariant::Integral, Some(Address::ZERO))
            .with_router(HYPEREVM_KITTENSWAP_ROUTER),
        // Uniswap V3 — official deployment, long-tail on this chain.
        // GeckoTerminal lists NO uniswap dex for hyperevm (dexes list
        // checked 2026-12-22; both slug guesses 404) and no WHYPE/USDC
        // pool exists at any standard tier, so there is no enumeration
        // path yet: quoter-less = skipped, row documents the venue.
        // QuoterV2/SwapRouter02 constants above are verified for when a
        // discovery path (seeded pools / indexer) is wired.
        DexEntry::geckoterminal_v3("uniswap_v3", "hyperevm/uniswap-v3-hyperevm", HYPEREVM_UNIV3_FACTORY, None)
            .with_router(HYPEREVM_UNIV3_SWAP_ROUTER02),
        // Ramses V3 — quoter/router unidentified (see header comment):
        // quoter-less entries are skipped by the registry, so this row
        // documents the venue without simulating it. Wire the quoter
        // (+ router, tickSpacing semantics) once verified on-chain.
        DexEntry::geckoterminal_v3("ramses_v3", "hyperevm/ramses-v3-hyperevm", HYPEREVM_RAMSES_V3_FACTORY, None)
            .with_quote_by_tick_spacing(),
    ],
};

// --- Circle Arc mainnet (EVM L1; chain id 5042, native USDC gas, 18 dec) ---
// Public mainnet launched 2026-09-16 with Uniswap v2/v3/v4 live from day one.
// This is a SEPARATE variant from `Chain::Arc` (the public testnet, chain id
// 5042002, with its own Synthra/Curve/UnitFlow venues) — do not conflate them.
//
// Every address below is from Uniswap's official sources (deployments.json,
// generated 2026-11-09, + governance proposal #102, executed 2026-10-05) and
// was verified against the mainnet public RPC on 2026-11-30:
//   - V2 factory `allPairsLength()` = 890; V3 factory `owner()` returns the
//     V3_OPEN_FEE_ADAPTER from proposal #102; QuoterV2 `factory()` returns the
//     V3 factory; SwapRouter02 / V2Router02 / V4 PoolManager all carry code.
//   - V3 factory deploy block 1,948,019 (binary-searched via `eth_getCode`;
//     ArcScan's API sits behind Cloudflare and could not be queried directly).
// The native gas token is USDC (18 decimals, precompile
// 0x3600…0000), so it fills BOTH the `weth` and `usdc` slots, exactly like the
// Arc testnet config.
pub const ARC_MAINNET_UNIV2_FACTORY: Address = address!("89e5DB8B5aA49aA85AC63f691524311AEB649eba");
pub const ARC_MAINNET_UNIV2_ROUTER: Address = address!("1f7d7550B1b028f7571E69A784071F0205FD2EfA");
pub const ARC_MAINNET_UNIV3_FACTORY: Address = address!("f0db7b58379503491d857dB50AC9ece64c653918");
pub const ARC_MAINNET_UNIV3_QUOTER_V2: Address = address!("7DfD4F31be6814D2906BDE155c3e1B146EAc1468");
pub const ARC_MAINNET_UNIV3_SWAP_ROUTER: Address = address!("53BF6B0684Ec7eF91e1387Da3D1a1769bC5A6F77");
pub const ARC_MAINNET_V4_POOL_MANAGER: Address = address!("8366a39CC670B4001A1121B8F6A443A643e40951");
/// Scan start for Arc-mainnet on-chain V4 discovery: the PoolManager's
/// deployment block (archive `eth_getCode` binary search, 2026-12-15; no
/// `Initialize` in the deploy window or the sampled windows after it —
/// V4 pool creation on Arc is sparse, but live Swap logs confirm pools
/// exist and trade).
pub const ARC_MAINNET_V4_FROM_BLOCK: u64 = 1_948_056;
pub const ARC_MAINNET_UNIV3_FROM_BLOCK: u64 = 1_948_019;
/// AchSwap V2/V3 on Arc mainnet (venue-watch 2026-12-21). Addresses from
/// AchSwap's official docs (docs.achswap.app/technical/contract-addresses,
/// updated 2026-12-16), verified on-chain via rpc.mainnet.arc.io the same
/// day: V2 factory `allPairsLength()` = 6, V2 router `factory()` matches,
/// V3 QuoterV2/SwapRouter `factory()` both return the V3 factory, and
/// `getPool(USDC, EURC, {100,500,3000,100000})` / `getPool(USDC, cirBTC,
/// {3000,10000})` are live. Flagship liquidity is dust-scale (USDC/EURC
/// V3 fee-500 pool held ~40 USDC / ~39 EURC at verification; a 1,000-USDC
/// quote returned only ~37 EURC), so this is long-tail coverage, not a
/// depth venue. The V3 SwapRouter is the legacy deadline-required
/// interface (Dragon Kind 1, see `is_deadline_v3_router`); the pool swap
/// callback selector differs from Uniswap's (0x0e380b8a vs 0xfa461e33 per
/// AchSwap's adapter table), which only matters pool->router, so routing
/// through AchSwap's own SwapRouter keeps the callback consistent.
pub const ARC_MAINNET_ACHSWAP_V2_FACTORY: Address = address!("b0C2B0acb9c13079dDd871eDaF43Aabf6e88C530");
pub const ARC_MAINNET_ACHSWAP_V2_ROUTER: Address = address!("52FE40c00530db2e43d01652f903870571A14AFD");
pub const ARC_MAINNET_ACHSWAP_V3_FACTORY: Address = address!("aE54BF4C8078BaAAf7e17f8e01659Ea470a989FC");
pub const ARC_MAINNET_ACHSWAP_V3_QUOTER_V2: Address = address!("659Da32F3F10566bDB6B55Ad84c182f1D00Ba058");
/// AchSwap V3 SwapRouter (legacy deadline interface, official docs;
/// `factory()` re-verified on-chain 2026-12-21).
pub const ARC_MAINNET_ACHSWAP_V3_ROUTER: Address = address!("EA0129203FBB99ebEea3f78B2d05b924f17FB556");
/// AchSwap V3 factory deploy block (archive `eth_getCode` binary search,
/// 2026-12-21).
pub const ARC_MAINNET_ACHSWAP_V3_FROM_BLOCK: u64 = 18_669_886;
/// Aero Slipstream CLFactory on Arc mainnet (venue-watch 2026-12-21; the
/// 2026-10 Aero deployment's main Arc factory per AchSwap's configured-
/// factories table). Verified on-chain: `allPoolsLength()` = 14 and the
/// deterministic Aero SwapRouter (`AERO_CL_SWAP_ROUTER`) carries code on
/// Arc with `factory()` returning this factory. Two earlier Arc Aero
/// factories (35 and 1 pools) exist but have no verified router, so they
/// stay unwired for now.
pub const ARC_MAINNET_AERO_CL_FACTORY: Address = address!("7F83235643181E440433400a027618Cd50879751");

pub const ARC_MAINNET_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::ArcMainnet,
    weth: ARC_USDC,
    usdc: ARC_USDC,
    usds: None,
    susds: None,
    // Public RPC, HTTP+WSS (both verified live from Muse's VM on
    // 2026-12-09). RPC_URLS (csv) overrides at runtime.
    default_rpc_endpoints: &[
        "https://rpc.mainnet.arc.io",
        "wss://rpc.mainnet.arc.io",
    ],
    dexes: &[
        // Uniswap V2 — on-chain allPairs enumeration (890 pairs at wiring).
        DexEntry::onchain_v2("uniswap_v2", ARC_MAINNET_UNIV2_FACTORY).with_router(ARC_MAINNET_UNIV2_ROUTER),
        // Uniswap V3 — on-chain PoolCreated scan from the verified factory
        // deploy block + verified QuoterV2.
        DexEntry::onchain_v3("uniswap_v3", ARC_MAINNET_UNIV3_FACTORY, ARC_MAINNET_UNIV3_QUOTER_V2, ARC_MAINNET_UNIV3_FROM_BLOCK),
        // Uniswap V4 — on-chain PoolManager `Initialize` scan.
        DexEntry::onchain_v4("uniswap_v4", ARC_MAINNET_V4_POOL_MANAGER, ARC_MAINNET_V4_FROM_BLOCK),
        // AchSwap V2 — on-chain allPairs enumeration (6 pairs at wiring).
        DexEntry::onchain_v2("achswap_v2", ARC_MAINNET_ACHSWAP_V2_FACTORY).with_router(ARC_MAINNET_ACHSWAP_V2_ROUTER),
        // AchSwap V3 — on-chain PoolCreated scan from the verified factory
        // deploy block + verified QuoterV2, execution via its own legacy
        // deadline SwapRouter (see the constant's note).
        // block_page 5,000: rpc.mainnet.arc.io rejects 10,000-block
        // eth_getLogs ranges ("requested range too large", measured
        // 2026-12-21; 5,000 works), so the default page discovers 0 pools.
        DexEntry::onchain_v3("achswap_v3", ARC_MAINNET_ACHSWAP_V3_FACTORY, ARC_MAINNET_ACHSWAP_V3_QUOTER_V2, ARC_MAINNET_ACHSWAP_V3_FROM_BLOCK).with_router(ARC_MAINNET_ACHSWAP_V3_ROUTER).with_block_page(5_000),
        // Aero Slipstream CL — CLFactory allPools enumeration (14 pools at
        // wiring), deterministic Aero SwapRouter verified on Arc.
        DexEntry::aero_slipstream("aero_slipstream", ARC_MAINNET_AERO_CL_FACTORY).with_router(AERO_CL_SWAP_ROUTER),
    ],
};

// --- BNB Smart Chain mainnet (chain id 56, BNB gas) ---
// The largest chain not previously wired (DefiLlama TVL ~$4.25B on
// 2026-12-01). PancakeSwap is the dominant venue; Uniswap v3/v4 and
// SushiSwap v2 are also live.
//
// Every address below was verified against the chain's public RPC on
// 2026-12-01/02 (bsc-dataseed.bnbchain.org / bsc-rpc.publicnode.com):
//   - Pancake V2 factory `allPairsLength()` = 3,840,897; router `factory()`
//     and `WETH()` return the factory / WBNB below.
//   - Pancake V3 (cross-chain canonical factory/quoter): `getPool(WBNB,
//     USDC, {100,500,2500})` all live; QuoterV2 `factory()` matches and
//     quotes 1 WBNB ≈ 566.18 USDC (fee 500). SmartRouter carries code.
//   - Uniswap V3 factory `getPool(WBNB, USDC, 500)` live; its QuoterV2
//     `factory()` returns the factory and quotes 1 WBNB ≈ 554.10 USDC.
//   - SushiSwap V2 factory `allPairsLength()` = 3,169; router `factory()`
//     matches (Sushi's standard multi-chain deployment).
//   - Uniswap V4 PoolManager carries code (24,009 bytes). V4 discovery is
//     subgraph-based; the ID is the cross-referenced community deployment
//     (`uniswap-v4-bnb` family), but the gateway's indexer allocation for
//     it was unhealthy at wiring time ("bad indexers: indexing_error") —
//     same failure class as Base's V4 deployment, i.e. upstream, not wiring.
// Note: BSC USDC has 18 decimals (unlike the 6-dec USDC on most chains);
// discovery reads decimals on-chain, so this needs no special handling.
// The V3 from_blocks are conservative lower bounds from the launch dates
// (Uni V3: 2023-03; Pancake V3: 2023-04) — the public RPCs reject the wide
// eth_getLogs ranges a deploy-block binary search needs ("limit
// exceeded"). Set V3_FROM_BLOCK for a fast partial scan.
pub const BSC_WBNB: Address = address!("bb4CdB9CBd36B01bD1cBaEBF2De08d9173bc095c");
pub const BSC_USDC: Address = address!("8AC76a51cc950d9822D68b83fE1Ad97B32Cd580d"); // 18 decimals on BSC
pub const BSC_PANCAKESWAP_V2_FACTORY: Address = address!("cA143Ce32Fe78f1f7019d7d551a6402fC5350c73");
pub const BSC_PANCAKESWAP_V2_ROUTER: Address = address!("10ED43C718714eb63d5aA57B78B54704E256024E");
pub const BSC_PANCAKESWAP_V3_ROUTER: Address = address!("13f4EA83D0bd40E75C8222255bc855a974568Dd4"); // SmartRouter
pub const BSC_PANCAKESWAP_V3_FROM_BLOCK: u64 = 26_000_000;
pub const BSC_UNIV3_FACTORY: Address = address!("dB1d10011AD0Ff90774D0C6Bb92e5C5c8b4461F7");
pub const BSC_UNIV3_QUOTER_V2: Address = address!("78D78E420Da98ad378D7799bE8f4AF69033EB077");
pub const BSC_UNIV3_FROM_BLOCK: u64 = 25_000_000;
pub const BSC_SUSHISWAP_V2_FACTORY: Address = address!("c35DADB65012eC5796536bD9864eD8773aBc74C4");
pub const BSC_SUSHISWAP_V2_ROUTER: Address = address!("1b02dA8Cb0d097eB8D57A175b88c7D8b47997506");
pub const BSC_V4_POOL_MANAGER: Address = address!("28e2ea090877bf75740558f6bfb36a5ffee9e9df");

pub const BSC_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Bsc,
    weth: BSC_WBNB,
    usdc: BSC_USDC,
    usds: None,
    susds: None,
    // Public RPCs only (flaky under load from some networks), mixed
    // HTTP+WSS — all verified live from Muse's VM on 2026-12-09. RPC_URLS
    // (csv) overrides at runtime — point it at a keyed endpoint for heavy
    // scans.
    default_rpc_endpoints: &[
        "https://bsc-dataseed.bnbchain.org",
        "https://bsc-dataseed1.bnbchain.org",
        "https://bsc-rpc.publicnode.com",
        "wss://bsc-rpc.publicnode.com",
        "https://bsc.drpc.org",
        "wss://bsc.drpc.org",
    ],
    dexes: &[
        // Metric propAMM (oracle-guided bins; metadata API chain 56, on-chain verified).
        DexEntry::metric("metric", METRIC_FACTORY, METRIC_QUOTER, METRIC_SIMPLE_ROUTER, "56"),
        // Linear mint/redeem legs: wrapped-native wrap/unwrap
        // (+ Aave aTokens where a Pool is registered).
        DexEntry::linear("linear_mint_redeem"),
        // PancakeSwap V2 — on-chain allPairs enumeration. ~3.84M pairs at
        // wiring time: ONCHAIN_V2_MAX_POOLS caps to the newest N.
        DexEntry::onchain_v2("pancakeswap_v2", BSC_PANCAKESWAP_V2_FACTORY).with_router(BSC_PANCAKESWAP_V2_ROUTER),
        // PancakeSwap V3 — on-chain PoolCreated scan; factory/quoter are the
        // cross-chain canonical pair, SmartRouter verified to carry code.
        DexEntry::onchain_v3("pancakeswap_v3", PANCAKESWAP_V3_FACTORY, PANCAKESWAP_V3_QUOTER_V2, BSC_PANCAKESWAP_V3_FROM_BLOCK).with_router(BSC_PANCAKESWAP_V3_ROUTER),
        // Uniswap V3 — on-chain PoolCreated scan + verified QuoterV2.
        DexEntry::onchain_v3("uniswap_v3", BSC_UNIV3_FACTORY, BSC_UNIV3_QUOTER_V2, BSC_UNIV3_FROM_BLOCK),
        // SushiSwap V2 — on-chain allPairs enumeration (3,169 pairs).
        DexEntry::onchain_v2("sushiswap_v2", BSC_SUSHISWAP_V2_FACTORY).with_router(BSC_SUSHISWAP_V2_ROUTER),
        // Uniswap V4 via The Graph (community `uniswap-v4-bnb` deployment;
        // gateway indexer allocation unhealthy at wiring time — see above).
        DexEntry::with_env("uniswap_v4", DexFamily::UniswapV4, "2qQpC8inZPZL4tYfRQPFGZhsE8mYzE67n5z3Yf5uuKMu", None, "V4_SUBGRAPH_URL"),
        // Trader Joe Liquidity Book V2.1 (legacy-only on BSC; the V2.2
        // addresses carry no code here — verified 2026-12-15). 147 pairs.
        DexEntry::liquidity_book("traderjoe_lb_v21", LFJ_LB_V21_FACTORY, LFJ_LB_V21_QUOTER)
            .with_router(LFJ_LB_V21_ROUTER),
        // PancakeSwap Infinity CLAMM — CLPoolManager Initialize scan from
        // its deploy block + CLQuoter exact quotes; execution via Vault lock (sentinel 21).
        DexEntry::pancake_infinity("pancakeswap_infinity_cl", PANCAKE_INFINITY_CL_POOL_MANAGER, PANCAKE_INFINITY_CL_QUOTER, BSC_PANCAKE_INFINITY_FROM_BLOCK),
        // Fluid DEX T1 — resolver enumeration + estimateSwapIn quotes.
        DexEntry::fluid("fluid_dex", FLUID_DEX_RESERVES_RESOLVER),
        // THENA Fusion — Algebra classic CL (~$180k/day). Factory
        // verified via pool factory(); quoter/router NOT yet identified
        // (2026-12-23), so quoter-less = skipped, row documents the
        // venue (same policy as HyperEVM Ramses). Wire periphery once
        // verified on-chain.
        DexEntry::algebra_gt("thena_fusion", "bsc/thena-fusion", BSC_THENA_FUSION_FACTORY, None, AlgebraVariant::Classic, None),
    ],
};

// --- Avalanche C-Chain mainnet (chain id 43114, AVAX gas) ---
// Second chain of the TVL-ordered expansion (DefiLlama TVL ~$439M on
// 2026-12-01). Pangolin is the native DEX; Uniswap v2/v3, SushiSwap v2/v3
// and Balancer v2 are also live. Trader Joe Liquidity Book (V2.2 + V2.1)
// is wired as DexFamily::LiquidityBook (see the LFJ_LB_* consts).
//
// Every address below was verified against the chain's public RPC on
// 2026-12-02 (avalanche-c-chain-rpc.publicnode.com; head 101,938,460):
//   - Pangolin V2 factory `allPairsLength()` = 3,660; router `factory()`
//     matches (its router exposes `WAVAX()`, not `WETH()`).
//   - SushiSwap V2 factory `allPairsLength()` = 555; router `factory()`
//     matches, `WETH()` returns WAVAX.
//   - Uniswap V2 factory `allPairsLength()` = 12,266; router `factory()`
//     matches, `WETH()` returns WAVAX.
//   - Uniswap V3 factory `getPool(WAVAX, USDC, {100,500,3000})` all live;
//     QuoterV2 `factory()` matches and quotes 1 WAVAX ≈ 6.472915 USDC.
//   - SushiSwap V3 factory `getPool(...)` live at all three fee tiers;
//     its QuoterV2 is Sushi's deterministic deployment (same address as
//     Polygon/Base): `factory()` matches and quotes (the WAVAX/USDC
//     pools are dust-thin, so quotes slip hard — the quoter itself is
//     sound). 0x18350b048a… also answers `factory()` with this factory
//     but reverts on quotes — almost certainly SwapRouter02; NOT wired
//     as a router until confirmed.
//   - Balancer V2 Vault is the cross-chain canonical address; its
//     eth_getCode response (~49 KB hex) repeatedly truncated in transit
//     from this network, but the partial reads confirm a large contract.
//     Discovery is the on-chain `PoolRegistered` scan (2026-12-15) with
//     the Balancer API as fallback (the API itself is unreachable from
//     Muse's VM). Note the default endpoints' getLogs caps measured
//     2026-12-15: api.avax.network allows 100 blocks/request and
//     publicnode is archive-gated for old ranges, so a full-history scan
//     needs RPC_URLS pointed at an archive-capable endpoint (the same
//     standing limitation as the V3 PoolCreated scans above).
// The quote token is native USDC (6 decimals — unlike BSC's 18-dec USDC;
// USDC.e is the bridged variant and is not used as the config quote).
// The V3 from_blocks are conservative lower bounds from the 2023 launch
// dates (public RPCs reject the wide eth_getLogs ranges a deploy-block
// binary search needs). Set V3_FROM_BLOCK for a fast partial scan.
pub const AVAX_WAVAX: Address = address!("B31f66AA3C1e785363F0875A1B74E27b85FD66c7");
pub const AVAX_USDC: Address = address!("B97EF9Ef8734C71904D8002F8b6Bc66Dd9c48a6E"); // native USDC, 6 dec
pub const AVAX_PANGOLIN_V2_FACTORY: Address = address!("efa94DE7a4656D787667C749f7E1223D71E9FD88");
pub const AVAX_PANGOLIN_V2_ROUTER: Address = address!("E54Ca86531e17Ef3616d22Ca28b0D458b6C89106");
pub const AVAX_SUSHISWAP_V2_FACTORY: Address = address!("c35DADB65012eC5796536bD9864eD8773aBc74C4");
pub const AVAX_SUSHISWAP_V2_ROUTER: Address = address!("1b02dA8Cb0d097eB8D57A175b88c7D8b47997506");
pub const AVAX_UNIV2_FACTORY: Address = address!("9e5A52f57b3038F1B8EeE45F28b3C1967e22799C");
pub const AVAX_UNIV2_ROUTER: Address = address!("4752ba5dbc23f44d87826276bf6fd6b1c372ad24");
pub const AVAX_UNIV3_FACTORY: Address = address!("740b1c1de25031C31FF4fC9A62f554A55cdC1baD");
pub const AVAX_UNIV3_QUOTER_V2: Address = address!("be0F5544EC67e9B3b2D979aaA43f18Fd87E6257F");
pub const AVAX_UNIV3_FROM_BLOCK: u64 = 40_000_000;
pub const AVAX_SUSHISWAP_V3_FACTORY: Address = address!("3e603c14af37ebdad31709c4f848fc6ad5bec715");
pub const AVAX_SUSHISWAP_V3_QUOTER_V2: Address = address!("b1e835dc2785b52265711e17fccb0fd018226a6e");
pub const AVAX_SUSHISWAP_V3_FROM_BLOCK: u64 = 35_000_000;
// Pharaoh Exchange (official docs.phar.gg contract-addresses; verified
// on-chain 2026-12-23, head ~103.86M): the V3 factory is a Ramses-lineage
// CL factory — `getPool(token0, token1, int24 tickSpacing)` (WAVAX/USDC
// live at ts 5/10/50/100, ts-10 pool fee 900ppm) and the QuoterV2 keys by
// tickSpacing (1 WAVAX -> 5.686 USDC at ts 10; fee-keyed ABI reverts), so
// it rides the existing Ramses `quote_by_tick_spacing` leg. Discovery is
// GeckoTerminal-seeded (`avax/pharaoh-exchange-v3`, factory-verified):
// Avalanche public RPCs cap eth_getLogs at 100 blocks (api.avax) or gate
// archive ranges (publicnode), so a PoolCreated scan from the factory's
// deploy block 68,700,645 (archive eth_getCode binary search via
// api.avax) is impractical — same standing limitation as the
// V3 scans above. The legacy PairFactory is Solidly: allPairsLength=456,
// pair `stable()` answers, router `getAmountsOut` takes the 3-field Route
// {from,to,stable} (4-field reverts), router `factory()` matches.
pub const AVAX_PHARAOH_V3_FACTORY: Address = address!("AE6E5c62328ade73ceefD42228528b70c8157D0d");
pub const AVAX_PHARAOH_V3_QUOTER_V2: Address = address!("B7297301b7CC659BB96D51754643A0Df6eEA2138");
pub const AVAX_PHARAOH_V3_SWAP_ROUTER: Address = address!("c8B8fCbDb5C019D7802fFb0b39603395D7d3915c");
pub const AVAX_PHARAOH_V2_FACTORY: Address = address!("85448bF2F589ab1F56225DF5167c63f57758f8c1");
pub const AVAX_PHARAOH_V2_ROUTER: Address = address!("9CEE04bDcE127DA7E448A333f006DEFb3d5e38cC");

pub const AVALANCHE_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Avalanche,
    weth: AVAX_WAVAX,
    usdc: AVAX_USDC,
    usds: None,
    susds: None,
    // Public RPCs only, mixed HTTP+WSS — all verified live from Muse's VM
    // on 2026-12-09. RPC_URLS (csv) overrides at runtime — point it at a
    // keyed endpoint for heavy scans.
    default_rpc_endpoints: &[
        "https://api.avax.network/ext/bc/C/rpc",
        "https://avalanche-c-chain-rpc.publicnode.com",
        "wss://avalanche-c-chain-rpc.publicnode.com",
        "https://avalanche.drpc.org",
        "wss://avalanche.drpc.org",
    ],
    dexes: &[
        // Metric propAMM (oracle-guided bins; factory enumeration, on-chain verified).
        DexEntry::metric("metric", METRIC_FACTORY, METRIC_QUOTER, METRIC_SIMPLE_ROUTER, ""),
        // Pangolin V2 — on-chain allPairs enumeration (3,660 pairs).
        DexEntry::onchain_v2("pangolin_v2", AVAX_PANGOLIN_V2_FACTORY).with_router(AVAX_PANGOLIN_V2_ROUTER),
        // SushiSwap V2 — on-chain allPairs enumeration (555 pairs).
        DexEntry::onchain_v2("sushiswap_v2", AVAX_SUSHISWAP_V2_FACTORY).with_router(AVAX_SUSHISWAP_V2_ROUTER),
        // Uniswap V2 — on-chain allPairs enumeration (12,266 pairs).
        DexEntry::onchain_v2("uniswap_v2", AVAX_UNIV2_FACTORY).with_router(AVAX_UNIV2_ROUTER),
        // Uniswap V3 — on-chain PoolCreated scan + verified QuoterV2.
        DexEntry::onchain_v3("uniswap_v3", AVAX_UNIV3_FACTORY, AVAX_UNIV3_QUOTER_V2, AVAX_UNIV3_FROM_BLOCK),
        // SushiSwap V3 — on-chain PoolCreated scan + verified QuoterV2
        // (no router wired: the probable SwapRouter02 is unconfirmed).
        DexEntry::onchain_v3("sushiswap_v3", AVAX_SUSHISWAP_V3_FACTORY, AVAX_SUSHISWAP_V3_QUOTER_V2, AVAX_SUSHISWAP_V3_FROM_BLOCK),
        // Balancer V2 — canonical Vault, on-chain `PoolRegistered` scan
        // (GraphQL API fallback; see the standing note above).
        DexEntry::balancer("balancer_v2", BALANCER_V2_VAULT, AVALANCHE_BALANCER_FROM_BLOCK),
        // Trader Joe Liquidity Book V2.2 (46k pairs, value-filtered in
        // discovery) + V2.1 (2,072 pairs).
        DexEntry::liquidity_book("traderjoe_lb_v22", LFJ_LB_V22_FACTORY, LFJ_LB_V22_QUOTER)
            .with_router(LFJ_LB_V22_ROUTER),
        DexEntry::liquidity_book("traderjoe_lb_v21", LFJ_LB_V21_FACTORY, LFJ_LB_V21_QUOTER)
            .with_router(LFJ_LB_V21_ROUTER),
        // Pharaoh V3 (Ramses CL, tickSpacing-keyed) — GeckoTerminal-seeded,
        // factory-verified (see AVAX_PHARAOH_* note).
        DexEntry::geckoterminal_v3(
            "pharaoh_v3",
            "avax/pharaoh-exchange-v3",
            AVAX_PHARAOH_V3_FACTORY,
            Some(AVAX_PHARAOH_V3_QUOTER_V2),
        )
        .with_quote_by_tick_spacing()
        .with_router(AVAX_PHARAOH_V3_SWAP_ROUTER),
        // Pharaoh legacy Solidly V2 — factory enumeration (456 pairs).
        DexEntry::onchain_solidly("pharaoh_v2", AVAX_PHARAOH_V2_FACTORY)
            .with_router(AVAX_PHARAOH_V2_ROUTER),
        DexEntry::linear("linear_mint_redeem"),
    ],
};

// --- Mantle mainnet (chain id 5000, MNT gas) ---
// Third chain of the TVL-ordered expansion (DefiLlama TVL ~$79M on
// 2026-12-01). Agni is the native V3 DEX; Uniswap v3 (official GFX Labs
// deployment) and FusionX v3 are also live. Merchant Moe Liquidity Book
// is wired as DexFamily::LiquidityBook (see MERCHANT_MOE_LB_* consts).
// Fluxion V3 wired 2026-12-20 (official Fluxion-Exchange trade-skill
// contracts.md; router/quoter factory() match on-chain).
//
// Every address below was verified against the chain's public RPC on
// 2026-12-02 (mantle-rpc.publicnode.com; head 104,026,201):
//   - Uniswap V3 QuoterV2 `factory()` matches the official factory.
//     Its WMNT/USDC fee-3000 pool exists but quotes 0 out (no in-range
//     liquidity) — the official deployment is near-dormant on Mantle.
//   - Agni V3 router `factory()` and QuoterV2 `factory()` both match;
//     WMNT/USDC pools quote (1 WMNT ≈ 0.386 USDC at fee 500).
//   - FusionX V3 router `factory()` and QuoterV2 `factory()` both
//     match; WMNT/USDC fee-500 quotes ≈ 0.386 USDC.
// Token notes: the config quote is native USDC (6 decimals). Mantle's
// canonical USDT is now USDT0 (LayerZero OFT, 0x779Ded0c…3736, 6 dec);
// the legacy bridged USDT (0x201EBa5C…) was sunset by the Mantle bridge
// on 2026-02-03 and its pools are fossils — it is not used here. WETH
// (0xdEAddEaD…1111, verified symbol/decimals) is bridged via the
// canonical bridge. A 2026-12-02 probe found Mantle's V3 landscape
// dominated by zero-in-range-liquidity pools; where liquidity actually
// lives (e.g. Agni's USDC/USDT0 fee-100 pool) pricing is efficient.
// The V3 from_blocks are conservative lower bounds from the DEXes'
// 2023–2024 launch dates (public RPCs reject the wide eth_getLogs
// ranges a deploy-block binary search needs). Set V3_FROM_BLOCK for a
// fast partial scan.
pub const MANTLE_WMNT: Address = address!("78c1b0C915c4FAA5FffA6CAbf0219DA63d7f4cb8");
pub const MANTLE_USDC: Address = address!("09Bc4E0D864854c6aFB6eB9A9cdF58aC190D0dF9"); // 6 dec
pub const MANTLE_UNIV3_FACTORY: Address = address!("0d922Fb1Bc191F64970ac40376643808b4B74Df9");
pub const MANTLE_UNIV3_QUOTER_V2: Address = address!("dD489C75be1039ec7d843A6aC2Fd658350B067Cf");
/// Official Uniswap SwapRouter02 on Mantle (Uniswap governance deployments
/// list; factory()/WETH9() verified on-chain 2026-12-27, no-deadline
/// selector 0x04e45aaf only). Without it the leg fell back to the
/// Ethereum-canonical 0x68b3…45, which has no code on Mantle, so every
/// uniswap_v3 leg reverted empty.
pub const MANTLE_UNIV3_ROUTER: Address = address!("738fD6d10bCc05c230388B4027CAd37f82fe2AF2");
pub const MANTLE_UNIV3_FROM_BLOCK: u64 = 20_000_000;
pub const MANTLE_AGNI_V3_FACTORY: Address = address!("25780dc8Fc3cfBD75F33bFDAB65e969b603b2035");
pub const MANTLE_AGNI_V3_QUOTER_V2: Address = address!("c4aaDc921E1cdb66c5300Bc158a313292923C0cb");
pub const MANTLE_AGNI_V3_ROUTER: Address = address!("319B69888b0d11cEC22caA5034e25FfFBDc88421");
pub const MANTLE_AGNI_V3_FROM_BLOCK: u64 = 5_000_000;
pub const MANTLE_FUSIONX_V3_FACTORY: Address = address!("530d2766D1988CC1c000C8b7d00334c14B69AD71");
pub const MANTLE_FUSIONX_V3_QUOTER_V2: Address = address!("90f72244294E7c5028aFd6a96E18CC2c1E913995");
pub const MANTLE_FUSIONX_V3_ROUTER: Address = address!("5989FB161568b9F133eDf5Cf6787f5597762797F");
pub const MANTLE_FUSIONX_V3_FROM_BLOCK: u64 = 8_000_000;
pub const MANTLE_FLUXION_V3_FACTORY: Address = address!("F883162Ed9c7E8EF604214c964c678E40c9B737C");
pub const MANTLE_FLUXION_V3_QUOTER_V2: Address = address!("3E4eE18Ac7280813236a1EB850679Da5322E14CE");
pub const MANTLE_FLUXION_V3_ROUTER: Address = address!("5628a59dF0ECAC3f3171f877A94bEb26BA6DFAa0");
pub const MANTLE_FLUXION_V3_FROM_BLOCK: u64 = 87_630_777;

pub const MANTLE_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Mantle,
    weth: MANTLE_WMNT,
    usdc: MANTLE_USDC,
    usds: None,
    susds: None,
    // Public RPCs only, mixed HTTP+WSS — all verified live from Muse's VM
    // on 2026-12-09. RPC_URLS (csv) overrides at runtime — point it at a
    // keyed endpoint for heavy scans.
    default_rpc_endpoints: &[
        "https://mantle-rpc.publicnode.com",
        "wss://mantle-rpc.publicnode.com",
        "https://rpc.mantle.xyz",
        "https://mantle.drpc.org",
        "wss://mantle.drpc.org",
    ],
    dexes: &[
        // Uniswap V3 (official GFX deployment) — on-chain PoolCreated
        // scan + verified QuoterV2/SwapRouter02.
        DexEntry::onchain_v3("uniswap_v3", MANTLE_UNIV3_FACTORY, MANTLE_UNIV3_QUOTER_V2, MANTLE_UNIV3_FROM_BLOCK)
            .with_router(MANTLE_UNIV3_ROUTER),
        // Agni V3 — on-chain PoolCreated scan + verified QuoterV2/router.
        DexEntry::onchain_v3("agni_v3", MANTLE_AGNI_V3_FACTORY, MANTLE_AGNI_V3_QUOTER_V2, MANTLE_AGNI_V3_FROM_BLOCK)
            .with_router(MANTLE_AGNI_V3_ROUTER),
        // FusionX V3 — on-chain PoolCreated scan + verified QuoterV2/router.
        DexEntry::onchain_v3("fusionx_v3", MANTLE_FUSIONX_V3_FACTORY, MANTLE_FUSIONX_V3_QUOTER_V2, MANTLE_FUSIONX_V3_FROM_BLOCK)
            .with_router(MANTLE_FUSIONX_V3_ROUTER),
        DexEntry::onchain_v3("fluxion_v3", MANTLE_FLUXION_V3_FACTORY, MANTLE_FLUXION_V3_QUOTER_V2, MANTLE_FLUXION_V3_FROM_BLOCK)
            .with_router(MANTLE_FLUXION_V3_ROUTER),
        // Merchant Moe Liquidity Book (V2.2 codebase; 198 pairs at wiring).
        DexEntry::liquidity_book("merchant_moe_lb", MERCHANT_MOE_LB_FACTORY, MERCHANT_MOE_LB_QUOTER)
            .with_router(MERCHANT_MOE_LB_ROUTER),
        // Aave V3 aToken linear legs (10 reserves, verified 2026-12-16).
        DexEntry::linear("linear_mint_redeem"),
    ],
};

// --- Berachain mainnet (chain id 80094, BERA gas) ---
// Fourth chain of the TVL-ordered expansion (DefiLlama TVL ~$26M on
// 2026-12-01). Groundwork by GitHub Copilot (draft PR #35, from issue
// #34); every address below was re-verified on-chain by Muse on
// 2026-12-02 via rpc.berachain.com (head 29,580,025) before adoption:
//   - WBERA: symbol WBERA, name "Wrapped Bera", 18 decimals.
//   - Kodiak V3 QuoterV2 `factory()` matches the factory; the factory
//     holds live WBERA/USDT0 pools at every fee tier (quotes 1 WBERA ≈
//     0.059–0.08 USDT0 — BERA's post-launch slide plus thin tiers).
//   - Kodiak V2 factory `allPairsLength()` = 2,697.
//   - USDT0: symbol USD₮0, 6 decimals (LayerZero OFT; same address as
//     on Mantle).
// The config's dollar slot holds USDT0, not USDC: Circle does not issue
// native USDC on Berachain (its USDC.e is Stargate-bridged), and USDT0
// is the chain's canonical dollar — the same treatment as USDG in
// Robinhood's usdc slot. (Copilot's draft left the slot ZERO and the
// USDT0 const unused; changed on adoption so TVL/gas-conversion price
// paths can anchor.) Kodiak V2's router is not wired (unverified).
// Kodiak launched with mainnet in February 2025, so the V3 from_block
// starts at genesis; head is only ~29.6M blocks, keeping a full-history
// scan practical. Berachain stays in the default $1 min-TVL group.
pub const BERA_WBERA: Address = address!("6969696969696969696969696969696969696969");
pub const BERA_USDT0: Address = address!("779Ded0c9e1022225f8E0630b35a9b54bE713736"); // USD₮0, 6 dec
pub const BERA_KODIAK_V3_FACTORY: Address = address!("D84CBf0B02636E7f53dB9E5e45A616E05d710990");
pub const BERA_KODIAK_V3_QUOTER_V2: Address = address!("644C8D6E501f7C994B74F5ceA96abe65d0BA662B");
pub const BERA_KODIAK_V2_FACTORY: Address = address!("5e705e184d233ff2a7cb1553793464a9d0c3028f");
pub const BERA_KODIAK_V3_FROM_BLOCK: u64 = 1;
/// BEX (Berachain's native Balancer V2 fork) Vault. Official docs
/// (docs.berachain.com/build/bex/deployed-contracts, checked 2026-12-22)
/// list this Vault + WeightedPoolFactory + ComposableStablePoolFactory on
/// mainnet. Only Weighted pools are wired: the Balancer discovery admits a
/// pool only if `getNormalizedWeights()` answers, so ComposableStable pools
/// are skipped (stable math not modelled), exactly as on other Balancer V2
/// venues. Vault deploy block measured 2026-12-22 by archive `eth_getCode`
/// binary search on rpc.berachain.com (first code at 9,384).
pub const BERA_BEX_VAULT: Address = address!("4Be03f781C497A489E3cB0287833452cA9B9E80B");
pub const BERA_BEX_FROM_BLOCK: u64 = 9_384;

pub const BERACHAIN_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Berachain,
    weth: BERA_WBERA,
    usdc: BERA_USDT0,
    usds: None,
    susds: None,
    // Public RPCs. Re-measured 2026-12-22 for historical `eth_getLogs`
    // (Kodiak PoolCreated + BEX PoolRegistered scans): rpc.berachain.com
    // and berachain.gateway.tenderly.co return archive logs and agree;
    // berachain-rpc.publicnode.com silently returns EMPTY log ranges for
    // old blocks (0 PoolRegistered in [9384, 1M] vs 83 on rpc.berachain.com)
    // and pruned state for old eth_getCode — a FallbackLayer routing a
    // scan window there makes discovery silently partial, so it is
    // excluded; berachain.drpc.org answered 403/400 from the VM.
    // RPC_URLS (csv) overrides at runtime.
    default_rpc_endpoints: &[
        "https://rpc.berachain.com",
        "wss://rpc.berachain.com",
        "https://berachain.gateway.tenderly.co",
    ],
    dexes: &[
        // Kodiak V3 (Uniswap V3 fork) — on-chain PoolCreated scan +
        // verified QuoterV2.
        DexEntry::onchain_v3("kodiak_v3", BERA_KODIAK_V3_FACTORY, BERA_KODIAK_V3_QUOTER_V2, BERA_KODIAK_V3_FROM_BLOCK),
        // Kodiak V2 — on-chain allPairs enumeration (2,697 pairs; no
        // router wired, unverified).
        DexEntry::onchain_v2("kodiak_v2", BERA_KODIAK_V2_FACTORY),
        // BEX weighted pools — Vault `PoolRegistered` scan (stable skipped
        // by the weighted-ness test in discovery::balancer). 9k pages:
        // tenderly caps keyless eth_getLogs at 9,000 blocks and
        // rpc.berachain.com 413s at 50k (both measured 2026-12-22), so 9k
        // is the widest page both endpoints accept (~3,385 windows for the
        // 30.5M-block history).
        DexEntry::balancer("bex_v2", BERA_BEX_VAULT, BERA_BEX_FROM_BLOCK)
            .with_block_page(9_000),
    ],
};

// --- Linea mainnet (chain id 59144, ETH gas) ---
// Fifth chain of the TVL-ordered expansion (DefiLlama TVL ~$17M on
// 2026-12-01; largest DEX ~$1.07M). Every address below was verified
// against the chain's public RPC on 2026-12-04 (rpc.linea.build; head
// 32,787,759):
//   - WETH (18 dec) / USDC (6 dec) symbols and decimals confirmed.
//   - Uniswap V3 is a Linea-specific GFX Labs deployment — NOT the
//     canonical addresses: the canonical factory (0x1F98431c…) is not
//     used on Linea. QuoterV2 `factory()` and SwapRouter02 `factory()`
//     both return the Linea factory. WETH/USDC pools exist at every
//     fee tier but quote far off market (fee-500 ≈ 136.8 USDC/WETH,
//     fee-3000 ≈ 806.4, fee-100 reverts — no in-range liquidity): the
//     official deployment's stable pairs are thin/stale.
//   - PancakeSwap V3 uses the canonical factory + QuoterV2 (the
//     repo-wide PANCAKESWAP_V3_* consts): QuoterV2 `factory()` matches
//     on Linea and quotes live (WETH/USDC fee-100 ≈ 1,342.28 USDC,
//     the deepest tier found). The Linea SmartRouter's `factory()`
//     also returns the canonical factory.
// The from_blocks are MEASURED first-PoolCreated blocks (10k-chunk
// eth_getLogs scan + binary search on the public RPC, 2026-12-04):
// Uniswap's factory was deployed around block 25,250 but created its
// first pool only at 831,440; Pancake's first pool is at block 1,468
// (chain-launch era). Linea stays in the default $1 min-TVL group.
// Note: rpc.linea.build caps eth_getLogs at a 10,000-block range,
// exactly the solver's page size; Alchemy's Linea endpoint shares the
// free-tier 10-block cap, so discovery stays on public RPCs and
// Alchemy is for eth_call/quotes only.
pub const LINEA_WETH: Address = address!("e5D7C2a44FfDDf6b295A15c148167daaAf5Cf34f");
pub const LINEA_USDC: Address = address!("176211869cA2b568f2A7D4EE941E073a821EE1ff"); // 6 dec
pub const LINEA_UNIV3_FACTORY: Address = address!("31FAfd4889FA1269F7a13A66eE0fB458f27D72A9");
pub const LINEA_UNIV3_QUOTER_V2: Address = address!("42bE4D6527829FeFA1493e1fb9F3676d2425C3C1");
pub const LINEA_UNIV3_ROUTER: Address = address!("3d4e44Eb1374240CE5F1B871ab261CD16335B76a"); // SwapRouter02
pub const LINEA_UNIV3_FROM_BLOCK: u64 = 831_440;
pub const LINEA_PANCAKESWAP_V3_ROUTER: Address = address!("678Aa4bF4E210cf2166753e054d5b7c31cc7fa86"); // SmartRouter (Linea)
pub const LINEA_PANCAKESWAP_V3_FROM_BLOCK: u64 = 1_468;
// Linea venues added 2026-12-16 coverage batch (official docs + on-chain
// verification): Etherex (docs.etherex.finance) Solidly allPairsLength=141
// with pair fee() in ppm + Ramses-style V3 with a live WETH/USDC quote at
// market price; SushiSwap (docs.sushi.com) V2 allPairsLength=28.
pub const LINEA_ETHEREX_V2_FACTORY: Address = address!("C0b920f6f1d6122B8187c031554dc8194F644592");
pub const LINEA_ETHEREX_V2_ROUTER: Address = address!("32dB39c56C171b4c96e974dDeDe8E42498929c54");
pub const LINEA_ETHEREX_V3_FACTORY: Address = address!("Ae334f70A7FC44FCC2df9e6A37BC032497Cf80f1");
pub const LINEA_ETHEREX_V3_QUOTER_V2: Address = address!("E660C95E17884b6C81B01445EFC24556f8ABa037");
/// Etherex V3 SwapRouter (docs.etherex.finance; WETH9() + pool-deployer
/// immutable verified 2026-12-16). Ramses form: exactInputSingle keys by
/// int24 tickSpacing with deadline (selector 0xa026383e).
pub const LINEA_ETHEREX_V3_ROUTER: Address = address!("8BE024b5c546B5d45CbB23163e1a4dca8fA5052A");
pub const LINEA_SUSHI_V2_FACTORY: Address = address!("fbc12984689e5f15626bad03ad60160fe98b303c");
pub const LINEA_SUSHI_V2_ROUTER: Address = address!("2abf469074dc0b54d793850807e6eb5faf2625b1");
pub const LINEA_SUSHI_V3_FACTORY: Address = address!("c35dadb65012ec5796536bd9864ed8773abc74c4");
pub const LINEA_SUSHI_V3_QUOTER: Address = address!("fb7ef66a7e61224dd6fcd0d7d9c3be5c8b049b9f");
/// Sushi V3 SwapRouter on Linea (sushiswap/v3-periphery deployments;
/// factory()/WETH9() verified 2026-12-16). Original SwapRouter form:
/// fee-keyed exactInputSingle WITH deadline (0x414bf389).
pub const LINEA_SUSHI_V3_ROUTER: Address = address!("b1E835Dc2785b52265711e17fCCb0fd018226a6e");
/// Factory deploy blocks on Linea (archive eth_getCode binary search,
/// 2026-12-16; scans start at deployment).
pub const LINEA_ETHEREX_V3_FROM_BLOCK: u64 = 21_254_948;
pub const LINEA_SUSHI_V3_FROM_BLOCK: u64 = 53_256;

pub const LINEA_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Linea,
    weth: LINEA_WETH,
    usdc: LINEA_USDC,
    usds: None,
    susds: None,
    // Public RPCs only, mixed HTTP+WSS — all verified live from Muse's VM
    // on 2026-12-09. RPC_URLS (csv) overrides at runtime.
    default_rpc_endpoints: &[
        "https://linea-rpc.publicnode.com",
        "wss://linea-rpc.publicnode.com",
        "https://rpc.linea.build",
        "https://linea.drpc.org",
        "wss://linea.drpc.org",
    ],
    dexes: &[
        // Linear mint/redeem legs: wrapped-native wrap/unwrap
        // (+ Aave aTokens where a Pool is registered).
        DexEntry::linear("linear_mint_redeem"),
        // Uniswap V3 (Linea-specific deployment) — on-chain PoolCreated
        // scan + verified QuoterV2/router.
        DexEntry::onchain_v3("uniswap_v3", LINEA_UNIV3_FACTORY, LINEA_UNIV3_QUOTER_V2, LINEA_UNIV3_FROM_BLOCK)
            .with_router(LINEA_UNIV3_ROUTER),
        // PancakeSwap V3 — canonical factory/quoter (verified live on
        // Linea) + Linea SmartRouter.
        DexEntry::onchain_v3("pancakeswap_v3", PANCAKESWAP_V3_FACTORY, PANCAKESWAP_V3_QUOTER_V2, LINEA_PANCAKESWAP_V3_FROM_BLOCK)
            .with_router(LINEA_PANCAKESWAP_V3_ROUTER),
        DexEntry::onchain_solidly("etherex_v2", LINEA_ETHEREX_V2_FACTORY).with_router(LINEA_ETHEREX_V2_ROUTER),
        DexEntry::onchain_v3("etherex_v3", LINEA_ETHEREX_V3_FACTORY, LINEA_ETHEREX_V3_QUOTER_V2, LINEA_ETHEREX_V3_FROM_BLOCK)
            .with_quote_by_tick_spacing()
            .with_router(LINEA_ETHEREX_V3_ROUTER),
        DexEntry::onchain_v2("sushiswap_v2", LINEA_SUSHI_V2_FACTORY).with_router(LINEA_SUSHI_V2_ROUTER),
        DexEntry::onchain_v3("sushiswap_v3", LINEA_SUSHI_V3_FACTORY, LINEA_SUSHI_V3_QUOTER, LINEA_SUSHI_V3_FROM_BLOCK).with_router(LINEA_SUSHI_V3_ROUTER),
    ],
};

// --- Sonic mainnet (chain id 146) ---
// Native USDC and wrapped Sonic (wS). The Uniswap V3 factory, QuoterV2, and
// first PoolCreated block were verified on-chain (QuoterV2.factory() matches,
// wS/USDC fee-3000 pool created at SONIC_UNISWAP_V3_FROM_BLOCK). No canonical
// Sonic Uniswap V3 subgraph or verified Shadow Exchange deployment was found,
// so discovery is the on-chain PoolCreated scan and Shadow is omitted.
// Default RPCs verified live 2026-12-14: publicnode + tenderly accept
// 10k-block eth_getLogs (drpc free caps at 100, eth_call only);
// rpc.soniclabs.com was unresponsive from this VM.
pub const SONIC_UNISWAP_V3_FACTORY: Address = address!("cb2436774c3e191c85056d248ef4260ce5f27a9d");
pub const SONIC_UNISWAP_V3_QUOTER_V2: Address = address!("5911cb3633e764939edc2d92b7e1ad375bb57649");
pub const SONIC_UNISWAP_V3_FROM_BLOCK: u64 = 1_693_557;
// Sonic venues added 2026-12-16 coverage batch (official docs + on-chain
// verification; factory deploy blocks measured by archive eth_getCode
// binary search on publicnode):
// - Shadow (docs.shadow.so): Solidly PairFactory allPairsLength=18,404
//   (pair fee() in ppm, factory getFee reverts) + Ramses-style V3
//   (tickSpacing-keyed, live wS/USDC quote).
// - Equalizer (docs.equalizer.exchange): Solidly factory
//   allPairsLength=2,273, getFee in 1e18 scale.
// - SushiSwap (docs.sushi.com): V2 allPairsLength=149, V3 standard
//   UniV3 with live quote.
// - Beets: Balancer V2 canonical Vault (docs.beets.fi states Sonic uses
//   the canonical Vault; code present, deploy block 368,312).
pub const SONIC_SHADOW_V2_FACTORY: Address = address!("2dA25E7446A70D7be65fd4c053948BEcAA6374c8");
pub const SONIC_SHADOW_V2_ROUTER: Address = address!("1D368773735ee1E678950B7A97bcA2CafB330CDc");
pub const SONIC_SHADOW_V3_FACTORY: Address = address!("cD2d0637c94fe77C2896BbCBB174cefFb08DE6d7");
pub const SONIC_SHADOW_V3_QUOTER_V2: Address = address!("219b7ADebc0935a3eC889a148c6924D51A07535A");
/// Shadow V3 SwapRouter (docs.shadow.so; WETH9() + pool-deployer
/// immutable verified 2026-12-16). Ramses form: tickSpacing + deadline.
pub const SONIC_SHADOW_V3_ROUTER: Address = address!("5543c6176feb9b4b179078205d7c29eea2e2d695");
pub const SONIC_SHADOW_V3_FROM_BLOCK: u64 = 1_705_781;
pub const SONIC_EQUALIZER_FACTORY: Address = address!("DDD9845Ba0D8f38d3045f804f67A1a8B9A528FcC");
/// Equalizer Router v3 on Sonic (docs.equalizer.exchange; factory()/weth()
/// verified 2026-12-16). Route {from,to,stable} without factory.
pub const SONIC_EQUALIZER_ROUTER: Address = address!("cC6169aA1E879d3a4227536671F85afdb2d23fAD");
pub const SONIC_SUSHI_V2_FACTORY: Address = address!("b45e53277a7e0f1d35f2a77160e91e25507f1763");
pub const SONIC_SUSHI_V2_ROUTER: Address = address!("9b3336186a38e1b6c21955d112dbb0343ee061ee");
pub const SONIC_SUSHI_V3_FACTORY: Address = address!("46b3fdf7b5cde91ac049936bf0bdb12c5d22202e");
pub const SONIC_SUSHI_V3_QUOTER: Address = address!("e43ca1dee3f0fc1e2df73a0745674545f11a59f5");
/// Sushi V3 SwapRouter on Sonic (factory()/WETH9() verified 2026-12-16;
/// fee + deadline form).
pub const SONIC_SUSHI_V3_ROUTER: Address = address!("1400feFD6F9b897970f00Df6237Ff2B8b27Dc82C");
pub const SONIC_SUSHI_V3_FROM_BLOCK: u64 = 347_590;
pub const SONIC_BEETS_VAULT: Address = address!("BA12222222228d8Ba445958a75a0704d566BF2C8");
pub const SONIC_BEETS_FROM_BLOCK: u64 = 368_312;

pub const SONIC_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Sonic,
    weth: address!("039e2fb66102314ce7b64ce5ce3e5183bc94ad38"),
    usdc: address!("29219dd400f2bf60e5a23d13be72b486d4038894"),
    usds: None,
    susds: None,
    // drpc free caps eth_getLogs at 100 blocks — excluded so discovery
    // windows are never routed to an endpoint that must fail them.
    default_rpc_endpoints: &[
        "https://sonic-rpc.publicnode.com",
        "https://sonic.gateway.tenderly.co",
    ],
    dexes: &[
        DexEntry::onchain_v3(
            "uniswap_v3",
            SONIC_UNISWAP_V3_FACTORY,
            SONIC_UNISWAP_V3_QUOTER_V2,
            SONIC_UNISWAP_V3_FROM_BLOCK,
        )
        // 82M-block history: 50k pages (publicnode cap) = ~1,650 windows
        // instead of ~8,230 at the 10k default.
        .with_block_page(50_000),
        // Shadow Solidly (18,404 pairs; SOLIDLY_MAX_POOLS caps the scan to
        // recent listings when set) + Ramses-style Shadow V3.
        DexEntry::onchain_solidly("shadow_v2", SONIC_SHADOW_V2_FACTORY).with_router(SONIC_SHADOW_V2_ROUTER),
        DexEntry::onchain_v3("shadow_v3", SONIC_SHADOW_V3_FACTORY, SONIC_SHADOW_V3_QUOTER_V2, SONIC_SHADOW_V3_FROM_BLOCK)
            .with_quote_by_tick_spacing()
            .with_router(SONIC_SHADOW_V3_ROUTER)
            .with_block_page(50_000),
        DexEntry::onchain_solidly("equalizer_v2", SONIC_EQUALIZER_FACTORY).with_router(SONIC_EQUALIZER_ROUTER),
        DexEntry::onchain_v2("sushiswap_v2", SONIC_SUSHI_V2_FACTORY).with_router(SONIC_SUSHI_V2_ROUTER),
        DexEntry::onchain_v3("sushiswap_v3", SONIC_SUSHI_V3_FACTORY, SONIC_SUSHI_V3_QUOTER, SONIC_SUSHI_V3_FROM_BLOCK)
            .with_router(SONIC_SUSHI_V3_ROUTER)
            .with_block_page(50_000),
        DexEntry::balancer("beets_v2", SONIC_BEETS_VAULT, SONIC_BEETS_FROM_BLOCK)
            .with_block_page(50_000),
    ],
};

// --- Scroll mainnet (chain id 534352) ---
// Canonical Uniswap V3 deployment (Scroll Foundation; governance-recognised):
// factory/QuoterV2/router verified on-chain 2026-12-14 (QuoterV2.factory()
// matches, WETH/USDC.e pools exist at fee 100/500/3000, factory code and
// factory code at block 1,367, first PoolCreated at 1,326,628). The usdc slot holds bridged
// USDC.e — Circle issues no native USDC on Scroll (provisional choice from
// the #44 review; object if a different anchor is wanted).
pub const SCROLL_UNISWAP_V3_FACTORY: Address = address!("70C62C8b8e801124A4Aa81ce07b637A3e83cb919");
pub const SCROLL_UNISWAP_V3_QUOTER_V2: Address = address!("2566e082Cb1656d22BCbe5644F5b997D194b5299");
pub const SCROLL_UNISWAP_V3_ROUTER: Address = address!("fc30937f5cDe93Df8d48aCAF7e6f5D8D8A31F636");
pub const SCROLL_UNISWAP_V3_FROM_BLOCK: u64 = 1_326_628;
pub const SCROLL_USDC_E: Address = address!("06eFdBFf2a14a7c8E15944D1F4A48F9F95F663A4");
// SushiSwap on Scroll (official docs.sushi.com; verified 2026-12-16:
// V2 allPairsLength=105, router.factory() matches; V3 standard UniV3,
// quoter.factory() matches).
pub const SCROLL_SUSHI_V2_FACTORY: Address = address!("b45e53277a7e0f1d35f2a77160e91e25507f1763");
pub const SCROLL_SUSHI_V2_ROUTER: Address = address!("9b3336186a38e1b6c21955d112dbb0343ee061ee");
pub const SCROLL_SUSHI_V3_FACTORY: Address = address!("46b3fdf7b5cde91ac049936bf0bdb12c5d22202e");
pub const SCROLL_SUSHI_V3_QUOTER: Address = address!("e43ca1dee3f0fc1e2df73a0745674545f11a59f5");
/// Sushi V3 SwapRouter on Scroll (factory()/WETH9() verified 2026-12-16;
/// fee + deadline form).
pub const SCROLL_SUSHI_V3_ROUTER: Address = address!("33d91116e0370970444B0281AB117e161fEbFcdD");
/// Sushi V3 factory deploy block on Scroll (archive eth_getCode binary
/// search, 2026-12-16; scan starts at deployment).
pub const SCROLL_SUSHI_V3_FROM_BLOCK: u64 = 82_522;

pub const SCROLL_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Scroll,
    weth: address!("5300000000000000000000000000000000000004"),
    usdc: SCROLL_USDC_E,
    usds: None,
    susds: None,
    // Both verified live 2026-12-14 accepting 50k-block eth_getLogs
    // (publicnode cap is exactly 50,000).
    default_rpc_endpoints: &[
        "https://scroll-rpc.publicnode.com",
        "https://rpc.scroll.io",
    ],
    dexes: &[
        // Linear mint/redeem legs: wrapped-native wrap/unwrap
        // (+ Aave aTokens where a Pool is registered).
        DexEntry::linear("linear_mint_redeem"),
        DexEntry::onchain_v3(
            "uniswap_v3",
            SCROLL_UNISWAP_V3_FACTORY,
            SCROLL_UNISWAP_V3_QUOTER_V2,
            SCROLL_UNISWAP_V3_FROM_BLOCK,
        )
        .with_router(SCROLL_UNISWAP_V3_ROUTER)
        // 36.7M-block history: 50k pages = ~734 windows vs ~3,670 at 10k.
        .with_block_page(50_000),
        DexEntry::onchain_v2("sushiswap_v2", SCROLL_SUSHI_V2_FACTORY).with_router(SCROLL_SUSHI_V2_ROUTER),
        DexEntry::onchain_v3("sushiswap_v3", SCROLL_SUSHI_V3_FACTORY, SCROLL_SUSHI_V3_QUOTER, SCROLL_SUSHI_V3_FROM_BLOCK)
            .with_router(SCROLL_SUSHI_V3_ROUTER)
            .with_block_page(50_000),
    ],
};

// --- Ink mainnet (chain id 57073) ---
// Kraken OP-Stack L2, ETH gas, 1s blocks (head ~63.8M at wiring time).
// All addresses verified on-chain 2026-12-15 against official sources:
// - WETH is the OP-Stack predeploy; native USDC 0x2d27…eaed (symbol USDC,
//   6 decimals). Two other published "USDC" candidates have no code.
// - Velodrome superchain leaf deployment (velodrome-finance
//   superchain-contracts deployment-addresses/ink.json +
//   superchain-slipstream README shared addresses): V2 PoolFactory
//   allPoolsLength=130, Router.weth()=WETH, factory getFee(pool,false)=30
//   (0.3%); CLFactory with Quoter/SwapRouter factory() matching it, a live
//   USDT0/WETH CL pool's factory() matching too. No WETH/USDC CL pool at
//   any tickSpacing (1/10/50/100/200/2000 all zero) — the flagship CL pair
//   is USDT0 (0x0200…70c1)/WETH. CLFactory deploy block 43,270,714
//   (archive eth_getCode binary search).
// - Uniswap V4 (official deployments list): PoolManager 0x360e…fb32
//   (owner 0x2bad…6cd), Quoter/StateView code present; PoolManager deploy
//   block 4,580,556. Scan starts at deployment (first Initialize ≥ that).
// - InkySwap V2 (docs.inkyswap.com router + aggregator-listed factory):
//   router.factory() matches the factory, router.WETH()=WETH,
//   allPairsLength=398, WETH/USDC pair exists. InkSwap (14 pairs, no
//   WETH/USDC pair) omitted.
// RPC getLogs caps measured 2026-12-15: rpc-gel 1,000 blocks (excluded so
// 10k discovery windows are never routed to an endpoint that must fail
// them, cf. Sonic), rpc-qnd 10,000, publicnode 50,000 cap, tenderly
// gateway accepts 10,000, drpc free 100 (excluded). qnd/publicnode
// intermittently drop connections under parallel getLogs; per-window
// retries + endpoint fallback cover it, at the cost of partial scans.
pub const INK_USDC: Address = address!("2d270e6886d130d724215a266106e6832161eaed");
pub const INK_VELODROME_V2_FACTORY: Address = address!("31832f2a97Fd20664D76Cc421207669b55CE4BC0");
pub const INK_VELODROME_V2_ROUTER: Address = address!("3a63171DD9BebF4D07BC782FECC7eb0b890C2A45");
pub const INK_VELODROME_CL_FACTORY: Address = address!("718E46d0962A66942E233760a8bd6038Ce54EdCD");
pub const INK_VELODROME_CL_QUOTER: Address = address!("426ef6F781bA0Fbc1A7b0D3399D6FA6548464C85");
pub const INK_VELODROME_CL_ROUTER: Address = address!("c58C8aC11b62D9f649Ba6EBA19d6b70FcbBb2E80");
pub const INK_VELODROME_CL_FROM_BLOCK: u64 = 43_270_714;
pub const INK_UNISWAP_V4_POOL_MANAGER: Address = address!("360e68faccca8ca495c1b759fd9eee466db9fb32");
pub const INK_UNISWAP_V4_FROM_BLOCK: u64 = 4_580_556;
pub const INK_INKYSWAP_V2_FACTORY: Address = address!("458C5d5B75ccBA22651D2C5b61cB1EA1e0b0f95D");
pub const INK_INKYSWAP_V2_ROUTER: Address = address!("A8C1C38FF57428e5C3a34E0899Be5Cb385476507");
// Ink venues added 2026-12-16: Curve (official deployments; stableswap
// pool_count=14, twocrypto=13, live get_dy), Uniswap V3 (official RFC;
// quoter/router factory() match, WETH/USDC pools exist but liquidity=0 —
// flagship pair dormant, other pairs via scan; factory deploy 284,117),
// Uniswap V2 (allPairsLength=67, router unverified).
pub const INK_CURVE_STABLE_FACTORY: Address = address!("046207cB759F527b6c10C2D61DBaca45513685CC");
pub const INK_CURVE_TWOCRYPTO_FACTORY: Address = address!("d125E7a0cEddF89c6473412d85835450897be6Dc");
pub const INK_UNISWAP_V3_FACTORY: Address = address!("640887A9ba3A9C53Ed27D0F7e8246A4F933f3424");
pub const INK_UNISWAP_V3_QUOTER_V2: Address = address!("96b572D2d880cf2Fa2563651BD23ADE6f5516652");
pub const INK_UNISWAP_V3_ROUTER: Address = address!("177778F19E89dD1012BdBe603F144088A95C4B53");
pub const INK_UNISWAP_V3_FROM_BLOCK: u64 = 284_117;
pub const INK_UNISWAP_V2_FACTORY: Address = address!("fe57A6BA1951F69aE2Ed4abe23e0f095DF500C04");

pub const INK_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Ink,
    weth: address!("4200000000000000000000000000000000000006"),
    usdc: INK_USDC,
    usds: None,
    susds: None,
    default_rpc_endpoints: &[
        "https://ink-rpc.publicnode.com",
        "https://rpc-qnd.inkonchain.com",
        "https://ink.gateway.tenderly.co",
    ],
    dexes: &[
        // Velodrome V2 (Solidly) — factory enumeration (allPools).
        DexEntry::onchain_solidly("velodrome_v2", INK_VELODROME_V2_FACTORY).with_router(INK_VELODROME_V2_ROUTER),
        // Velodrome Slipstream CL — CLPoolCreated scan from factory deploy.
        // Full history is ~2,050 windows of 10k; CL_FROM_BLOCK bounds it.
        DexEntry::onchain_slipstream(
            "velodrome_cl",
            INK_VELODROME_CL_FACTORY,
            INK_VELODROME_CL_QUOTER,
            INK_VELODROME_CL_FROM_BLOCK,
        )
        .with_router(INK_VELODROME_CL_ROUTER),
        // Uniswap V4 — PoolManager Initialize scan from deployment.
        // Full history is ~5,900 windows of 10k; V4_FROM_BLOCK bounds it.
        DexEntry::onchain_v4("uniswap_v4", INK_UNISWAP_V4_POOL_MANAGER, INK_UNISWAP_V4_FROM_BLOCK),
        // InkySwap V2 — factory enumeration (allPairs).
        DexEntry::onchain_v2("inkyswap_v2", INK_INKYSWAP_V2_FACTORY)
            .with_router(INK_INKYSWAP_V2_ROUTER),
        DexEntry::curve_onchain("curve_stableswap_ng", INK_CURVE_STABLE_FACTORY),
        DexEntry::curve_twocrypto_onchain("curve_twocrypto_ng", INK_CURVE_TWOCRYPTO_FACTORY),
        DexEntry::onchain_v3("uniswap_v3", INK_UNISWAP_V3_FACTORY, INK_UNISWAP_V3_QUOTER_V2, INK_UNISWAP_V3_FROM_BLOCK)
            .with_router(INK_UNISWAP_V3_ROUTER)
            .with_block_page(50_000),
        DexEntry::onchain_v2("uniswap_v2", INK_UNISWAP_V2_FACTORY),
        // Aero MetaDEX03 Slipstream CL (post-merger factory, 44 pools at
        // wiring) — CLFactory allPools enumeration, same leg as the other
        // Aero chains; distinct from the legacy velodrome_cl leaf above.
        DexEntry::aero_slipstream("aero_slipstream", INK_AERO_CL_FACTORY)
            .with_router(AERO_CL_SWAP_ROUTER),
        // Tydro (Aave V3 white-label) aToken linear legs.
        DexEntry::linear("linear_mint_redeem"),
    ],
};

// --- X Layer mainnet (chain id 196) ---
// OKX zkEVM L2, OKB gas (head ~78.5M at wiring time). The weth slot holds
// WOKB (wrapped native); usdc holds native USDC (symbol/decimals verified)
// even though USDT0 carries the deeper pools.
// All addresses verified on-chain 2026-12-15 against official sources:
// - Uniswap V3 (official X Layer deployments page): QuoterV2.factory() and
//   SwapRouter02.factory() match the factory, router WETH9()=WOKB, live
//   two-way quotes on WOKB/USDT0 (fee 500/3000) and WOKB/USDC (fee
//   100/500). Factory deploy block 46,106,351 (archive eth_getCode search).
// - Uniswap V4 (official deployments list): same PoolManager/Quoter/
//   StateView addresses as Ink/Arbitrum; code present, deploy block
//   46,106,392.
// - PotatoSwap V2: router factory() gives the factory on-chain
//   (allPairsLength=32,530 — cap with ONCHAIN_V2_MAX_POOLS for partial
//   scans), WOKB/USDT0 pair exists. PotatoSwap V3 factory/router also
//   verify (router02.factory() matches, WOKB/USDT0+USDC pools at every
//   fee tier) but no official QuoterV2 address was found, so V3 is NOT
//   wired (on-chain validation needs the quoter).
// - iZiSwap: no official X Layer deployment found; not wired.
// RPC getLogs cap measured 2026-12-15: BOTH official endpoints
// (rpc.xlayer.tech, xlayerrpc.okx.com) reject ranges over 100 blocks;
// drpc free likewise, publicnode has no X Layer endpoint, ankr needs a
// key. Hence block_page=100 everywhere: a full V3/V4 history scan is
// ~324k windows and impractical on public RPC — bounded scans via
// V3_FROM_BLOCK/V4_FROM_BLOCK, or a keyed RPC via RPC_URLS.
pub const XLAYER_WOKB: Address = address!("e538905cf8410324e03A5A23C1c177a474D59b2b");
pub const XLAYER_USDC: Address = address!("74b7F16337b8972027F6196A17a631aC6dE26d22");
pub const XLAYER_UNISWAP_V3_FACTORY: Address = address!("4B2ab38DBF28D31D467aA8993f6c2585981D6804");
pub const XLAYER_UNISWAP_V3_QUOTER_V2: Address = address!("d1b797d92d87b688193a2b976efc8d577d204343");
pub const XLAYER_UNISWAP_V3_ROUTER: Address = address!("4f0c28f5926afda16bf2506d5d9e57ea190f9bca");
pub const XLAYER_UNISWAP_V3_FROM_BLOCK: u64 = 46_106_351;
pub const XLAYER_UNISWAP_V4_POOL_MANAGER: Address = address!("360e68faccca8ca495c1b759fd9eee466db9fb32");
pub const XLAYER_UNISWAP_V4_FROM_BLOCK: u64 = 46_106_392;
pub const XLAYER_POTATOSWAP_V2_FACTORY: Address = address!("630db8e822805c82ca40a54dae02dd5ac31f7fcf");
pub const XLAYER_POTATOSWAP_V2_ROUTER: Address = address!("881fb2f98c13d521009464e7d1cbf16e1b394e8e");

pub const XLAYER_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::XLayer,
    weth: XLAYER_WOKB,
    usdc: XLAYER_USDC,
    usds: None,
    susds: None,
    default_rpc_endpoints: &[
        "https://rpc.xlayer.tech",
        "https://xlayerrpc.okx.com",
    ],
    dexes: &[
        // Metric propAMM (oracle-guided bins; factory enumeration, on-chain verified).
        DexEntry::metric("metric", METRIC_FACTORY, METRIC_QUOTER, METRIC_SIMPLE_ROUTER, ""),
        // Linear mint/redeem legs: wrapped-native wrap/unwrap
        // (+ Aave aTokens where a Pool is registered).
        DexEntry::linear("linear_mint_redeem"),
        DexEntry::onchain_v3(
            "uniswap_v3",
            XLAYER_UNISWAP_V3_FACTORY,
            XLAYER_UNISWAP_V3_QUOTER_V2,
            XLAYER_UNISWAP_V3_FROM_BLOCK,
        )
        .with_router(XLAYER_UNISWAP_V3_ROUTER)
        .with_block_page(100),
        DexEntry::onchain_v4("uniswap_v4", XLAYER_UNISWAP_V4_POOL_MANAGER, XLAYER_UNISWAP_V4_FROM_BLOCK)
            .with_block_page(100),
        DexEntry::onchain_v2("potatoswap_v2", XLAYER_POTATOSWAP_V2_FACTORY)
            .with_router(XLAYER_POTATOSWAP_V2_ROUTER),
    ],
};

// --- Soneium mainnet (chain id 1868) ---
// Sony OP-Stack L2, ETH gas (head ~32.1M at wiring time). Long-tail add
// 2026-12-15 reusing the Ink Velodrome/Uniswap wiring: the superchain
// leaf factories and the Uniswap V4 deployment are at the same
// deterministic addresses as Ink (official Velodrome superchain /
// Uniswap deployments lists), all verified on-chain 2026-12-15
// (V2 allPoolsLength=96, Router.weth()=WETH predeploy, CL Quoter
// factory() matches, V4 PoolManager code + owner present).
// usdc slot holds bridged USDC.e 0xba99…c369 (symbol USDC.e, 6 decimals,
// paired with WETH in Velodrome V2 pool #0; provisional like Scroll).
// CLFactory deploy block 21,820,501, V4 PoolManager deploy 2,473,300
// (archive eth_getCode binary search). Official RPC caps eth_getLogs at
// 1,000 blocks; publicnode's Soneium endpoint demands a token for
// archive getLogs, so the official endpoint stands alone at page=1,000
// (full CL history ~10k windows, V4 ~29.6k — bound with
// CL_FROM_BLOCK/V4_FROM_BLOCK or a keyed RPC).
pub const SONEIUM_USDC_E: Address = address!("ba9986d2381edf1da03b0b9c1f8b00dc4aacc369");
pub const SONEIUM_VELODROME_CL_FROM_BLOCK: u64 = 21_820_501;
pub const SONEIUM_UNISWAP_V4_FROM_BLOCK: u64 = 2_473_300;
// Soneium venues added 2026-12-16: Uniswap V3 (official RFC, Labs deploy;
// quoter/router factory() match, live WETH/USDC.e quote; factory deploy
// 3,254,740 — full scan is ~29k windows at the 1,000-block getLogs cap,
// bound with V3_FROM_BLOCK) and Uniswap V2 (allPairsLength=19, router
// factory/WETH match, WETH/USDC.e reserves live).
pub const SONEIUM_UNISWAP_V3_FACTORY: Address = address!("42ae7ec7ff020412639d443e245d936429fbe717");
pub const SONEIUM_UNISWAP_V3_QUOTER_V2: Address = address!("3e6c707d0125226ff60f291b6bd1404634f00aba");
pub const SONEIUM_UNISWAP_V3_ROUTER: Address = address!("7e40db01736f88464e5f4e42394f3d5bbb6705b9");
pub const SONEIUM_UNISWAP_V3_FROM_BLOCK: u64 = 3_254_740;
pub const SONEIUM_UNISWAP_V2_FACTORY: Address = address!("97febbc2adbd5644ba22736e962564b23f5828ce");
pub const SONEIUM_UNISWAP_V2_ROUTER: Address = address!("273f68c234fa55b550b40e563c4a488e0d334320");
// Kyo Finance (official docs.kyo.finance contract-addresses; verified
// on-chain 2026-12-23): ve(3,3) veDEX whose pools are plain Uniswap
// V2/V3 forks — V2 factory allPairsLength=1,177, pair `stable()` reverts
// (not Solidly), router `factory()` matches; V3 factory matches the live
// WETH/USDC.e pool's `factory()` (fee 3000 / ts 60), getPool live at fee
// 100/500/3000/10000, QuoterV2 fee-keyed quote works (0.01 WETH ->
// 15.139 USDC.e), SwapRouter `factory()` matches. V3 factory deploy
// block 1,820,393 (archive eth_getCode binary search); the official RPC
// caps eth_getLogs at 1,000 blocks, so the PoolCreated scan is ~32k
// windows unbounded — bound with V3_FROM_BLOCK or a keyed RPC.
pub const SONEIUM_KYO_V2_FACTORY: Address = address!("C3d4fA777308412CbA0520c4034Ad3567de852dF");
pub const SONEIUM_KYO_V2_ROUTER: Address = address!("3c56C7C1Bfd9dbC14Ab04935f409d49D3b7A802E");
pub const SONEIUM_KYO_V3_FACTORY: Address = address!("137841043180BBA8EF52828F9030D1b7fE065F95");
pub const SONEIUM_KYO_V3_QUOTER_V2: Address = address!("60eb4B04932797374a291380349008dc8cc40426");
pub const SONEIUM_KYO_V3_ROUTER: Address = address!("0dC73Fe1341365929Ed8a89Dd47097A9FDD254D0");
pub const SONEIUM_KYO_V3_FROM_BLOCK: u64 = 1_820_393;

pub const SONEIUM_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Soneium,
    weth: address!("4200000000000000000000000000000000000006"),
    usdc: SONEIUM_USDC_E,
    usds: None,
    susds: None,
    default_rpc_endpoints: &["https://rpc.soneium.org"],
    dexes: &[
        DexEntry::onchain_solidly("velodrome_v2", INK_VELODROME_V2_FACTORY).with_router(INK_VELODROME_V2_ROUTER),
        DexEntry::onchain_slipstream(
            "velodrome_cl",
            INK_VELODROME_CL_FACTORY,
            INK_VELODROME_CL_QUOTER,
            SONEIUM_VELODROME_CL_FROM_BLOCK,
        )
        .with_router(INK_VELODROME_CL_ROUTER)
        .with_block_page(1_000),
        DexEntry::onchain_v4("uniswap_v4", INK_UNISWAP_V4_POOL_MANAGER, SONEIUM_UNISWAP_V4_FROM_BLOCK)
            .with_block_page(1_000),
        DexEntry::onchain_v3("uniswap_v3", SONEIUM_UNISWAP_V3_FACTORY, SONEIUM_UNISWAP_V3_QUOTER_V2, SONEIUM_UNISWAP_V3_FROM_BLOCK)
            .with_router(SONEIUM_UNISWAP_V3_ROUTER)
            .with_block_page(1_000),
        DexEntry::onchain_v2("uniswap_v2", SONEIUM_UNISWAP_V2_FACTORY)
            .with_router(SONEIUM_UNISWAP_V2_ROUTER),
        // Kyo V2 (plain UniV2 fork, 1,177 pairs) + V3 (standard fee-keyed
        // UniV3 fork; see SONEIUM_KYO_* note for the scan bound).
        DexEntry::onchain_v2("kyo_v2", SONEIUM_KYO_V2_FACTORY)
            .with_router(SONEIUM_KYO_V2_ROUTER),
        DexEntry::onchain_v3("kyo_v3", SONEIUM_KYO_V3_FACTORY, SONEIUM_KYO_V3_QUOTER_V2, SONEIUM_KYO_V3_FROM_BLOCK)
            .with_router(SONEIUM_KYO_V3_ROUTER)
            .with_block_page(1_000),
        // Sake Finance (Aave fork) aToken linear legs.
        DexEntry::linear("linear_mint_redeem"),
    ],
};

// --- Plasma mainnet (chain id 9745) ---
// Stablecoin-focused L1, XPL gas (head ~41.0M at wiring time, gas price
// ~9.0M wei). All addresses verified on-chain 2026-12-22 against official
// sources (code presence + live reads):
// - WXPL is the wrapped native (symbol WXPL, 18 decimals); the usdc slot
//   holds USDT0 (symbol USDT0, 6 decimals), the canonical Plasma
//   stablecoin and the deepest quote asset on every venue below.
// - Uniswap V3 (GFX Labs deployment, Uniswap governance official list;
//   Oku Trade frontend): router/quoter `factory()` match the factory,
//   router `WETH9()` == WXPL, live pools' `factory()` match too.
//   Factory deploy block 430,127 (archive eth_getCode binary search).
//   Full PoolCreated scan would be ~4,050 windows at the official RPC's
//   ~10k-block eth_getLogs cap (50k returns HTTP 413; ~1.25s/req from
//   the VM), so discovery is GeckoTerminal-seeded (`plasma/
//   oku-trade-plasma`, factory-verified) like Monad — GT lists ~19
//   pools, the flagship USDT0/WXPL pair at $0.39M/$1.11M reserve.
// - Curve NG factories (official docs.curve.finance deployments.json,
//   plasma section): stableswap / twocrypto / tricrypto.
// - Fluid DEX (official Instadapp deployments.md): DexReservesResolver
//   at the same deterministic address as Ethereum/Arbitrum/Base/Polygon.
// RPC: only the official endpoint answered from the VM (publicnode/dRPC/
// thirdweb Plasma endpoints refused); it is rate-limited, so resident
// profiles should expect ~1s+ request latency.
pub const PLASMA_WXPL: Address = address!("6100E367285b01F48D07953803A2d8dCA5D19873");
pub const PLASMA_USDT0: Address = address!("B8CE59FC3717ada4C02eaDF9682A9e934F625ebb");
pub const PLASMA_UNISWAP_V3_FACTORY: Address = address!("cb2436774C3e191c85056d248EF4260ce5f27A9D");
pub const PLASMA_UNISWAP_V3_ROUTER: Address = address!("807F4E281B7A3B324825C64ca53c69F0b418dE40");
pub const PLASMA_UNISWAP_V3_QUOTER_V2: Address = address!("aa52bB8110fE38D0d2d2AF0B85C3A3eE622CA455");
pub const PLASMA_CURVE_STABLE_FACTORY: Address = address!("8271e06E5887FE5ba05234f5315c19f3Ec90E8aD");
pub const PLASMA_CURVE_TWOCRYPTO_FACTORY: Address = address!("e7FBd704B938cB8fe26313C3464D4b7B7348c88C");
pub const PLASMA_CURVE_TRICRYPTO_FACTORY: Address = address!("6E28493348446503db04A49621d8e6C9A40015FB");

pub const PLASMA_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Plasma,
    weth: PLASMA_WXPL,
    usdc: PLASMA_USDT0,
    usds: None,
    susds: None,
    default_rpc_endpoints: &["https://rpc.plasma.to"],
    dexes: &[
        // Linear mint/redeem legs: wrapped-native wrap/unwrap
        // (+ Aave aTokens where a Pool is registered).
        DexEntry::linear("linear_mint_redeem"),
        DexEntry::geckoterminal_v3(
            "uniswap_v3",
            "plasma/oku-trade-plasma",
            PLASMA_UNISWAP_V3_FACTORY,
            Some(PLASMA_UNISWAP_V3_QUOTER_V2),
        )
        .with_router(PLASMA_UNISWAP_V3_ROUTER),
        DexEntry::curve_onchain("curve_stableswap_ng", PLASMA_CURVE_STABLE_FACTORY),
        DexEntry::curve_twocrypto_onchain("curve_twocrypto_ng", PLASMA_CURVE_TWOCRYPTO_FACTORY),
        DexEntry::curve_crypto_onchain("curve_tricrypto_ng", PLASMA_CURVE_TRICRYPTO_FACTORY),
        DexEntry::fluid("fluid_dex", FLUID_DEX_RESERVES_RESOLVER),
    ],
};

// --- Fraxtal mainnet (chain id 252) ---
// Frax OP-Stack L2, FRAX gas (head ~45.6M at wiring). Addresses from Frax
// docs (docs.frax.com frax-tokens / Fraxswap) + Curve AddressProvider
// (0x5ffe…5E98 ids 11/12/13), verified on-chain 2026-12-22:
// Fraxswap factory allPairsLength=432, router WETH()=WFRAX (fc…02);
// Curve pool_counts stableswap=100, twocrypto=92, tricrypto=58.
// weth slot = WFRAX, usdc slot = frxUSD (both 18 dec, Frax docs) — the
// chain's anchor pair; WETH predeploy (4200…06) exists but is not the
// gas/anchor token. RPCs: official rpc.frax.com + publicnode (both
// answered eth_chainId=0xfc; rpc.frax.com drops connections under load).
pub const FRAXTAL_WFRAX: Address = address!("fc00000000000000000000000000000000000002");
pub const FRAXTAL_FRXUSD: Address = address!("fc00000000000000000000000000000000000001");
pub const FRAXTAL_FRAXSWAP_FACTORY: Address = address!("e30521fe7f3beb6ad556887b50739d6c7ca667e6");
pub const FRAXTAL_FRAXSWAP_ROUTER: Address = address!("7ae2a0f3d9ef911a0a3f726fa9fbfca25dc18f7a");
pub const FRAXTAL_CURVE_STABLE_FACTORY: Address = address!("d2002373543ce3527023c75e7518c274a51ce712");
pub const FRAXTAL_CURVE_TRICRYPTO_FACTORY: Address = address!("c9fe0c63af9a39402e8a5514f9c43af0322b665f");

pub const FRAXTAL_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Fraxtal,
    weth: FRAXTAL_WFRAX,
    usdc: FRAXTAL_FRXUSD,
    usds: None,
    susds: None,
    default_rpc_endpoints: &[
        "https://rpc.frax.com",
        "https://fraxtal-rpc.publicnode.com",
    ],
    dexes: &[
        // Fraxswap — Uniswap V2 fork (TWAMM feature aside, pair/reserve
        // interface is V2; execution router verified WETH()=WFRAX).
        DexEntry::onchain_v2("fraxswap_v2", FRAXTAL_FRAXSWAP_FACTORY).with_router(FRAXTAL_FRAXSWAP_ROUTER),
        // Curve NG factories (AddressProvider ids 12/13/11; twocrypto is
        // the canonical CURVE_TWOCRYPTO_NG_FACTORY).
        DexEntry::curve_onchain("curve_stableswap_ng", FRAXTAL_CURVE_STABLE_FACTORY),
        DexEntry::curve_twocrypto_onchain("curve_twocrypto_ng", CURVE_TWOCRYPTO_NG_FACTORY),
        DexEntry::curve_crypto_onchain("curve_tricrypto_ng", FRAXTAL_CURVE_TRICRYPTO_FACTORY),
    ],
};

// --- Solana mainnet-beta (NOT EVM) ---
//
// Pools are Raydium/Orca AMMs discovered via their public APIs + Solana
// JSON-RPC account reads (`crate::solana`); there is no Multicall3, no
// swap router, and no flash leg (own-capital sizing). The `weth`/`usdc`
// Address fields are unused placeholders (zero); the profit-token anchor is
// wSOL as `TokenId::Solana`. `default_rpc_endpoints[0]` holds the Solana
// JSON-RPC URL (env-overridable via `SOLANA_RPC_URL`); `dexes` is empty
// because Solana discovery dispatches on `ChainKind::Solana`, not the EVM
// `DexEntry` registry (DexEntry count unchanged).
pub const SOLANA_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Solana,
    weth: Address::ZERO,
    usdc: Address::ZERO,
    usds: None,
    susds: None,
    default_rpc_endpoints: &["https://api.mainnet-beta.solana.com"],
    dexes: &[],
};

/// Get the configuration for a specific chain.
pub fn get_config(chain: Chain) -> &'static ChainConfig {
    match chain {
        Chain::Ethereum => &ETHEREUM_CONFIG,
        Chain::Arbitrum => &ARBITRUM_CONFIG,
        Chain::Optimism => &OPTIMISM_CONFIG,
        Chain::Base => &BASE_CONFIG,
        Chain::Polygon => &POLYGON_CONFIG,
        Chain::Monad => &MONAD_CONFIG,
        Chain::Unichain => &UNICHAIN_CONFIG,
        Chain::Zksync => &ZKSYNC_CONFIG,
        Chain::Sepolia => &SEPOLIA_CONFIG,
        Chain::ArbitrumSepolia => &ARBITRUM_SEPOLIA_CONFIG,
        Chain::BaseSepolia => &BASE_SEPOLIA_CONFIG,
        Chain::OptimismSepolia => &OPTIMISM_SEPOLIA_CONFIG,
        Chain::BscTestnet => &BSC_TESTNET_CONFIG,
        Chain::AvalancheFuji => &AVALANCHE_FUJI_CONFIG,
        Chain::Kaia => &KAIA_CONFIG,
        Chain::KaiaKairos => &KAIA_KAIROS_CONFIG,
        Chain::Kava => &KAVA_CONFIG,
        Chain::KavaTestnet => &KAVA_TESTNET_CONFIG,
        Chain::Tempo => &TEMPO_CONFIG,
        Chain::TempoTestnet => &TEMPO_TESTNET_CONFIG,
        Chain::Arc => &ARC_CONFIG,
        Chain::Osmosis => &OSMOSIS_CONFIG,
        Chain::Neutron => &NEUTRON_CONFIG,
        Chain::Robinhood => &ROBINHOOD_CONFIG,
        Chain::Elysium => &ELYSIUM_CONFIG,
        Chain::ArcMainnet => &ARC_MAINNET_CONFIG,
        Chain::Bsc => &BSC_CONFIG,
        Chain::Avalanche => &AVALANCHE_CONFIG,
        Chain::Mantle => &MANTLE_CONFIG,
        Chain::Berachain => &BERACHAIN_CONFIG,
        Chain::Linea => &LINEA_CONFIG,
        Chain::Sonic => &SONIC_CONFIG,
        Chain::Scroll => &SCROLL_CONFIG,
        Chain::Ink => &INK_CONFIG,
        Chain::XLayer => &XLAYER_CONFIG,
        Chain::Soneium => &SONEIUM_CONFIG,
        Chain::Plasma => &PLASMA_CONFIG,
        Chain::HyperEvm => &HYPEREVM_CONFIG,
        Chain::Fraxtal => &FRAXTAL_CONFIG,
        Chain::Solana => &SOLANA_CONFIG,
    }
}

/// Default subgraph TVL floor (USD) for V2/V3 pool discovery, per chain. Used
/// when `V2_MIN_TVL`/`V3_MIN_TVL` are unset.
///
/// Established, deep-liquidity chains keep a high $1M floor so the default
/// `cargo run` doesn't pull thousands of mid-tail pools and stall the on-chain
/// refresh. Newer/thinner chains (Unichain, Monad, Kaia, Kava, Tempo, testnets)
/// where the top pool is far below $1M default to $1 — high enough to exclude
/// sub-cent dust (which would otherwise explode the refresh) yet low enough to
/// reach the real mid/long-tail. The engine's on-chain liquidity filter trims
/// whatever dust slips through.
pub fn default_min_tvl_usd(chain: Chain) -> u64 {
    match chain {
        Chain::Ethereum
        | Chain::Arbitrum
        | Chain::Optimism
        | Chain::Base
        | Chain::Polygon
        | Chain::Bsc
        | Chain::Avalanche
        | Chain::Mantle => 1_000_000,
        // Thin / emerging chains + testnets: $1 floor.
        _ => 1,
    }
}

// Uniswap V4 PoolManager (singleton, same on all chains)
pub const V4_POOL_MANAGER: Address = address!("000000000004444c5dc75cB358380D2e3dE08A90");

// Uniswap V2 Router  (UniversalRouter が主流だが互換性のため V2 Router も)
pub const UNISWAP_V2_ROUTER: Address = address!("7a250d5630B4cF539739dF2C5dAcb4c659F2488D");

// Uniswap V3 Router
pub const UNISWAP_V3_ROUTER: Address = address!("E592427A0AEce92De3Edee1F18E0157C05861564");

/// Uniswap V3 **SwapRouter02** per chain (V02 — `exactInputSingle` has no
/// `deadline` field; this is what's deployed on Sepolia and mainnet, and what
/// `ArbitrageRouter._execV3Swap` targets). NOT the legacy V1 SwapRouter above.
pub fn uniswap_v3_router(chain: Chain) -> Address {
    match chain {
        Chain::Sepolia => address!("3bfa4769fb09eefc5a80d6e87c3b9c650f7ae48e"),
        // Base/OP Sepolia SwapRouter02 (official; router.factory()/WETH9()
        // verified on-chain 2026-12-14).
        Chain::BaseSepolia | Chain::OptimismSepolia => address!("94cC0AaC535CCDB3C01d6787D6413C739ae12bc4"),
        // Arbitrum Sepolia SwapRouter02 (official; factory()/WETH9() verified).
        Chain::ArbitrumSepolia => address!("101F443B4d1b059569D643917553c771E1b9663E"),
        // PancakeSwap V3 SwapRouter on BSC testnet.
        Chain::BscTestnet => address!("1b81D678ffb9C0263b24A97847620C99d213eB14"),
        // DragonSwap V3 SwapRouter (PancakeV3 fork) — same address on Kaia & Kairos.
        Chain::Kaia | Chain::KaiaKairos => address!("A324880f884036E3d21a09B90269E1aC57c7EC8a"),
        // Kinetix V3 SwapRouter02 on Kava.
        Chain::Kava | Chain::KavaTestnet => KINETIX_V3_ROUTER,
        // Uniswap SwapRouter02 on Tempo.
        Chain::Tempo | Chain::TempoTestnet => TEMPO_SWAP_ROUTER02,
        // Uniswap SwapRouter02 on Unichain (chain-specific deployment, not the
        // mainnet address).
        Chain::Unichain => UNICHAIN_V3_SWAP_ROUTER02,
        // Uniswap SwapRouter02 on Robinhood Chain (chain-specific deployment).
        Chain::Robinhood => ROBINHOOD_UNIV3_SWAP_ROUTER,
        // Uniswap SwapRouter02 on Elysium (chain-specific deployment).
        Chain::Elysium => ELYSIUM_UNIV3_SWAP_ROUTER,
        // Uniswap SwapRouter02 on Arc mainnet (chain-specific deployment).
        Chain::ArcMainnet => ARC_MAINNET_UNIV3_SWAP_ROUTER,
        // Uniswap SwapRouter02 on X Layer (factory()/WETH9() verified 2026-12-15).
        Chain::XLayer => XLAYER_UNISWAP_V3_ROUTER,
        // Uniswap SwapRouter02 on Plasma (factory()/WETH9() verified 2026-12-22).
        Chain::Plasma => PLASMA_UNISWAP_V3_ROUTER,
        // Uniswap SwapRouter02 on HyperEVM (official deployment docs;
        // factory()/WETH9() verified 2026-12-22).
        Chain::HyperEvm => HYPEREVM_UNIV3_SWAP_ROUTER02,
        // Uniswap SwapRouter02 on Monad (official deployments docs;
        // factory()/WETH9() verified 2026-12-27). The canonical
        // 0x68b3…45 fallback is NOT a router on Monad.
        Chain::Monad => MONAD_UNISWAP_V3_ROUTER,
        // Uniswap SwapRouter02 on Mantle (official deployments list;
        // factory()/WETH9() verified 2026-12-27). The canonical
        // 0x68b3…45 fallback has no code on Mantle.
        Chain::Mantle => MANTLE_UNIV3_ROUTER,
        _ => address!("68b3465833fb72a70ecdf485e0e4c7bd8665fc45"),
    }
}

/// Per-chain Uniswap-V2-fork router (target for V2 swap legs). DragonSwap on
/// Kaia, Kinetix on Kava, canonical UniswapV2 elsewhere.
pub fn uniswap_v2_router(chain: Chain) -> Address {
    match chain {
        Chain::Kaia | Chain::KaiaKairos => DRAGONSWAP_V2_ROUTER,
        Chain::AvalancheFuji => FUJI_LFJ_V1_ROUTER,
        Chain::Kava | Chain::KavaTestnet => KINETIX_V2_ROUTER,
        // Tempo's SwapRouter02 handles V2 too (execution not yet supported).
        Chain::Tempo | Chain::TempoTestnet => TEMPO_SWAP_ROUTER02,
        // Unichain has a first-party Uniswap V2 deployment with a chain-specific
        // router address (NOT the canonical mainnet UniswapV2 router).
        Chain::Unichain => UNICHAIN_V2_ROUTER02,
        // Robinhood Chain's first-party Uniswap V2 Router02 (chain-specific).
        Chain::Robinhood => ROBINHOOD_UNIV2_ROUTER,
        // Elysium's first-party Uniswap V2 Router02 (chain-specific).
        Chain::Elysium => ELYSIUM_UNIV2_ROUTER,
        // Arc mainnet's first-party Uniswap V2 Router02 (chain-specific).
        Chain::ArcMainnet => ARC_MAINNET_UNIV2_ROUTER,
        // HyperSwap V2 router on HyperEVM (Camelot form — execution
        // encoding routes it via the Camelot V2 leg, see
        // `is_camelot_v2_router`).
        Chain::HyperEvm => HYPEREVM_HYPERSWAP_V2_ROUTER,
        _ => UNISWAP_V2_ROUTER,
    }
}

// --- Kinetix Finance (Uniswap V2/V3 fork) on Kava — kinetixfi/v3-deploy-scripts.
/// Kinetix V3 factory (PoolCreated enumeration).
pub const KINETIX_V3_FACTORY: Address = address!("2dBB6254231C5569B6A4313c6C1F5Fe1340b35C2");
/// Kinetix V3 QuoterV2 (accurate on-chain quotes).
pub const KINETIX_V3_QUOTER_V2: Address = address!("fa737a10f74831aA3cC1D4e3BdcC6aF997f16CCD");
/// Kinetix V3 SwapRouter02.
pub const KINETIX_V3_ROUTER: Address = address!("c8f22018D3c5f5A4101fB1448d5E5CcdDA4f123e");
/// Kinetix V2 factory (allPairs enumeration).
pub const KINETIX_V2_FACTORY: Address = address!("E8E917BC80A26CDacc9aA42C0F4965d2E1Fa52da");
/// Kinetix V2 Router02.
pub const KINETIX_V2_ROUTER: Address = address!("A95612940e99260f9f7Aa66b91B4754881A663e9");

// --- Equilibre (Solidly/ve(3,3) fork) on Kava — equilibre-finance/contracts.
/// Equilibre PairFactory (allPairs enumeration; getFee(bool)·100 = fee_ppm).
pub const EQUILIBRE_FACTORY: Address = address!("A138FAFc30f6Ec6980aAd22656F2F11C38B56a95");
/// Equilibre Router (Solidly V1 Route `{from,to,stable}` — verified on-chain).
pub const EQUILIBRE_ROUTER: Address = address!("1bE24971f67F7f3E02E43F3Fb167EA55Cdc072C1");

/// Per-chain Solidly-fork router (target for Solidly swap legs). `None` where no
/// Solidly DEX is deployed.
pub fn solidly_router(chain: Chain) -> Option<Address> {
    match chain {
        Chain::Kava | Chain::KavaTestnet => Some(EQUILIBRE_ROUTER),
        _ => None,
    }
}

// --- Tempo (Uniswap V2/V3 on chain 4217) — verified on-chain.
/// pathUSD predeploy (the canonical USD quote token; 6 decimals).
pub const TEMPO_PATHUSD: Address = address!("20C0000000000000000000000000000000000000");
pub const TEMPO_UNIV2_FACTORY: Address = address!("f9EC577a4E45B5278BB7Cf60FCBc20c3acAef68f");
pub const TEMPO_UNIV3_FACTORY: Address = address!("24a3d4757E330890A8b8978028c9e58E04611fd6");
pub const TEMPO_UNIV3_QUOTER_V2: Address = address!("53ab5d7a69db158f621b43ee70423da1e1403c2a");
/// Uniswap SwapRouter02 on Tempo (handles V2 + V3). NOTE: execution on Tempo is
/// not yet supported — no native gas token (TIP-20 fee tokens, tx type 0x54).
pub const TEMPO_SWAP_ROUTER02: Address = address!("7e9d53081e961201837336bcd81f52ae92691a8f");

/// DragonSwap V2 Router (PancakeV2 fork) — same address on Kaia & Kairos. Target
/// for V2 swap legs in [`crate::registry::DexFamily::UniswapV2`] execution.
pub const DRAGONSWAP_V2_ROUTER: Address = address!("8203cBc504CE43c3Cad07Be0e057f25B1d4DB578");

/// `DragonArbExecutor` (V4-independent V2/V3 cycle executor) per chain. `None`
/// where it isn't deployed. Kairos testnet deploy verified on-chain.
pub fn dragon_arb_executor(chain: Chain) -> Option<Address> {
    match chain {
        Chain::KaiaKairos => Some(address!("be255A932aD07119eE01eb71590b567E5CC186b7")),
        // Deployed 2026-12-15 from the Kairos runtime bytecode (no
        // immutables): BSC testnet tx 0xcfc67f64..., Fuji tx 0x20baa629....
        // Neither chain has a Uniswap V4 PoolManager, so the V4
        // flash-accounting ArbitrageRouter cannot run there.
        // Redeployed 2026-12-15 with Kind 4-8 (LB/Fluid/Infinity/Aave/Rocket):
        // tx 0x034aa4f4..., runtime 15,608 bytes.
        Chain::BscTestnet => Some(address!("e11a5d941754e36def142fab8c4885c8b58d34cc")),
        Chain::AvalancheFuji => Some(address!("52bff86a7104efc11ba57208ef7d3ea0baeb9121")),
        // Chain::Kaia => Some(...) once deployed on mainnet.
        _ => None,
    }
}

/// `ArbitrageRouter` (V4 flash-accounting, sentinel 1-23 incl. Liquidity
/// Book 19 / Fluid 20 / Infinity 21 / Aave 22 / rETH 23) testnet
/// deployments, redeployed 2026-12-15 from the integrated
/// contracts/src/ArbitrageRouter.sol (solc 0.8.28, runtime 22,069 bytes).
/// Sepolia E2E solver-detect -> execute proven same day
/// (tx 0xb752272b..., estimate == balance delta). Mainnet: NOT deployed;
/// pass via ARBITRAGE_ROUTER env once deployed there.
pub fn arbitrage_router_testnet(chain: Chain) -> Option<Address> {
    match chain {
        // deploy tx 0xe452ca3a...
        Chain::Sepolia => Some(address!("cbc4774f83d038d132a75ae7d828bc9f1d08cb86")),
        Chain::ArbitrumSepolia => Some(address!("87CedD093A36d0a876B0Ea1a90729C6b3982e092")),
        // deploy tx 0x934ba164...
        Chain::BaseSepolia => Some(address!("f308d79d45d6b0d0f7d047392e89cbc101ee7382")),
        _ => None,
    }
}

/// DragonSwap V3 QuoterV2 on Kaia (PancakeV3 fork). Same QuoterV2 interface as
/// Uniswap V3, so the existing `IQuoterV2` ABI works. Verified deployed on-chain.
pub const DRAGONSWAP_V3_QUOTER_V2: Address = address!("673d88960D320909af24db6eE7665aF223fec060");

/// DragonSwap V2 factory (PancakeV2 fork) on Kaia — used for on-chain pool
/// enumeration since the subgraph is unavailable.
pub const DRAGONSWAP_V2_FACTORY: Address = address!("224302153096E3ba16c4423d9Ba102D365a94B2B");

/// DragonSwap V3 factory (PancakeV3 fork) on Kaia.
pub const DRAGONSWAP_V3_FACTORY: Address = address!("7431A23897ecA6913D5c81666345D39F27d946A4");

/// KLAYswap (Ozys) factory on Kaia — custom constant-product AMM, enumerated via
/// getPoolCount/getPoolAddress. Quotes use the pool's on-chain `estimatePos`.
pub const KLAYSWAP_FACTORY: Address = address!("C6a2Ad8cc6e4A7E08fC37cC5954be07d499E7654");

// Global defaults for backward compatibility where chain is not easily accessible
pub const WETH_ADDRESS: Address = ETHEREUM_CONFIG.weth;
pub const USDC_ADDRESS: Address = ETHEREUM_CONFIG.usdc;
pub const USDS_ADDRESS: Address = ETHEREUM_CONFIG.usds.unwrap();
pub const SUSDS_ADDRESS: Address = ETHEREUM_CONFIG.susds.unwrap();
pub const DEFAULT_RPC_ENDPOINTS: &[&str] = ETHEREUM_CONFIG.default_rpc_endpoints;
/// Uniswap V2/V3 subgraph URLs. No API key is bundled: set
/// `SUBGRAPH_URL` / `V3_SUBGRAPH_URL` directly, or `GRAPH_API_KEY` to
/// build the gateway URL from the well-known subgraph ids.
pub fn uniswap_v2_subgraph_url() -> Option<String> {
    subgraph_url_from_env("SUBGRAPH_URL", "A3Np3RQbaBA6oKJgiwDJeo5T3zrYfGHPWFYayMwtNDum")
}
pub fn uniswap_v3_subgraph_url() -> Option<String> {
    subgraph_url_from_env("V3_SUBGRAPH_URL", "5zvR82QoaXYFyDEKLZ9t6v9adgnptxYpKpSbxtgVENFV")
}
fn subgraph_url_from_env(url_env: &str, subgraph_id: &str) -> Option<String> {
    if let Ok(url) = std::env::var(url_env) {
        if !url.trim().is_empty() {
            return Some(url);
        }
    }
    std::env::var("GRAPH_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
        .map(|k| build_subgraph_url(subgraph_id, &k))
}

/// Uniswap V3 QuoterV2 — accurate on-chain swap quotes including tick crossing.
/// Use this instead of the in-memory constant-product approximation when accuracy matters.
pub const UNISWAP_V3_QUOTER_V2: Address = address!("61fFE014bA17989E743c5F6cB21bF9697530B21e");

// --- SushiSwap (Ethereum) ---
// V2 is enumerated on-chain via `allPairs` (~4.6k pairs, fast multicall). V3 is
// listed from a Messari-schema subgraph (Sushi has no Uniswap-schema gateway
// subgraph), with its on-chain QuoterV2 attached for exact quotes.
/// SushiSwap V2 factory (UniswapV2 fork, 0.3% fee). ~4.6k pairs via `allPairs`.
pub const SUSHISWAP_V2_FACTORY: Address = address!("C0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac");
/// SushiSwap V3 QuoterV2. Verified on-chain: `factory()` -> Sushi V3 factory,
/// `WETH9()` -> WETH. Same QuoterV2 interface as Uniswap V3.
pub const SUSHISWAP_V3_QUOTER_V2: Address = address!("64e8802FE490fa7cc61d3463958199161Bb608A7");
/// SushiSwap V3 Ethereum subgraph (Messari `liquidityPools` schema), verified
/// queryable on the decentralized gateway.
pub const SUSHISWAP_V3_SUBGRAPH_ID: &str = "2tGWMrDha4164KkFAfkU3rDCtuxGb4q1emXmFdLLzJ8x";
/// SushiSwap V2 router (execution leg target). Verified: `factory()` -> Sushi V2
/// factory. The ArbitrageRouter is router-agnostic — the V2 swap leg uses
/// whatever router address the calldata carries.
pub const SUSHISWAP_V2_ROUTER: Address = address!("d9e1cE17f2641f24aE83637ab66a2cca9C378B9F");
/// SushiSwap V3 SwapRouter (execution leg target). Verified: `factory()` -> Sushi
/// V3 factory. Same `exactInputSingle` (no-deadline) ABI as Uniswap SwapRouter02.
pub const SUSHISWAP_V3_ROUTER: Address = address!("2214A42d8e2A1d20635c2cb0664422c528B6A432");

// --- Balancer V2 ---
/// Balancer V2 Vault — the singleton entry point for every Balancer pool (same
/// address on all chains). Pools are discovered by scanning its
/// `PoolRegistered` logs (GraphQL API fallback; see `discovery::balancer`);
/// exact quotes use `Vault.queryBatchSwap` via eth_call, and live balances
/// via `Vault.getPoolTokens`.
pub const BALANCER_V2_VAULT: Address = address!("BA12222222228d8Ba445958a75a0704d566BF2C8");
/// Scan starts for Balancer on-chain discovery, measured 2026-12-15.
/// Arbitrum: the Vault's first `PoolRegistered` block (eth_getLogs over
/// [0, 10M) on arb1.arbitrum.io; 1,713 registrations total to head
/// 533,401,100). The other chains' public endpoints refuse the wide
/// historical getLogs that locating the first registration needs
/// (publicnode archive-gated, drpc free plan 100-block cap), so their
/// starts are the Vault's first-code (deployment) block, binary-searched
/// via archive `eth_getCode` — the first `PoolRegistered` is at/after
/// deployment, so the scan is exact and only pays for empty windows
/// between deployment and the first pool.
pub const ETHEREUM_BALANCER_FROM_BLOCK: u64 = 12_272_146;
pub const ARBITRUM_BALANCER_FROM_BLOCK: u64 = 224_873;
pub const POLYGON_BALANCER_FROM_BLOCK: u64 = 15_832_990;
pub const AVALANCHE_BALANCER_FROM_BLOCK: u64 = 26_386_141;
/// Optimism Vault first-code block (archive `eth_getCode` binary search,
/// 2026-12-22; code present, 24,512 B). Public OP endpoints are flaky for
/// wide historical getLogs from the operator VM, so the full scan is
/// ~15k 10k-windows — bound with BALANCER_FROM_BLOCK/TO_BLOCK or use
/// BALANCER_DISCOVERY=api where reachable.
pub const OPTIMISM_BALANCER_FROM_BLOCK: u64 = 7_003_431;
/// Balancer V3 Vault (live balances) + Router (single-token exact-in quote). V3
/// STABLE pools (where Balancer's stable liquidity migrated) use the pool address
/// as the id and quote via the Router, not the V2 Vault.
pub const BALANCER_V3_VAULT: Address = address!("bA1333333333a1BA1108E8412f11850A5C319bA9");
pub const BALANCER_V3_ROUTER: Address = address!("AE563E3f8219521950555F5962419C8919758Ea2");

/// Curve StableSwap-NG factory (Ethereum) — `pool_count`/`pool_list`/`get_coins`
/// enumeration. NG pools reuse `CurvePool` (same `get_dy(int128,int128,uint256)`).
pub const CURVE_STABLE_NG_FACTORY: Address = address!("6A8cbed756804B16E05E741eDaBd5cB544AE21bf");
/// Curve Tricrypto-NG (CryptoSwap) factory — 3-coin pools; `get_dy` takes uint256
/// indices and `get_coins` returns a fixed `address[3]`.
pub const CURVE_TRICRYPTO_NG_FACTORY: Address = address!("0c0e5f2fF0ff18a3be9b835635039256dC4B4963");
pub const CURVE_TWOCRYPTO_NG_FACTORY: Address = address!("98EE851a00abeE0d95D08cF4CA2BdCE32aeaAF7F");
/// Curve NG factories on Base, read from Curve's AddressProvider
/// (0x5ffe…5E98, ids 12/13/11) and verified on-chain 2026-12-27:
/// stableswap pool_count=764, twocrypto=279, tricrypto=95, get_coins
/// shapes match the NG discovery interfaces. NOTE: the Ethereum
/// stableswap factory address (0x6A8c…) exists on Base but its pool
/// list is identical to the twocrypto factory's — it is NOT the Base
/// stableswap factory; the AddressProvider value is.
pub const BASE_CURVE_STABLE_FACTORY: Address = address!("d2002373543Ce3527023C75e7518C274A51ce712");
pub const BASE_CURVE_TWOCRYPTO_FACTORY: Address = address!("c9Fe0C63Af9A39402e8a5514f9c43Af0322b665F");
pub const BASE_CURVE_TRICRYPTO_FACTORY: Address = address!("A5961898870943c68037F6848d2D866Ed2016bcB");

// --- PancakeSwap V3 + UniswapV2 forks (Ethereum) ---
/// PancakeSwap V3 factory. Verified: its QuoterV2 `factory()` returns this; the
/// QuoterV2 ABI matches Uniswap's, so the existing UniswapV3 model works.
pub const PANCAKESWAP_V3_FACTORY: Address = address!("0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865");
pub const PANCAKESWAP_V3_QUOTER_V2: Address = address!("B048Bbc1Ee6b733FFfCFb9e9CeF7375518e25997");
/// PancakeSwap V3 SmartRouter. NOTE: its `exactInputSingle` KEEPS the deadline
/// param, so execution needs a deadline-carrying V3 leg (detection works now).
pub const PANCAKESWAP_V3_ROUTER: Address = address!("1b81D678ffb9C0263b24A97847620C99d213eB14");

/// True for V3 routers whose `exactInputSingle` keeps the original
/// SwapRouter deadline field (selector 0x414bf389) instead of SwapRouter02's
/// deadline-less form (0x04e45aaf): every PancakeSwap SmartRouter plus Goo
/// Exchange's router (selector presence verified in deployed bytecode
/// 2026-12-15 — Goo carries 0x414bf389 and NOT 0x04e45aaf, the inverse of
/// Robinhood's Uniswap SwapRouter02). Execution encoding must route these
/// through the deadline-carrying V3 leg or the call reverts on ABI mismatch.
/// The previous check compared against the single Ethereum Pancake router,
/// so Pancake legs on Arbitrum/Base/BSC/Linea and any Goo leg encoded the
/// wrong form.
pub fn is_deadline_v3_router(router: Address) -> bool {
    // (Base and Linea share one SmartRouter address, hence a list, not a
    // match — duplicate const patterns would be unreachable.)
    [
        PANCAKESWAP_V3_ROUTER,
        ARB_PANCAKESWAP_V3_ROUTER,
        BASE_PANCAKESWAP_V3_ROUTER,
        BSC_PANCAKESWAP_V3_ROUTER,
        LINEA_PANCAKESWAP_V3_ROUTER,
        ROBINHOOD_GOO_SWAP_ROUTER,
        // Sushi V3 SwapRouters (original SwapRouter: fee + deadline,
        // verified 2026-12-16 on Linea/Sonic/Scroll).
        LINEA_SUSHI_V3_ROUTER,
        SONIC_SUSHI_V3_ROUTER,
        SCROLL_SUSHI_V3_ROUTER,
        // Fluxion V3 router (deadline-form exactInputSingle, verified
        // 2026-12-20 by selector probe: 0x414bf389 reverts 'AS',
        // 0x04e45aaf reverts empty).
        MANTLE_FLUXION_V3_ROUTER,
        // Agni / FusionX V3 routers on Mantle (deadline selector
        // 0x414bf389 present, 0x04e45aaf absent in bytecode, factory()
        // verified on-chain 2026-12-27). Encoding them as SwapRouter02
        // kind reverted every Mantle V3 leg empty — Mantle CONFIRM
        // executed 0/3072 until this wiring.
        MANTLE_AGNI_V3_ROUTER,
        MANTLE_FUSIONX_V3_ROUTER,
        // Ramses CL router on Arbitrum (same selector probe 2026-12-20).
        ARB_RAMSES_CL_ROUTER,
        // AchSwap V3 SwapRouter on Arc (legacy deadline interface per
        // official docs, factory() verified 2026-12-21).
        ARC_MAINNET_ACHSWAP_V3_ROUTER,
        // Project X classic SwapRouter on HyperEVM (deadline-form
        // selector 0x414bf389 present, 0x04e45aaf absent in bytecode;
        // zero-amount probe reverts 'AS', verified 2026-12-22).
        HYPEREVM_PROJECTX_SWAP_ROUTER,
        // Kyo V3 SwapRouter on Soneium (original SwapRouter: deadline
        // selector 0x414bf389 present, 0x04e45aaf absent in bytecode,
        // verified 2026-12-23; no-deadline leg reverts empty in fork).
        SONEIUM_KYO_V3_ROUTER,
        // OctoSwap Router CL on Monad (deadline selector 0x414bf389
        // present, 0x04e45aaf absent in bytecode, verified 2026-12-27).
        MONAD_OCTOSWAP_CL_ROUTER,
    ]
    .contains(&router)
}

/// True for Camelot-style V2 routers whose only swap entry is
/// `swapExactTokensForTokensSupportingFeeOnTransferTokens(amountIn,
/// amountOutMin, path, to, referrer, deadline)` — no stock
/// `swapExactTokensForTokens` (selector-verified in bytecode
/// 2026-12-22 for HyperSwap). Execution encoding must route these
/// through the Camelot V2 leg (Dragon Kind 14 / sentinel 25,
/// referrer = address(0)) or the call reverts on ABI mismatch.
pub fn is_camelot_v2_router(router: Address) -> bool {
    [HYPEREVM_HYPERSWAP_V2_ROUTER].contains(&router)
}
/// PancakeSwap V3 factory first-code block (binary-searched) — PoolCreated scan.
pub const PANCAKESWAP_V3_FROM_BLOCK: u64 = 16_950_686;
/// ShibaSwap (UniswapV2 fork, 0.3%) — ~1040 pairs.
pub const SHIBASWAP_FACTORY: Address = address!("115934131916C8b277DD010Ee02de363c09d037c");
pub const SHIBASWAP_ROUTER:  Address = address!("03f7724180AA6b939894B5Ca4314783B0b36b329");
/// Fraxswap V2 (UniswapV2 fork + TWAMM, 0.3%) — instantaneous quote is plain V2.
pub const FRAXSWAP_V2_FACTORY: Address = address!("43eC799eAdd63848443E2347C49f5f52e8Fe0F6f");
pub const FRAXSWAP_V2_ROUTER:  Address = address!("C14d550632db8592D1243Edc8B95b0Ad06703867");

// --- Liquidity Book (Trader Joe / LFJ + Merchant Moe) ---
// LFJ deploys each LB version at the SAME addresses on every chain
// (developers.lfj.gg/deployment-addresses, verified on-chain 2026-12-15 via
// Alchemy eth_call: factory/router/quoter code present, router.getFactory()
// and quoter.getFactoryV2_1()/getFactoryV2_2() cross-return the factories,
// getAllLBPairs returns live pairs, pair.getFactory() matches):
//   V2.2 — Avalanche + Arbitrum (NO code on BSC: legacy-only there).
//          Pair counts at wiring: Avalanche 46,345 (permissionless spam
//          long tail; discovery value-filters), Arbitrum 113.
//   V2.1 — Avalanche (2,072 pairs) + Arbitrum (533) + BSC (147).
// Merchant Moe (Mantle) runs the V2.2 codebase at its own addresses
// (factory code size matches LFJ V2.2; quoter.getFactoryV2_2() returns the
// Moe factory, getFactoryV2_1() is zero; 198 pairs at wiring).
// Exact leg quotes use the pair's getSwapOut; the LBQuoter is carried for
// cross-checks. Discovery enumerates factory indices (getLBPairAtIndex),
// so no deploy block is needed (measured anyway 2026-12-15 via getCode
// binary search: Avax V2.1 28,371,396 / V2.2 46,536,124, Arb V2.1
// 77,473,198 / V2.2 220,345,839, BSC V2.1 27,099,333, Mantle Moe
// 61,742,957).
pub const LFJ_LB_V22_FACTORY: Address = address!("b43120c4745967fa9b93E79C149E66B0f2D6Fe0c");
pub const LFJ_LB_V22_ROUTER: Address = address!("18556DA13313f3532c54711497A8FedAC273220E");
pub const LFJ_LB_V22_QUOTER: Address = address!("9A550a522BBaDFB69019b0432800Ed17855A51C3");
pub const LFJ_LB_V21_FACTORY: Address = address!("8e42f2F4101563bF679975178e880FD87d3eFd4e");
pub const LFJ_LB_V21_ROUTER: Address = address!("b4315e873dBcf96Ffd0acd8EA43f689D8c20fB30");
pub const LFJ_LB_V21_QUOTER: Address = address!("d76019A16606FDa4651f636D9751f500Ed776250");
pub const MERCHANT_MOE_LB_FACTORY: Address = address!("a6630671775c4EA2743840F9A5016dCf2A104054");
pub const MERCHANT_MOE_LB_ROUTER: Address = address!("013e138EF6008ae5FDFDE29700e3f2Bc61d21E3a");
pub const MERCHANT_MOE_LB_QUOTER: Address = address!("501b8AFd35df20f531fF45F6f695793AC3316c85");

// --- Spark / Sky extra instruments (Ethereum) ---
/// DAI — the legacy Maker stablecoin, bridged to the stable graph via the Maker
/// litePSM (DAI↔USDC 1:1) and the DaiUsds converter (DAI↔USDS 1:1).
pub const DAI_ADDRESS: Address = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
/// Spark sDAI (Savings DAI) — ERC-4626 vault over DAI; rate via `convertToAssets`.
pub const SDAI_ADDRESS: Address = address!("83F20F44975D03b1b09e64809B757c47f942BEeA");
/// Maker/Sky LitePSM (USDC) — 1:1 DAI↔USDC via sellGem/buyGem (fees 0).
pub const LITEPSM_USDC: Address = address!("f6e72Db5454dd049d0788e411b06CfAF16853042");
/// Sky DaiUsds 1:1 converter (daiToUsds / usdsToDai).
pub const DAIUSDS_CONVERTER: Address = address!("3225737a9Bbb6473CB4a45b7244ACa2BeFdB276A");

// --- Tier-1 mint/redeem venues (Ethereum) — SkyPool synthetic legs ---
// All on-chain-verified. token0 = vault/wrapper, token1 = underlying. ERC-4626
// `convertToAssets` unless a custom rate-view is noted in SkyDiscovery.
// LST wrappers (custom rate views):
pub const WSTETH_ADDRESS: Address = address!("7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0");
pub const STETH_ADDRESS:  Address = address!("ae7ab96520DE3A18E5e111B5EaAb095312D7fE84");
pub const WEETH_ADDRESS:  Address = address!("Cd5fE23C85820F7B72D0926FC9b05b43E359b7ee");
pub const EETH_ADDRESS:   Address = address!("35fA164735182de50811E8e2E824cFb9B6118AC2"); // symbol eETH verified 2026-12-15 (prior value had no code)
// Additional LSTs. rETH IS router-executable (sentinel 23): mint =
// WETH.withdraw → RocketDepositPool.deposit{value} (0.05% deposit fee, min
// 0.01 ETH, max = getMaximumDepositAmount), redeem = rETH.burn → ETH →
// WETH.deposit, bounded by getTotalCollateral (≈19 wei on 2026-12-15, so the
// redeem cap refreshes to ~0 until collateral returns). cbETH has NO on-chain
// mint/redeem (mint/burn are Coinbase-minter-only, verified by eth_call
// revert "caller is not a minter"; contract holds 0 ETH) — detection only.
pub const RETH_ADDRESS:   Address = address!("ae78736Cd615f374D3085123A210448E74Fc6393"); // getExchangeRate() 0xe6aa216c
/// RocketDepositPool — resolved via RocketStorage.getAddress(
/// keccak256("contract.addressrocketDepositPool")) on 2026-12-15.
pub const ROCKET_DEPOSIT_POOL: Address = address!("CE15294273CFb9D9b628F4D61636623decDF4fdC");
/// RocketDAOProtocolSettingsDeposit (getDepositFee/getMinimumDeposit/
/// getDepositEnabled) — resolved via RocketStorage the same way.
pub const ROCKET_SETTINGS_DEPOSIT: Address = address!("227BE8dD01DF8ad9BED0178e4F8cEC2996C5c365");
pub const CBETH_ADDRESS:  Address = address!("Be9895146f7AF43049ca1c1AE358B0541Ea49704"); // exchangeRate() 0x3ba0b9a9
pub const SUSDE_ADDRESS:  Address = address!("9D39A5DE30e57443BfF2A8307A4256c8797A3497"); // ERC-4626 convertToAssets
pub const USDE_ADDRESS:   Address = address!("4c9EDD5852cd905f086C759E8383e09bff1E68B3");
// ERC-4626 savings vaults:
pub const SFRXETH_ADDRESS: Address = address!("ac3E018457B222d93114458476f3E3416Abbe38F");
pub const FRXETH_ADDRESS:  Address = address!("5E8422345238F34275888049021821E8E08CAa1f");
pub const SCRVUSD_ADDRESS: Address = address!("0655977FEb2f289A4aB78af67BAB0d17aAb84367");
pub const CRVUSD_ADDRESS:  Address = address!("f939E0A03FB07F59A73314E73794Be0E57ac1b4E");
pub const SFRAX_ADDRESS:   Address = address!("A663B02CF0a4b149d2aD41910CB81e23e1c41c32");
pub const FRAX_ADDRESS:    Address = address!("853d955aCEf822Db058eb8505911ED77F175b99e");
pub const SFRXUSD_ADDRESS: Address = address!("cf62F905562626CfcDD2261162a51fd02Fc9c5b6");
/// sfrxUSD's underlying is frxUSD (NOT FRAX) — verified via sfrxUSD.asset().
pub const FRXUSD_ADDRESS:  Address = address!("Cacd6fd266aF91b8AeD52aCCC382b4e165586E29");
pub const SDOLA_ADDRESS:   Address = address!("b45ad160634c528Cc3D2926d9807104FA3157305");
pub const DOLA_ADDRESS:    Address = address!("865377367054516e17014CcdED1e7d814EDC9ce4");
pub const STUSD_ADDRESS:   Address = address!("0022228a2cc5E7eF0274A7Baa600d44da5aB5776");
pub const USDA_ADDRESS:    Address = address!("0000206329b97DB379d5E1Bf586BbDB969C63274");
pub const WUSDM_ADDRESS:   Address = address!("57F5E098CaD7A3D1Eed53991D4d66C45C9AF7812");
pub const USDM_ADDRESS:    Address = address!("59D9356E565Ab3A36dD77763Fc0d87fEaf85508C");
pub const WOUSD_ADDRESS:   Address = address!("D2af830E8CBdFed6CC11Bab697bB25496ed6FA62");
pub const OUSD_ADDRESS:    Address = address!("2A8e1E676Ec238d8A992307B495b45B3fEAa5e86");
/// MetaMorpho steakhouse USDC vault (6-dec underlying).
pub const STEAKUSDC_ADDRESS: Address = address!("BEEF01735c132Ada46AA9aA4c54623cAA92A64CB");
/// frxETHMinter — ETH→frxETH 1:1 primary mint (`submit()` payable, no
/// mint fee). Address from Frax docs / frxETH-public registry.
pub const FRXETH_MINTER: Address = address!("bAFA44EFE7901E04E39Dad13167D089C559c1138");
/// Mantle mETH (Ethereum L1 LSP token) + staking contract. Token's
/// `stakingContract()` returns the staking address; `ethToMETH(1e18)` /
/// `mETHToETH(1e18)` measured 2026-12-28 (0.90404 / 1.10569). Mint =
/// `stake{value}(minMETHAmount)`, unstake is a request queue
/// (non-atomic redeem).
pub const METH_ADDRESS: Address = address!("d5F7838F5C461fefF7FE49ea5ebaF7728bB0ADfa");
pub const METH_STAKING: Address = address!("e3cBd06D7dadB3F4e6557bAb7EdD924CD1489E8f");
/// Kelp rsETH + LRTDepositPool (Ethereum). Mint =
/// `depositETH{value}(minRSETH, referralId)`; quote
/// `getRsETHAmountToMint(0xEeee…EEeE, 1e18)` measured 2026-12-28
/// (0.91942). Redeem goes through the withdrawal manager queue
/// (non-atomic; the instant-withdrawal buffer path is not modelled).
pub const RSETH_ADDRESS: Address = address!("A1290d69c65A6Fe4DF752f95823fae25cB99e5A7");
pub const KELP_DEPOSIT_POOL: Address = address!("036676389e48133B63a802f8635AD39E752D375D");
/// MetaMorpho (Morpho Vault V1) USDC vaults on Base — `asset()` = Base
/// USDC and `previewDeposit`/`totalAssets` verified on-chain
/// 2026-12-28 (steakUSDC totalAssets ≈ $92M, Gauntlet USDC Prime
/// ≈ $64M at probe time). Share decimals 18, asset decimals 6.
pub const BASE_STEAKUSDC_VAULT: Address = address!("beeF010f9cb27031ad51e3333f9aF9C6B1228183");
pub const BASE_GAUNTLET_USDC_PRIME_VAULT: Address =
    address!("eE8F4eC5672F09119b96Ab6fB59C27E1b7e44b61");

// --- Spark PSM3 (Base / Arbitrum) ---
// Addresses from sparkdotfi/spark-address-registry (Base.sol /
// Arbitrum.sol, primary) + docs.spark.finance Spark PSM page; token
// getters (usds/susds/usdc/pocket) and previewSwapExactIn verified
// on-chain 2026-12-27. NOTE: Base/Arbitrum ChainConfig usds/susds stay
// None on purpose — setting them would also emit a generic sUSDS ERC-4626
// leg whose token pair collides with the PSM3 sUSDS↔USDS leg in the
// pair-keyed execution map.
pub const BASE_PSM3: Address = address!("1601843c5E9bC251A3272907010AFa41Fa18347E");
pub const BASE_USDS: Address = address!("820C137fa70C8691f0e44Dc420a5e53c168921Dc");
pub const BASE_SUSDS: Address = address!("5875eEE11Cf8398102FdAd704C9E96607675467a");
pub const ARB_PSM3: Address = address!("2B05F8e1cACC6974fD79A673a341Fe1f58d27266");
pub const ARB_USDS: Address = address!("6491c05A82219b8D1479057361ff1654749b876b");
pub const ARB_SUSDS: Address = address!("dDb46999F8891663a8F2828d25298f70416d7610");

// --- Compound III Comet USDC markets ---
// Proxy addresses from compound-finance/comet deployments/*/usdc/roots.json
// (primary); baseToken()/symbol/decimals verified on-chain 2026-12-27.
pub const ETH_COMET_USDC: Address = address!("c3d688B66703497DAA19211EEdff47f25384cdc3");
pub const BASE_COMET_USDC: Address = address!("b125E6687d4313864e53df431d5425969c15Eb2F");
pub const ARB_COMET_USDC: Address = address!("9c4ec768c28520B50860ea7a15bd7213a9fF58bf");

/// Aave V3 Pool per chain for aToken linear-leg discovery, or `None` where
/// not verified. Verified on-chain 2026-12-15: `getReservesList` returns
/// the chain's known reserves (WETH/USDC/…) and `getReserveData` aToken
/// addresses answer. The 0x794a… address is Aave's deterministic deployment
/// shared by Arbitrum/Optimism/Polygon/Avalanche.
pub fn aave_v3_pool(chain: Chain) -> Option<Address> {
    match chain {
        Chain::Ethereum => Some(address!("87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2")),
        Chain::Arbitrum | Chain::Optimism | Chain::Polygon | Chain::Avalanche => {
            Some(address!("794a61358D6845594F94dc1db02A252b5b4814aD"))
        }
        Chain::Base => Some(address!("A238Dd80C259a72e81d7e4664a9801593F98d1c5")),
        // Added 2026-12-16 coverage batch (official docs + on-chain
        // getReservesList/ReserveData layout verification):
        // Ink = Tydro Aave V3 white-label (14 reserves), Soneium = Sake
        // Finance Aave fork (12 reserves; canonical Aave V3 also exists
        // with 3 reserves — multi-pool support is a follow-up), Mantle =
        // Aave V3 (10 reserves, getMarketId "Aave V3 Mantle Market").
        Chain::Ink => Some(address!("2816cf15F6d2A220E789aA011D5EE4eB6c47FEbA")),
        Chain::Soneium => Some(address!("3C3987A310ee13F7B8cBBe21D97D4436ba5E4B5f")),
        Chain::Mantle => Some(address!("458F293454fE0d67EC0655f3672301301DD51422")),
        // Added 2026-12-28 (wrapped-leg unit; bgd-labs/aave-address-book
        // deployments, `getReservesList` verified on-chain same day:
        // BSC 8 reserves → 4 legs, Linea 9 → 8, Plasma 19 → 9, Scroll 5
        // → 0: every Scroll reserve is frozen with supply cap 1, so the
        // dust-reserve skip correctly emits nothing until it revives).
        // Monad/XLayer have no code at the deterministic 0x794a…
        // address (probed 2026-12-28, empty return) — left unregistered.
        Chain::Bsc => Some(address!("6807dc923806fE8Fd134338EABCA509979a7e0cB")),
        Chain::Scroll => Some(address!("11fCfe756c05AD438e312a7fd934381537D3cFfe")),
        Chain::Linea => Some(address!("c47b8C00b0f69a36fa203Ffeac0334874574a8Ac")),
        Chain::Plasma => Some(address!("925a2A7214Ed92428B5b1B090F80b25700095e12")),
        _ => None,
    }
}

/// Wrapped-native token for the wrap/unwrap linear leg
/// (`LinearKind::WrappedNative`, sentinel 31), or `None` where the
/// chain config's `weth` is NOT a verified WETH9-style
/// `deposit()`/`withdraw(uint256)` wrapper. Verified 2026-12-28 by
/// eth_call probes (`deposit()`/`withdraw(0)` succeed, or revert only
/// from the zero-address mint/burn guard of OZ-ERC20-based wrappers —
/// either proves both selectors exist) plus fork roundtrips on the
/// resident chains. Excluded: Arc/ArcMainnet (native USDC, config
/// `weth` is the USDC token — no wrapper exists), Tempo (pathUSD),
/// Robinhood (aeWETH bridged token; deposit semantics against native
/// ETH unproven), Elysium (WHYPE, monitor-only, unproven), Cosmos
/// chains, and testnets other than Sepolia.
pub fn wrapped_native(chain: Chain) -> Option<Address> {
    match chain {
        // Polygon config `weth` is bridged WETH (symbol "WETH", holds
        // 0 native — deposit reverts, fork-measured 2026-12-28); the
        // native POL wrapper is WPOL (native balance == totalSupply).
        Chain::Polygon => Some(address!("0d500B1d8E8eF31E21C99d1Db9A6444d3ADf1270")),
        Chain::Ethereum
        | Chain::Arbitrum
        | Chain::Optimism
        | Chain::Base
        | Chain::Monad
        | Chain::Unichain
        | Chain::Sepolia
        | Chain::Bsc
        | Chain::Avalanche
        | Chain::Mantle
        | Chain::Ink
        | Chain::XLayer
        | Chain::Soneium
        | Chain::Scroll
        | Chain::Linea
        | Chain::Plasma => Some(get_config(chain).weth),
        _ => None,
    }
}

/// Uniswap V4 singleton PoolManager (mainnet).
pub const UNISWAP_V4_POOL_MANAGER: Address = address!("000000000004444c5dc75cB358380D2e3dE08A90");
/// First `Initialize` block of the mainnet PoolManager (measured 2026-12-08;
/// deployed at 21,688,329, first pool — native-ETH/USDC 0.05% — 216 blocks
/// later; flagship USDC/WETH pool's StateView + Quoter verified live).
pub const ETHEREUM_V4_FROM_BLOCK: u64 = 21_688_545;

/// Uniswap V4 PoolManager on Base (chain-specific deployment — the mainnet
/// singleton has no code on Base). Verified on-chain 2026-12-08: code present;
/// StateView/Quoter answer for discovered pools. Deployed at block 25,350,988
/// (archive `eth_getCode` binary search).
pub const BASE_V4_POOL_MANAGER: Address = address!("498581ff718922c3f8e6a244956af099b2652b2b");
/// Scan start for Base on-chain V4 discovery: the PoolManager's deployment
/// block (25,350,988, measured 2026-12-08 via archive `eth_getCode` binary
/// search). The first `Initialize` is at/after this block; starting the scan
/// at deployment is exact and costs only the empty windows in between.
pub const BASE_V4_FROM_BLOCK: u64 = 25_350_988;

/// Uniswap V4 PoolManager on Arbitrum (chain-specific deployment). Verified
/// on-chain 2026-12-08: code present; StateView/Quoter answer live.
pub const ARBITRUM_V4_POOL_MANAGER: Address = address!("360e68faccca8ca495c1b759fd9eee466db9fb32");
/// First `Initialize` block of the Arbitrum PoolManager (measured 2026-12-08;
/// the range [deployment 297,842,872, this block) was confirmed to contain no
/// `Initialize` event).
pub const ARBITRUM_V4_FROM_BLOCK: u64 = 298_076_243;

/// Uniswap V4 PoolManager on Optimism (chain-specific deployment). Verified
/// on-chain 2026-12-08: code present; the first pool's StateView state and
/// two-way Quoter quotes check out live.
pub const OPTIMISM_V4_POOL_MANAGER: Address = address!("9a13f98cb987694c9f086b1f5eb990eea8264ec3");
/// First `Initialize` block of the Optimism PoolManager (measured 2026-12-08;
/// the USDC/WETH 0.05% pool).
pub const OPTIMISM_V4_FROM_BLOCK: u64 = 130_990_676;

/// Velodrome V2 (Solidly) Router + PoolFactory on Optimism. The Router's
/// `swapExactTokensForTokens(amountIn, min, Route[]{from,to,stable,factory}, to,
/// deadline)` is NOT Uniswap-V2-compatible (Route struct, not address[] path), so
/// it needs a dedicated execution leg. Verified on-chain (Router.defaultFactory()
/// == this factory; getAmountsOut returns sane amounts).
pub const VELODROME_V2_ROUTER_OP: Address = address!("a062aE8A9c5e11aaA026fc2670B0D65cCc8B2858");
pub const VELODROME_V2_FACTORY_OP: Address = address!("F1046053aa5682b4F9a81b5481394DA16BE5FF5a");

/// Velodrome/Aerodrome V2 (Solidly) Router + PoolFactory for `chain`. Returns
/// `None` where not configured (the leg is then skipped at encode time).
pub fn velodrome_v2_router(chain: Chain) -> Option<(Address, Address)> {
    match chain {
        Chain::Optimism => Some((VELODROME_V2_ROUTER_OP, VELODROME_V2_FACTORY_OP)),
        // Ink/Soneium/Unichain leaf deployments are NOT here: their Route
        // is {from,to,stable} without factory (verified 2026-12-16), so
        // the Velodrome-style sentinel this fallback feeds would revert.
        // Those pools carry per-pool router+shape from discovery instead.
        _ => None,
    }
}

/// Velodrome Slipstream (CL) SwapRouter on Optimism. Uniswap-V3-SwapRouter-style
/// but its `exactInputSingle` params key by `int24 tickSpacing` (not `uint24
/// fee`). Verified on-chain (code present).
pub const VELODROME_CL_SWAP_ROUTER_OP: Address = address!("0792a633F0c19c351081CF4B211F68F79bCc9676");

// NOTE: there is deliberately NO chain-level Slipstream router lookup.
// Base and Optimism each run several Slipstream factory generations with
// distinct single-factory SwapRouters, so a per-chain router misroutes
// pools from sibling generations. Resolution is per pool: enum discovery
// carries the DexEntry router, subgraph discovery resolves via the pool's
// on-chain `factory()` through `slipstream_router_for_factory`, and
// Ink/Soneium CL pools carry INK_VELODROME_CL_ROUTER on the pool itself.

/// Uniswap V4 PoolManager per chain. The V4 swap-leg target MUST equal the
/// address the deployed ArbitrageRouter was constructed with, otherwise the
/// `target == poolManager` check fails and the leg falls through to a no-op.
pub fn uniswap_v4_pool_manager(chain: Chain) -> Address {
    match chain {
        Chain::Sepolia => SEPOLIA_V4_POOL_MANAGER,
        Chain::BaseSepolia => address!("05E73354cFDd6745C338b50BcFDfA3Aa6fA03408"),
        Chain::ArbitrumSepolia => address!("FB3e0C6F74eB1a21CC1Da29aeC80D2Dfe6C9a317"),
        // Unichain V4 PoolManager is at the deterministic `...0004` slot rather
        // than the mainnet singleton.
        Chain::Unichain => UNICHAIN_V4_POOL_MANAGER,
        // V4 PoolManager addresses DIFFER per chain (not a deterministic deploy).
        // Verified on-chain (code present) — the mainnet default has NO code on
        // these chains, which broke the router's `unlock()` + V4 log refresh.
        Chain::Optimism => OPTIMISM_V4_POOL_MANAGER,
        Chain::Base => BASE_V4_POOL_MANAGER,
        Chain::Arbitrum => ARBITRUM_V4_POOL_MANAGER,
        Chain::Polygon => POLYGON_V4_POOL_MANAGER,
        // Robinhood Chain V4 PoolManager (chain-specific; verified code present).
        Chain::Robinhood => ROBINHOOD_V4_POOL_MANAGER,
        // Elysium V4 PoolManager (chain-specific; verified code present).
        Chain::Elysium => ELYSIUM_V4_POOL_MANAGER,
        // Arc mainnet V4 PoolManager (chain-specific; verified code present).
        Chain::ArcMainnet => ARC_MAINNET_V4_POOL_MANAGER,
        // Ink / X Layer share the 0x360e… PoolManager deployment with
        // Arbitrum (official deployments list; code + owner verified
        // on-chain 2026-12-15 on both chains).
        Chain::Ink | Chain::Soneium => INK_UNISWAP_V4_POOL_MANAGER,
        Chain::XLayer => XLAYER_UNISWAP_V4_POOL_MANAGER,
        Chain::Monad => MONAD_V4_POOL_MANAGER,
        _ => UNISWAP_V4_POOL_MANAGER,
    }
}

/// Uniswap V4 Quoter (mainnet). Returns `None` for chains where V4 isn't deployed
/// (caller falls back to the in-memory concentrated-liquidity approximation).
pub fn uniswap_v4_quoter(chain: Chain) -> Option<Address> {
    match chain {
        Chain::Ethereum => Some(address!("52F0E24D1c21C8A0cB1e5a5dD6198556BD9E1203")),
        Chain::Sepolia => Some(address!("61B3f2011A92d183C7dbaDBdA940a7555Ccf9227")),
        Chain::Unichain => Some(UNICHAIN_V4_QUOTER),
        Chain::Optimism => Some(address!("1f3131a13296fb91c90870043742c3cdbff1a8d7")),
        Chain::Base => Some(address!("0d5e0f971ed27fbff6c2837bf31316121532048d")),
        Chain::Arbitrum => Some(address!("3972c00f7ed4885e145823eb7c655375d275a1c5")),
        Chain::Polygon => Some(address!("b3d5c3dfc3a7aebff71895a7191796bffc2c81b9")),
        // Ink / X Layer (official deployments list; code verified 2026-12-15).
        Chain::Ink | Chain::XLayer | Chain::Soneium => Some(address!("8928074CA1b241D8Ec02815881c1Af11E8bC5219")),
        Chain::Monad => Some(MONAD_V4_QUOTER),
        _ => None,
    }
}

/// Uniswap V4 StateView — read-only view over PoolManager state.
pub fn uniswap_v4_state_view(chain: Chain) -> Option<Address> {
    match chain {
        Chain::Ethereum => Some(address!("7fFE42C4a5DEeA5b0feC41C94C136Cf115597227")),
        Chain::Sepolia => Some(address!("E1Dd9c3fA50EDB962E442f60DfBc432e24537E4C")),
        Chain::Unichain => Some(UNICHAIN_V4_STATE_VIEW),
        Chain::Optimism => Some(address!("c18a3169788f4f75a170290584eca6395c75ecdb")),
        Chain::Base => Some(address!("a3c0c9b65bad0b08107aa264b0f3db444b867a71")),
        Chain::Arbitrum => Some(address!("76fd297e2d437cd7f76d50f01afe6160f86e9990")),
        Chain::Polygon => Some(address!("5ea1bd7974c8a611cbab0bdcafcb1d9cc9b3ba5a")),
        // Ink / X Layer (official deployments list; code verified 2026-12-15).
        Chain::Ink | Chain::XLayer | Chain::Soneium => Some(address!("76fd297e2d437cd7f76d50f01afe6160f86e9990")),
        Chain::Monad => Some(MONAD_V4_STATE_VIEW),
        _ => None,
    }
}

/// Curated default token universe for Ethereum Mainnet.
/// Includes major stablecoins, blue-chips, LSTs, LRTs, and DeFi tokens.
pub const ETHEREUM_DEFAULT_TOKENS: &[Address] = &[
    // --- Stablecoins ---
    address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"), // USDC
    address!("dAC17F958D2ee523a2206206994597C13D831ec7"), // USDT
    address!("6B175474E89094C44Da98b954EedeAC495271d0F"), // DAI
    address!("853d955aCEf822Db058eb8505911ED77F175b99e"), // FRAX
    address!("5f98805A474b304359070220257541b992183e21"), // LUSD
    address!("4c9EDD5852cd905f086C759E8383e09bff1E68B3"), // USDe
    address!("9D39A5DE30e57443BfF2A8307A4256c8797A3497"), // sUSDe
    address!("40D16FC02440358484fe3ED15010074fA0A2688b"), // GHO
    address!("f939E0A03FB0C882d92d6e0ccDEd84945749f82E"), // crvUSD
    address!("6c3ea9036406852006290770bedfc29a99200423"), // pyUSD
    address!("dc035d45d973E3EC169d22766439399F43e44331"), // USDS
    address!("a3931d71877C0E7a3148CB7Eb4463524FEc27fbD"), // sUSDS
    address!("99D8a9C45b2ecA8864373A26D1459e3Dff1e17F3"), // MIM
    address!("4Fabb145d64652a948d72533023f6E7A623C7C53"), // BUSD
    address!("0000000000085d4780B73119b644AE5ecd22b376"), // TUSD
    address!("00000000000045166451fdCC76D115472451f286"), // USDP
    address!("111111111117dC0aa78b770fA6A738034120C302"), // 1INCH

    // --- Blue-chip Assets ---
    address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"), // WETH
    address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599"), // WBTC
    address!("cbB7C0000aB88B473b1f5aFd9ef808440eed33Bf"), // cbBTC
    address!("18084fbA666a33d37592fA2633fD49a74DD93a88"), // tBTC

    // --- Liquid Staking Tokens (LST) ---
    address!("ae7ab96520DE3A18E5e111B5EaAb095312D7fE84"), // stETH
    address!("7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0"), // wstETH
    address!("ae78736Cd615f374D3085123A210448E74Fc6393"), // rETH
    address!("Be9895146f7AF43049ca1c1AE358B0541Ea49704"), // cbETH
    address!("f951E299C12125096C7121081553f187E62ad7CB"), // swETH
    address!("d5F7838F5C461fefF7FE49ea5ebaF7728bB0ADfa"), // mETH
    address!("ac3E018457B222d93114458476f3E3416Abbe38F"), // sfrxETH
    address!("f1C5132c45123d1Cc908708F0360a87597288764"), // osETH
    address!("a2E3356610840701BDf5611a53974510Ae27E2e1"), // wbETH

    // --- Liquid Restaking Tokens (LRT) ---
    address!("35fA164735182de50811E8e2E824cFb9B6118AC2"), // eETH
    address!("Cd5fE23C85820F7B72D0926FC9b05b43E359b7ee"), // weETH
    address!("D9A4428b8C9b117E489865455642eB45a5569427"), // pufETH
    address!("A129064133b0f6D65A57b9B3cf3f9973C3317340"), // rsETH
    address!("bf5495E011554ef2230D3287277307a1D0089097"), // ezETH
    address!("F1336b94070967d2f344D723b7e7855dd575D7f0"), // uniETH
    address!("FA36Fe1dA08C89eC72E62707299326e1d66284a7"), // rswETH

    // --- Major DeFi Governance Tokens ---
    address!("7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9"), // AAVE
    address!("1f9840a85d5aF5bf1D1762F925BDADdC4201F984"), // UNI
    address!("514910771AF9Ca656af840dff83E8264EcF986CA"), // LINK
    address!("5A98FcBEA516Cf06857215779Fd812CA3beF1B32"), // LDO
    address!("9f8F72aA9304c8B593d555F12eF6589cC3A579A2"), // MKR
    address!("D533a949740bb3306d119CC777fa900bA034cd52"), // CRV
    address!("c00e94Cb962C052028256f94a909597244D7518c"), // COMP
    address!("C011a73ee8576Fb46F5E1c5751cA3B9Fe0af2a6F"), // SNX
    address!("ba100000625a3754423978a60c9317c58a424e3D"), // BAL
    address!("6B3595068778DD592e39A122f4f5a5cF09C90fE2"), // SUSHI
    address!("C18360217D8F7Ab5e7c516566761Ea12Ce7F9D72"), // ENS
    address!("57e114B697247EDa3d074523B703736426e2D034"), // ENA
    address!("808507121B80c05388aCa8FD0bc8Bf1836f3d9e0"), // PENDLE
    address!("c944E90C64B2c07662A292be6207EF00329ba090"), // GRT
    address!("DEf1CAcAD79E13F56f1342FafcC8107128E92f4F"), // COW
    address!("D33526068D116cE69F19A9ee46F0bd304F21A51f"), // RPL
    address!("ec53bF91d3f7f5752E72384799a472C67E7e8D2c"), // EIGEN
    address!("3432B6A34BD3a3fd2E7a7A9977f6874e1124e397"), // FXS
    address!("4e3FBD56CD56c3e72c1403e103b45Db9da5B9D2B"), // CVX
    address!("6123B35d23ceB4f830935E81551B9FEbe5d3C759"), // RBN
    address!("6f40d22dfc3f199C3D9287399D9302497a731D6a"), // INST
    address!("ed1167b6Bd6118A3861ca071918444aFE73760af"), // LBR
    address!("9994cc8a1944645239466515984f48A6e20B83f8"), // MORPHO
    address!("5744Cbf976900203f9e946a6f627670792036720"), // PYTH
    address!("5aE397239546C6cCC70a93521190BaBB3e1256d6"), // SAFE
    address!("Ca14007Eff0dB1f8135f4C25B34De49ABC0d44F4"), // STRK
    address!("92D6C1e31e14520e676a687F0a93788B716BEff5"), // DYDX
    address!("aea46A60368A7bD060eec7DF8CBa43b7EF41Ba85"), // FET
    address!("6De037ef9aD2725EB40118Bb1702EBf27e4Aec22"), // RENDER
    address!("77E06c09995c689b0E0a574E369654199659D8eB"), // WTAO
    address!("7456485E5722106122505582f3C318f706e2E7f2"), // JASMY
    address!("3506424F91fD33084466F402d5D97f05F8e3b4AF"), // CHZ
    address!("418D75f65a02b3D53B2418FB8E1fe493759c7605"), // BNB
    address!("7D1AfA7B718fb893dB30A3aBc0Cfc608AaCfeBB0"), // MATIC
    address!("B8c77482e45F1F44dE1745F52C74426C631BDD52"), // BNB (ERC20)
    address!("0F5D2fB29fb7F3CFeE544Ac53900339144C57283"), // MANA
    address!("0bc529c00C6401aEF6D220BE8C6Ea1667F6Ad93e"), // YFI
    address!("8E870D64F8C631757c069007E1260485139589d1"), // PAXG
    address!("4E15361FD6b4BB609Fa63C81A2be19d873717870"), // FTM
    address!("De62BedA74009E2965F53c224E8a8b031fddC132"), // EUL
    address!("6c2C06790b3E3E3c38e12Ee22F8183b37a13EE55"), // DPX
    address!("A11708E56167D0df3104634289849c693a12361d"), // GNS
    address!("0x000000000000ad05ccc4f10045630fb830b95127"), // ZRO
    address!("6982508145454Ce325ddbe47a25d4ec3d2311933"), // PEPE
    address!("95aD61b0a150d79219dCF64E1E6Cc01f0B64C4cE"), // SHIB
];

/// Returns the default token universe for Ethereum Mainnet as a HashSet of
/// ecosystem-agnostic token identities (each an `Evm` address).
pub fn default_ethereum_token_set() -> HashSet<crate::token_id::TokenId> {
    ETHEREUM_DEFAULT_TOKENS.iter().map(|a| crate::token_id::TokenId::evm(*a)).collect()
}

/// Helper to build a Subgraph URL from an ID and an API key.
pub fn build_subgraph_url(id: &str, api_key: &str) -> String {
    format!("https://gateway.thegraph.com/api/{}/subgraphs/id/{}", api_key, id)
}

#[cfg(test)]
mod slipstream_router_tests {
    use super::*;

    #[test]
    fn aero_factory_router_per_chain() {
        for (chain, factory) in [
            (Chain::Ethereum, ETHEREUM_AERO_CL_FACTORY),
            (Chain::Arbitrum, ARBITRUM_AERO_CL_FACTORY),
            (Chain::Base, BASE_AERO_CL_FACTORY),
            (Chain::Robinhood, ROBINHOOD_AERO_CL_FACTORY),
        ] {
            assert_eq!(slipstream_router_for_factory(chain, factory), Some(AERO_CL_SWAP_ROUTER));
        }
    }

    #[test]
    fn base_and_op_generations_have_distinct_routers() {
        // The per-pool point: sibling generations must NOT share a router.
        let base = [
            slipstream_router_for_factory(Chain::Base, BASE_AERO_LEGACY_CL_FACTORY),
            slipstream_router_for_factory(Chain::Base, BASE_AERO_GAUGECAPS_CL_FACTORY),
            slipstream_router_for_factory(Chain::Base, BASE_AERO_GAUGESV3_CL_FACTORY),
            slipstream_router_for_factory(Chain::Base, BASE_AERO_CL_FACTORY),
        ];
        assert!(base.iter().all(|r| r.is_some()));
        let mut uniq = base.to_vec();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), 4, "Base generations need 4 distinct routers");
        assert_ne!(
            slipstream_router_for_factory(Chain::Optimism, OP_VELO_LEGACY_CL_FACTORY),
            slipstream_router_for_factory(Chain::Optimism, OP_VELO_GAUGESV2_CL_FACTORY),
        );
    }

    #[test]
    fn unknown_or_cross_chain_factory_fails_closed() {
        assert_eq!(slipstream_router_for_factory(Chain::Base, Address::ZERO), None);
        // A factory address is only valid on its own chain.
        assert_eq!(slipstream_router_for_factory(Chain::Ethereum, BASE_AERO_CL_FACTORY), None);
        assert_eq!(slipstream_router_for_factory(Chain::Base, ETHEREUM_AERO_CL_FACTORY), None);
        // Unverified chains stay router-less until verified on-chain.
        assert_eq!(slipstream_router_for_factory(Chain::Unichain, UNICHAIN_VELODROME_CL_FACTORY), None);
    }
}
