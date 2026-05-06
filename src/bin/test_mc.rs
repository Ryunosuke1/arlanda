use alloy::providers::{ProviderBuilder, Provider};

#[tokio::main]
async fn main() {
    let provider = ProviderBuilder::new().connect_http("http://localhost:8545".parse().unwrap());
    let _ = provider.multicall();
}
