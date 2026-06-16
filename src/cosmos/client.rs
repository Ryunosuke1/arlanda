//! Cosmos LCD (REST) client.
//!
//! Thin `reqwest` GET wrapper over a Cosmos SDK LCD endpoint. Provides a
//! generic `get_json` decoder and the `latest_height` convenience query used
//! to confirm node liveness and as a block reference for snapshots.

use serde::de::DeserializeOwned;

use crate::errors::ArlandaError;

/// Number of attempts (including the first) for a single LCD GET.
const MAX_ATTEMPTS: u32 = 3;

#[derive(Clone)]
pub struct CosmosLcdClient {
    base: String,
    http: reqwest::Client,
}

impl CosmosLcdClient {
    /// Construct a client for an LCD base URL (e.g. `https://lcd.osmosis.zone`).
    /// A trailing slash is normalized away so `path` arguments can start with `/`.
    pub fn new(base: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            http: reqwest::Client::new(),
        }
    }

    /// GET `{base}{path}` and decode the JSON body into `T`.
    ///
    /// `path` should start with `/`. Retries transport-level failures a small
    /// number of times with a short linear backoff.
    pub async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, ArlandaError> {
        let url = format!("{}{}", self.base, path);
        let mut last_err: Option<String> = None;
        for attempt in 0..MAX_ATTEMPTS {
            match self.http.get(&url).send().await {
                Ok(resp) => match resp.error_for_status() {
                    Ok(resp) => {
                        return resp
                            .json::<T>()
                            .await
                            .map_err(|e| ArlandaError::RpcError(format!("lcd decode {url}: {e}")));
                    }
                    Err(e) => last_err = Some(format!("lcd status {url}: {e}")),
                },
                Err(e) => last_err = Some(format!("lcd get {url}: {e}")),
            }
            if attempt + 1 < MAX_ATTEMPTS {
                tokio::time::sleep(std::time::Duration::from_millis(
                    150 * (attempt as u64 + 1),
                ))
                .await;
            }
        }
        Err(ArlandaError::RpcError(
            last_err.unwrap_or_else(|| format!("lcd get {url}: unknown error")),
        ))
    }

    /// Query the latest committed block height via the Tendermint service.
    pub async fn latest_height(&self) -> Result<u64, ArlandaError> {
        #[derive(serde::Deserialize)]
        struct H {
            block: B,
        }
        #[derive(serde::Deserialize)]
        struct B {
            header: Hd,
        }
        #[derive(serde::Deserialize)]
        struct Hd {
            height: String,
        }
        let h: H = self
            .get_json("/cosmos/base/tendermint/v1beta1/blocks/latest")
            .await?;
        h.block
            .header
            .height
            .parse()
            .map_err(|_| ArlandaError::RpcError("bad height".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_trims_trailing_slash() {
        let c = CosmosLcdClient::new("https://lcd.osmosis.zone/");
        assert_eq!(c.base, "https://lcd.osmosis.zone");
    }

    #[tokio::test]
    async fn lcd_node_info_live() {
        if std::env::var("COSMOS_LIVE").is_err() {
            return; // gated
        }
        let c = CosmosLcdClient::new("https://lcd.osmosis.zone");
        let h = c.latest_height().await.unwrap();
        assert!(h > 0);
    }
}
