use alloy::primitives::Address;
use alloy::providers::{Provider, ProviderBuilder};
use arlanda::constants;
use arlanda::engine::Chain;
use arlanda::registry::DexFamily;
use std::collections::HashSet;

#[test]
fn berachain_config_registers_bex_weighted_vault() {
    let config = constants::get_config(Chain::Berachain);
    assert_eq!(config.chain, Chain::Berachain);
    let names: HashSet<_> = config.dexes.iter().map(|d| d.name).collect();
    assert_eq!(names.len(), config.dexes.len());
    assert!(names.contains("kodiak_v3") && names.contains("kodiak_v2"));

    // BEX: official-docs Vault (docs.berachain.com/build/bex/
    // deployed-contracts), Balancer V2 family — discovery admits weighted
    // pools only (getNormalizedWeights test), stable pools are skipped.
    let bex = config.dexes.iter().find(|d| d.name == "bex_v2").expect("bex_v2 entry");
    assert_eq!(bex.family, DexFamily::Balancer);
    assert_eq!(bex.factory, Some(constants::BERA_BEX_VAULT));
    assert_ne!(constants::BERA_BEX_VAULT, Address::ZERO);
    // Vault deploy block (archive eth_getCode binary search, 2026-12-22).
    assert_eq!(bex.from_block, 9_384);
    assert_eq!(bex.block_page, 9_000);

    let discoveries = arlanda::registry::build_discoveries(config.dexes, "", Chain::Berachain);
    assert_eq!(discoveries.len(), config.dexes.len());
    assert!(discoveries
        .iter()
        .any(|d| matches!(d, arlanda::discovery::AnyDiscovery::Balancer(_))));
}

#[tokio::test]
#[ignore = "requires live Berachain RPC; only read-only chain calls are made"]
async fn berachain_bex_vault_live_smoke_test() {
    let config = constants::get_config(Chain::Berachain);
    let rpc_url =
        std::env::var("BERA_RPC_URL").unwrap_or_else(|_| config.default_rpc_endpoints[0].to_owned());
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse().expect("valid RPC URL"));
    assert_eq!(provider.get_chain_id().await.unwrap(), 80094);
    assert!(
        !provider.get_code_at(constants::BERA_BEX_VAULT).await.unwrap().is_empty(),
        "BEX Vault has no bytecode"
    );
}
