use alloy::primitives::{address, Address};
use std::collections::HashSet;
use crate::engine::Chain;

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
    /// Subgraph ID for Uniswap V2 (Decentralized Gateway)
    pub uniswap_v2_subgraph_id: Option<&'static str>,
    /// Subgraph ID for Uniswap V3 (Decentralized Gateway)
    pub uniswap_v3_subgraph_id: Option<&'static str>,
    /// Subgraph ID for Uniswap V4 (Decentralized Gateway)
    pub uniswap_v4_subgraph_id: Option<&'static str>,
    /// Subgraph ID for Velodrome Slipstream / CL (V3-style schema, Decentralized Gateway)
    pub velodrome_subgraph_id: Option<&'static str>,
    /// Subgraph ID for Velodrome V2 Solidly stable/volatile pools.
    /// Uses the Messari-standardized schema (`liquidityPools` + `_stable`).
    pub velodrome_v2_subgraph_id: Option<&'static str>,
    /// Chainlink Feed Registry address (primarily Ethereum)
    pub chainlink_feed_registry: Option<Address>,
    /// Default RPC endpoints for this chain
    pub default_rpc_endpoints: &'static [&'static str],
}

// --- Ethereum Mainnet ---
pub const ETHEREUM_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Ethereum,
    weth: address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"),
    usdc: address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"),
    usds: Some(address!("dc035d45d973E3EC169d22766439399F43e44331")),
    susds: Some(address!("a3931d71877C0E7a3148CB7Eb4463524FEc27fbD")),
    uniswap_v2_subgraph_id: Some("A3Np3RQbaBA6oKJgiwDJeo5T3zrYfGHPWFYayMwtNDum"),
    uniswap_v3_subgraph_id: Some("5zvR82QoaXYFyDEKLZ9t6v9adgnptxYpKpSbxtgVENFV"),
    uniswap_v4_subgraph_id: Some("DiYPVdygkfjDWhbxGSqAQxwBKmfKnkWQojqeM2rkLb3G"),
    velodrome_subgraph_id: None,
    velodrome_v2_subgraph_id: None,
    chainlink_feed_registry: Some(address!("47Fb2585D2C56Fe188D0E6ec628a38b74fCeeeDf")),
    default_rpc_endpoints: &[
        "https://eth-mainnet.g.alchemy.com/v2/scuUU20T7Pi3WXSfgvkrZp1DpdoY1dW5",
        "https://lb.drpc.live/ethereum/Ag6ugRad9kCbiihkxUOZOMd99pjKwlwR765ZIlZWwHzR",
        "https://mainnet.gateway.tenderly.co/7hJKhmqTK0aZ4bz9IpBbJl",
    ],
};

// --- Arbitrum One ---
pub const ARBITRUM_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Arbitrum,
    weth: address!("82aF49447D8a07e3bd95BD0d56f35241523fBab1"),
    usdc: address!("af88d065e77c8cC2239327C5EDb3A432268e5831"),
    usds: None,
    susds: None,
    uniswap_v2_subgraph_id: None, // V2 is not prominent on Arbitrum
    uniswap_v3_subgraph_id: Some("FQ6JYszEKApsBpAmiHesRsd9Ygc6mzmpNRANeVQFYoVX"),
    uniswap_v4_subgraph_id: None,
    velodrome_subgraph_id: None,
    velodrome_v2_subgraph_id: None,
    chainlink_feed_registry: Some(address!("47Fb2585D2C56Fe188D0E6ec628a38b74fCeeeDf")), // Arbitrum has a registry
    default_rpc_endpoints: &[
        "https://arb-mainnet.g.alchemy.com/v2/scuUU20T7Pi3WXSfgvkrZp1DpdoY1dW5",
        "https://arbitrum.drpc.live/arbitrum/Ag6ugRad9kCbiihkxUOZOMd99pjKwlwR765ZIlZWwHzR",
    ],
};

