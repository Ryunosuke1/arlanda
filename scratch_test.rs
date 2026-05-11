use alloy::providers::{Provider, ProviderBuilder};
use tokio;

#[tokio::main]
async fn main() {
    let provider = ProviderBuilder::new().connect_http("http://localhost".parse().unwrap());
    let mut multicall = provider.multicall();
}
