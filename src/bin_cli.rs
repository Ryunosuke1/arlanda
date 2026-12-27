//! CLI / configuration wiring for the arbitrage binary.
//!
//! Extracted verbatim from `main.rs` (behaviour-preserving relocation):
//! `parse_chain` (CHAIN env → [`Chain`]) and `wire_discovery` (registers the
//! chain's DEX discoveries from the config-driven registry, honouring DEX_ONLY).

use arlanda::{Chain, Engine, constants};
use alloy::providers::Provider;

/// Resolve the target chain from the `CHAIN` env var (default Ethereum).
pub(crate) fn parse_chain() -> Chain {
    std::env::var("CHAIN")
        .ok()
        .map(|s| match s.to_lowercase().as_str() {
            "arbitrum" => Chain::Arbitrum,
            "optimism" => Chain::Optimism,
            "base" => Chain::Base,
            "polygon" => Chain::Polygon,
            "monad" => Chain::Monad,
            "unichain" => Chain::Unichain,
            "zksync" | "era" | "zksync-era" => Chain::Zksync,
            "sepolia" => Chain::Sepolia,
            "arbitrum-sepolia" | "arb-sepolia" | "421614" => Chain::ArbitrumSepolia,
            "base-sepolia" | "84532" => Chain::BaseSepolia,
            "optimism-sepolia" | "op-sepolia" | "11155420" => Chain::OptimismSepolia,
            "bsc-testnet" | "97" => Chain::BscTestnet,
            "avalanche-fuji" | "fuji" | "43113" => Chain::AvalancheFuji,
            "kaia" | "klaytn" | "cypress" => Chain::Kaia,
            "kairos" | "baobab" => Chain::KaiaKairos,
            "kava" => Chain::Kava,
            "kava-testnet" | "kavatestnet" => Chain::KavaTestnet,
            "tempo" => Chain::Tempo,
            "tempo-testnet" | "moderato" => Chain::TempoTestnet,
            "arc" | "5042002" => Chain::Arc,
            "arc-mainnet" | "arc_mainnet" | "5042" => Chain::ArcMainnet,
            "elysium" | "99901" => Chain::Elysium,
            "osmosis" | "osmosis-1" => Chain::Osmosis,
            "neutron" | "neutron-1" => Chain::Neutron,
            "robinhood" | "robinhood-chain" | "4663" => Chain::Robinhood,
            "bsc" | "bnb" | "bnbchain" | "56" => Chain::Bsc,
            "avalanche" | "avax" | "43114" => Chain::Avalanche,
            "mantle" | "mnt" | "5000" => Chain::Mantle,
            "berachain" | "bera" | "80094" => Chain::Berachain,
            "linea" | "59144" => Chain::Linea,
            "sonic" | "146" => Chain::Sonic,
            "scroll" | "534352" => Chain::Scroll,
            "ink" | "57073" => Chain::Ink,
            "xlayer" | "x-layer" | "x_layer" | "196" => Chain::XLayer,
            "soneium" | "1868" => Chain::Soneium,
            "plasma" | "9745" => Chain::Plasma,
            "hyperevm" | "hyperliquid" | "999" => Chain::HyperEvm,
            "fraxtal" | "252" => Chain::Fraxtal,
            "rootstock" | "rsk" | "30" => Chain::Rootstock,
            _ => Chain::Ethereum,
        })
        .unwrap_or(Chain::Ethereum)
}

/// Register the chain's DEX discoveries from the config-driven registry.
pub(crate) fn wire_discovery<P: Provider + Clone + 'static>(
    engine: &mut Engine<P>,
    config: &constants::ChainConfig,
    chain: Chain,
) {
    // Operator knob: `DEX_ONLY=name1,name2` restricts discovery to those DEX
    // entries (by `DexEntry.name`). Useful for fork tests where refreshing the
    // full venue set against a lazily-fetched fork is prohibitively slow.
    let filtered: Vec<arlanda::registry::DexEntry>;
    let dexes: &[arlanda::registry::DexEntry] = match std::env::var("DEX_ONLY") {
        Ok(list) if !list.trim().is_empty() => {
            let want: std::collections::HashSet<&str> = list.split(',').map(|s| s.trim()).collect();
            filtered = config.dexes.iter().filter(|d| want.contains(d.name)).copied().collect();
            tracing::info!("DEX_ONLY set: {} of {} entries active", filtered.len(), config.dexes.len());
            &filtered
        }
        _ => config.dexes,
    };
    let discoveries = arlanda::registry::build_discoveries(dexes, &std::env::var("GRAPH_API_KEY").unwrap_or_default(), chain);
    let n_disc = discoveries.len();
    for disc in discoveries {
        engine.add_discovery(disc);
    }
    tracing::info!("registry: {} discovery target(s) enabled for {:?}", n_disc, chain);
}