// --- Optimism ---
pub const OPTIMISM_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Optimism,
    weth: address!("4200000000000000000000000000000000000006"),
    usdc: address!("0b2C639c533813f4Aa9D7837CAf62653d097Ff85"),
    usds: None,
    susds: None,
    uniswap_v2_subgraph_id: None,
    uniswap_v3_subgraph_id: Some("Cghf4LfVqPiFw6fp6Y5X5Ubc8UpmUhSfJL82zwiBFLaj"),
    uniswap_v4_subgraph_id: Some("6RBtsmGUYfeLeZsYyxyKSUiaA6WpuC69shMEQ1Cfuj9u"),
    velodrome_subgraph_id: Some("BsBDqDf6rJJyxKACZrCHAa8Gaf384cmL2hxfLaDuB8XM"),
    velodrome_v2_subgraph_id: Some("A4Y1A82YhSLTn998BVVELC8eWzhi992k4ZitByvssxqA"),
    chainlink_feed_registry: None,
    default_rpc_endpoints: &[
        "https://opt-mainnet.g.alchemy.com/v2/scuUU20T7Pi3WXSfgvkrZp1DpdoY1dW5",
        "https://optimism.drpc.live/optimism/Ag6ugRad9kCbiihkxUOZOMd99pjKwlwR765ZIlZWwHzR",
        "https://mainnet.optimism.io",
    ],
};

// --- Base ---
pub const BASE_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Base,
    weth: address!("4200000000000000000000000000000000000006"),
    usdc: address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"),
    usds: None,
    susds: None,
    uniswap_v2_subgraph_id: None,
    uniswap_v3_subgraph_id: Some("FUbEPQw1oMghy39fwWBFY5fE6MXPXZQtjncQy2cXdrNS"),
    uniswap_v4_subgraph_id: None,
    velodrome_subgraph_id: None,
    velodrome_v2_subgraph_id: None,
    chainlink_feed_registry: None,
    default_rpc_endpoints: &[
        "https://base-mainnet.g.alchemy.com/v2/scuUU20T7Pi3WXSfgvkrZp1DpdoY1dW5",
        "https://base.drpc.live/base/Ag6ugRad9kCbiihkxUOZOMd99pjKwlwR765ZIlZWwHzR",
    ],
};

// --- Polygon ---
pub const POLYGON_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Polygon,
    weth: address!("7ceB23fD6bC0adD59E62ac25578270cFf1b9f619"),
    usdc: address!("3c499c542cEF5E3811e1192ce70d8cC03d5c3359"),
    usds: None,
    susds: None,
    uniswap_v2_subgraph_id: Some("763927..."), // Placeholder
    uniswap_v3_subgraph_id: Some("3hCPRGf4z88VC5rsBKU5AA9FBBq5nF3jbKJG7VZCbhjm"),
    uniswap_v4_subgraph_id: None,
    velodrome_subgraph_id: None,
    velodrome_v2_subgraph_id: None,
    chainlink_feed_registry: None,
    default_rpc_endpoints: &[
        "https://polygon-mainnet.g.alchemy.com/v2/scuUU20T7Pi3WXSfgvkrZp1DpdoY1dW5",
        "https://polygon.drpc.live/polygon/Ag6ugRad9kCbiihkxUOZOMd99pjKwlwR765ZIlZWwHzR",
    ],
};

// --- Ethereum Sepolia (testnet) ---
pub const SEPOLIA_CONFIG: ChainConfig = ChainConfig {
    chain: Chain::Sepolia,
    weth: address!("fff9976782d46cc05630d1f6ebab18b2324d6b14"),
    usdc: address!("1c7d4b196cb0c7b01d743fbc6116a902379c7238"),
    usds: None,
    susds: None,
    uniswap_v2_subgraph_id: None,
    uniswap_v3_subgraph_id: Some("2vXTcbEvA3TGTufatwRVUXQjJZDKCHmzZmZKYYXxaeeR"),
    uniswap_v4_subgraph_id: Some("7KUyzQckjY261mNAtcBp6yof6Vfxhsge7M4K3CDFopdQ"),
    velodrome_subgraph_id: None,
    velodrome_v2_subgraph_id: None,
    chainlink_feed_registry: None,
    default_rpc_endpoints: &[
        "https://ethereum-sepolia-rpc.publicnode.com",
        "https://sepolia.drpc.org",
        "https://rpc.sepolia.org",
    ],
};

