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
        .map(|s| parse_chain_name(&s))
        .unwrap_or(Chain::Ethereum)
}

fn parse_chain_name(name: &str) -> Chain {
    match name.to_lowercase().as_str() {
        "arbitrum" => Chain::Arbitrum,
        "optimism" => Chain::Optimism,
        "base" => Chain::Base,
        "polygon" => Chain::Polygon,
        "monad" => Chain::Monad,
        "unichain" => Chain::Unichain,
        "zksync" | "era" | "zksync-era" => Chain::Zksync,
        "sepolia" => Chain::Sepolia,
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
        "berachain" | "bera" | "80094" => Chain::Berachain,
        _ => Chain::Ethereum,
    }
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
    let discoveries = arlanda::registry::build_discoveries(dexes, "1002e50af6d7c36e73dd4025908b89b7", chain);
    let n_disc = discoveries.len();
    for disc in discoveries {
        engine.add_discovery(disc);
    }
    tracing::info!("registry: {} discovery target(s) enabled for {:?}", n_disc, chain);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn berachain_chain_name_and_id_aliases_parse() {
        for alias in ["berachain", "bera", "80094", "BERACHAIN"] {
            assert_eq!(parse_chain_name(alias), Chain::Berachain);
        }
    }
}
