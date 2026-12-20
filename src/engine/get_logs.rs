//! Adaptive eth_getLogs chunking for provider address/topic caps.
use alloy::providers::Provider;
use alloy::rpc::types::Filter;
use crate::errors::ArlandaError;

/// address/topic cap (publicnode: HTTP 403 `-32602` "A maximum of 10
/// addresses is allowed"; dRPC: `-32602` "exceed max addresses or topics
/// per search position"). Such errors are recoverable by shrinking the
/// chunk; anything else is not.
pub(super) fn is_get_logs_cap_error(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("maximum of") && m.contains("address")
        || m.contains("exceed max addresses")
        || m.contains("too many addresses")
        || m.contains("too many topics")
}

/// Parse the numeric cap out of e.g. "A maximum of 10 addresses is
/// allowed", so the retry can jump straight to the provider's limit
/// instead of halving blindly.
pub(super) fn parse_get_logs_cap(msg: &str) -> Option<usize> {
    let m = msg.to_ascii_lowercase();
    let rest = m.split("maximum of").nth(1)?;
    rest.split_whitespace().next()?.parse().ok().filter(|&n| n > 0)
}

/// Fetch `eth_getLogs` for a filter built from slices of `items`,
/// adapting to the provider's per-filter address/topic cap.
///
/// The first chunk is probed sequentially: on a cap error the chunk
/// shrinks (to the parsed cap when the message carries one, else by
/// halving) and retries, so a provider capping at 10 addresses
/// (publicnode free tier) no longer fails the whole refresh just
/// because the default chunk is 200 — previously every catch-up /
/// polling refresh on publicnode errored, WS never marked active, and
/// the analytic topology stayed frozen at its discovery snapshot.
/// Remaining chunks then fetch in parallel (16 in flight) at the
/// learned size, each still splitting adaptively on a cap error.
pub(super) async fn get_logs_chunked<P, T, F>(
    provider: &P,
    items: Vec<T>,
    chunk: usize,
    label: &'static str,
    make_filter: F,
) -> Result<Vec<alloy::rpc::types::Log>, ArlandaError>
where
    P: Provider + Clone + Send + std::marker::Sync + 'static,
    T: Clone + Send + std::marker::Sync + 'static,
    F: for<'a> Fn(&'a [T]) -> Filter + Clone + Send + std::marker::Sync + 'static,
{
    if items.is_empty() {
        return Ok(Vec::new());
    }
    // Probe: learn the provider cap from the first chunk.
    let mut size = chunk.max(1).min(items.len());
    let mut logs = loop {
        let filter = make_filter(&items[..size]);
        match provider.get_logs(&filter).await {
            Ok(part) => break part,
            Err(e) => {
                let msg = e.to_string();
                if size > 1 && is_get_logs_cap_error(&msg) {
                    let next = parse_get_logs_cap(&msg)
                        .map(|cap| cap.min(size - 1))
                        .unwrap_or(size / 2)
                        .max(1);
                    tracing::warn!(
                        "get_logs({label}): provider cap hit at chunk {size}, retrying at {next}"
                    );
                    size = next;
                    continue;
                }
                return Err(ArlandaError::RpcError(format!("get_logs({label}): {msg}")));
            }
        }
    };
    if size >= items.len() {
        return Ok(logs);
    }
    // Rest in parallel at the learned size; a chunk that still hits a
    // cap (cap learned from addresses may not match topics) splits.
    let rest: Vec<T> = items[size..].to_vec();
    let mut set = tokio::task::JoinSet::new();
    for batch in rest.chunks(size) {
        let batch: Vec<T> = batch.to_vec();
        let provider = provider.clone();
        let make_filter = make_filter.clone();
        set.spawn(async move {
            let mut out = Vec::new();
            let mut stack: Vec<Vec<T>> = vec![batch];
            while let Some(slice) = stack.pop() {
                let filter = make_filter(&slice);
                match provider.get_logs(&filter).await {
                    Ok(part) => out.extend(part),
                    Err(e) => {
                        let msg = e.to_string();
                        if slice.len() > 1 && is_get_logs_cap_error(&msg) {
                            let cap = parse_get_logs_cap(&msg)
                                .unwrap_or(slice.len() / 2)
                                .clamp(1, slice.len() - 1);
                            for sub in slice.chunks(cap) {
                                stack.push(sub.to_vec());
                            }
                            continue;
                        }
                        return Err(ArlandaError::RpcError(format!(
                            "get_logs({label}): {msg}"
                        )));
                    }
                }
            }
            Ok(out)
        });
        // Bound in-flight requests; drain as they finish.
        if set.len() >= 16 {
            if let Some(joined) = set.join_next().await {
                logs.extend(joined.map_err(|e| {
                    ArlandaError::RpcError(format!("get_logs({label}) task: {e}"))
                })??);
            }
        }
    }
    while let Some(joined) = set.join_next().await {
        logs.extend(joined.map_err(|e| {
            ArlandaError::RpcError(format!("get_logs({label}) task: {e}"))
        })??);
    }
    Ok(logs)
}