/// Get the configuration for a specific chain.
pub fn get_config(chain: Chain) -> &'static ChainConfig {
    match chain {
        Chain::Ethereum => &ETHEREUM_CONFIG,
        Chain::Arbitrum => &ARBITRUM_CONFIG,
        Chain::Optimism => &OPTIMISM_CONFIG,
        Chain::Base => &BASE_CONFIG,
        Chain::Polygon => &POLYGON_CONFIG,
        Chain::Sepolia => &SEPOLIA_CONFIG,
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
        _ => address!("68b3465833fb72a70ecdf485e0e4c7bd8665fc45"),
    }
}

// Global defaults for backward compatibility where chain is not easily accessible
pub const WETH_ADDRESS: Address = ETHEREUM_CONFIG.weth;
pub const USDC_ADDRESS: Address = ETHEREUM_CONFIG.usdc;
pub const USDS_ADDRESS: Address = ETHEREUM_CONFIG.usds.unwrap();
pub const SUSDS_ADDRESS: Address = ETHEREUM_CONFIG.susds.unwrap();
pub const DEFAULT_RPC_ENDPOINTS: &[&str] = ETHEREUM_CONFIG.default_rpc_endpoints;
pub const UNISWAP_V2_SUBGRAPH_URL: &str = "https://gateway.thegraph.com/api/1002e50af6d7c36e73dd4025908b89b7/subgraphs/id/A3Np3RQbaBA6oKJgiwDJeo5T3zrYfGHPWFYayMwtNDum";
pub const UNISWAP_V3_SUBGRAPH_URL: &str = "https://gateway.thegraph.com/api/1002e50af6d7c36e73dd4025908b89b7/subgraphs/id/5zvR82QoaXYFyDEKLZ9t6v9adgnptxYpKpSbxtgVENFV";

/// Uniswap V3 QuoterV2 — accurate on-chain swap quotes including tick crossing.
/// Use this instead of the in-memory constant-product approximation when accuracy matters.
pub const UNISWAP_V3_QUOTER_V2: Address = address!("61fFE014bA17989E743c5F6cB21bF9697530B21e");

/// Uniswap V4 singleton PoolManager (mainnet).
pub const UNISWAP_V4_POOL_MANAGER: Address = address!("000000000004444c5dc75cB358380D2e3dE08A90");

/// Uniswap V4 PoolManager per chain. The V4 swap-leg target MUST equal the
/// address the deployed ArbitrageRouter was constructed with, otherwise the
/// `target == poolManager` check fails and the leg falls through to a no-op.
pub fn uniswap_v4_pool_manager(chain: Chain) -> Address {
    match chain {
        Chain::Sepolia => address!("e03a1074c86cfedd5c142c4f04f1a1536e203543"),
        _ => UNISWAP_V4_POOL_MANAGER,
    }
}

/// Uniswap V4 Quoter (mainnet). Returns `None` for chains where V4 isn't deployed
/// (caller falls back to the in-memory concentrated-liquidity approximation).
pub fn uniswap_v4_quoter(chain: Chain) -> Option<Address> {
    match chain {
        Chain::Ethereum => Some(address!("52F0E24D1c21C8A0cB1e5a5dD6198556BD9E1203")),
        Chain::Sepolia => Some(address!("61B3f2011A92d183C7dbaDBdA940a7555Ccf9227")),
        _ => None,
    }
}

/// Uniswap V4 StateView — read-only view over PoolManager state.
pub fn uniswap_v4_state_view(chain: Chain) -> Option<Address> {
    match chain {
        Chain::Ethereum => Some(address!("7fFE42C4a5DEeA5b0feC41C94C136Cf115597227")),
        Chain::Sepolia => Some(address!("E1Dd9c3fA50EDB962E442f60DfBc432e24537E4C")),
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
    address!("4c9edd5852cd30587322a59340ebb55a002c8131"), // USDe
    address!("9D39A5DE30e57443BfF2A8307A412cb2c0076241"), // sUSDe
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
    address!("Cd5fE237363C5130022fFf4d1f8923fd5250ff51"), // weETH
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

/// Returns the default token universe for Ethereum Mainnet as a HashSet.
pub fn default_ethereum_token_set() -> HashSet<Address> {
    ETHEREUM_DEFAULT_TOKENS.iter().copied().collect()
}

/// Helper to build a Subgraph URL from an ID and an API key.
pub fn build_subgraph_url(id: &str, api_key: &str) -> String {
    format!("https://gateway.thegraph.com/api/{}/subgraphs/id/{}", api_key, id)
}
