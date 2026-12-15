//! Cosmos LCD (REST) client.
//!
//! Thin `reqwest` GET wrapper over a Cosmos SDK LCD endpoint. Provides a
//! generic `get_json` decoder and the `latest_height` convenience query used
//! to confirm node liveness and as a block reference for snapshots.

use serde::de::DeserializeOwned;

use crate::errors::ArlandaError;

/// Number of attempts (including the first) for a single LCD GET. Public LCDs
/// (e.g. polkachu's Neutron endpoint) rate-limit a discovery's burst of CosmWasm
/// smart-queries with HTTP 429, so we retry with an exponential, rate-limit-aware
/// backoff to ride out the limit window rather than dropping the whole discovery
/// on one throttled request. Kept modest (worst case ~3.5s/req) because the
/// discovery's per-query throttle is the primary defense and pagination tolerates
/// a partial result; the retry only needs to absorb the occasional 429.
const MAX_ATTEMPTS: u32 = 4;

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
        let shown = crate::redact_endpoint(&url);
        let mut last_err: Option<String> = None;
        for attempt in 0..MAX_ATTEMPTS {
            // `rate_limited` (429 / 5xx / timeout) backs off harder so a public
            // endpoint's rate-limit window passes before the next try.
            let rate_limited;
            match self.http.get(&url).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        return resp
                            .json::<T>()
                            .await
                            .map_err(|e| ArlandaError::RpcError(format!("lcd decode {shown}: {}", e.without_url())));
                    }
                    rate_limited = status.as_u16() == 429 || status.is_server_error();
                    last_err = Some(format!("lcd status {shown}: HTTP {status}"));
                }
                Err(e) => {
                    rate_limited = e.is_timeout();
                    last_err = Some(format!("lcd get {shown}: {}", e.without_url()));
                }
            }
            if attempt + 1 < MAX_ATTEMPTS {
                // Exponential backoff: rate-limited starts at 500ms (→500,1000,2000,
                // 4000,8000), other transient errors at 150ms.
                let base: u64 = if rate_limited { 500 } else { 150 };
                let ms = base.saturating_mul(1u64 << attempt.min(4));
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
        }
        Err(ArlandaError::RpcError(
            last_err.unwrap_or_else(|| format!("lcd get {shown}: unknown error")),
        ))
    }

    /// Execute a CosmWasm smart query against `contract` and return the inner
    /// payload of the `{"data": T}` envelope.
    ///
    /// `query_json` is the raw JSON query string (e.g. `{"config":{}}`). It is
    /// standard-base64 encoded and placed in the smart-query path:
    /// `GET /cosmwasm/wasm/v1/contract/{contract}/smart/{b64}`. The base64
    /// characters that are not path-safe (`+`, `/`, `=`) are percent-encoded so
    /// the path segment survives intact.
    pub async fn smart_query<T: DeserializeOwned>(
        &self,
        contract: &str,
        query_json: &str,
    ) -> Result<T, ArlandaError> {
        let b64 = base64_standard(query_json.as_bytes());
        let path = format!(
            "/cosmwasm/wasm/v1/contract/{contract}/smart/{}",
            percent_encode_b64(&b64)
        );
        #[derive(serde::Deserialize)]
        struct Envelope<U> {
            data: U,
        }
        let env: Envelope<T> = self.get_json(&path).await?;
        Ok(env.data)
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

/// Standard (RFC 4648) base64 encoding with `=` padding. Implemented inline to
/// avoid pulling a new direct dependency for this single use.
fn base64_standard(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Percent-encode the base64 characters (`+`, `/`, `=`) that are not safe in a
/// URL path segment, leaving the rest untouched.
fn percent_encode_b64(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '+' => o.push_str("%2B"),
            '/' => o.push_str("%2F"),
            '=' => o.push_str("%3D"),
            _ => o.push(c),
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_standard_matches_known_vectors() {
        assert_eq!(base64_standard(b""), "");
        assert_eq!(base64_standard(b"f"), "Zg==");
        assert_eq!(base64_standard(b"fo"), "Zm8=");
        assert_eq!(base64_standard(b"foo"), "Zm9v");
        assert_eq!(base64_standard(b"foob"), "Zm9vYg==");
        assert_eq!(base64_standard(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_standard(b"foobar"), "Zm9vYmFy");
        // The Astroport config query, base64-encoded.
        assert_eq!(base64_standard(br#"{"config":{}}"#), "eyJjb25maWciOnt9fQ==");
    }

    #[test]
    fn percent_encode_b64_escapes_path_unsafe_chars() {
        assert_eq!(percent_encode_b64("Zm9vYg=="), "Zm9vYg%3D%3D");
        assert_eq!(percent_encode_b64("a+b/c="), "a%2Bb%2Fc%3D");
        assert_eq!(percent_encode_b64("plain"), "plain");
    }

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

    #[tokio::test]
    async fn astroport_factory_config_smart_query_live() {
        if std::env::var("COSMOS_LIVE").is_err() {
            return; // gated
        }
        // Astroport factory on Neutron.
        const FACTORY: &str =
            "neutron1hptk0k5kng7hjy35vmh009qd5m6l33609nypgf2yc6nqnewduqasxplt4e";
        let lcd = std::env::var("NEUTRON_LCD")
            .unwrap_or_else(|_| "https://neutron-rest.publicnode.com".to_string());
        let c = CosmosLcdClient::new(&lcd);

        #[derive(serde::Deserialize)]
        struct PairConfig {
            #[allow(dead_code)]
            code_id: u64,
        }
        #[derive(serde::Deserialize)]
        struct Config {
            owner: String,
            pair_configs: Vec<PairConfig>,
        }

        let cfg: Config = c.smart_query(FACTORY, r#"{"config":{}}"#).await.unwrap();
        assert!(!cfg.owner.is_empty(), "factory owner should be non-empty");
        assert!(
            !cfg.pair_configs.is_empty(),
            "factory pair_configs should be non-empty"
        );
    }
}
