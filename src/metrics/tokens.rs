// SPDX-License-Identifier: AGPL-3.0-or-later
//! Pure request-token estimation shared by the admission budget, the
//! pre-request audit, and offloaded preflight estimation.

use lazy_static::lazy_static;
use tiktoken_rs::cl100k_base;

lazy_static! {
    static ref BPE: tiktoken_rs::CoreBPE =
        cl100k_base().expect("failed to load cl100k_base tokenizer");
}

/// Whether a string leaf is a base64 data URI.
///
/// Any `data:` URI carrying a `;base64,` payload is a binary attachment, not
/// prompt text. The check is scheme-agnostic on purpose: `data:application/pdf`
/// and `data:video/mp4` payloads are as opaque as `data:image/png`, and
/// tokenizing them wastes CPU without producing a useful estimate.
fn is_base64_data_uri(text: &str) -> bool {
    text.starts_with("data:") && text.contains(";base64,")
}

/// Estimate token count for a JSON value by running its textual leaves
/// through the cl100k_base BPE tokenizer. Base64 data URI payloads are
/// skipped: they are binary attachments, not prompt text, and tokenizing
/// megabytes of opaque data wastes CPU without producing a useful estimate.
fn count_tokens_json(value: &serde_json::Value) -> u64 {
    match value {
        serde_json::Value::String(s) => {
            if is_base64_data_uri(s) {
                0
            } else {
                BPE.encode_ordinary(s).len() as u64
            }
        }
        serde_json::Value::Array(values) => values.iter().map(count_tokens_json).sum(),
        serde_json::Value::Object(map) => {
            let is_base64_source = |value: &serde_json::Value| {
                value.get("type").and_then(serde_json::Value::as_str) == Some("base64")
            };
            map.iter()
                .filter(|(key, value)| {
                    !(matches!(key.as_str(), "source" | "image_url") && is_base64_source(value))
                })
                .map(|(_, value)| count_tokens_json(value))
                .sum()
        }
        _ => serde_json::to_string(value)
            .map(|text| BPE.encode_ordinary(&text).len() as u64)
            .unwrap_or(0),
    }
}

/// Per-component token counts for one request body.
///
/// The audit records the three components separately, but every caller that
/// needs a total must derive it from these same numbers: the admission
/// token budget and the pre-request audit have to agree on what a request
/// costs, or a budget would be checked against a different estimate than the
/// one the request was admitted on.
pub(crate) fn request_token_components(
    messages: &[serde_json::Value],
    system: Option<&serde_json::Value>,
    tools: Option<&[serde_json::Value]>,
) -> (u64, u64, u64) {
    let msg_tokens: u64 = messages.iter().map(count_tokens_json).sum();
    let sys_tokens = system.map(count_tokens_json).unwrap_or(0);
    let tool_tokens = tools
        .map(|t| t.iter().map(count_tokens_json).sum())
        .unwrap_or(0);
    (msg_tokens, sys_tokens, tool_tokens)
}

/// Public component estimator for callers that need the same prompt-cost
/// breakdown the admission budget and pre-request audit use.
pub fn estimate_request_token_components(
    messages: &[serde_json::Value],
    system: Option<&serde_json::Value>,
    tools: Option<&[serde_json::Value]>,
) -> (u64, u64, u64) {
    request_token_components(messages, system, tools)
}

/// Estimate a request's input tokens without recording any metric.
///
/// The admission pass needs a request-level estimate before any tier is
/// attempted, while the per-tier audit runs only once a tier is dispatched;
/// both read the same request body, so both use this estimator.
pub fn estimate_request_tokens(
    messages: &[serde_json::Value],
    system: Option<&serde_json::Value>,
    tools: Option<&[serde_json::Value]>,
) -> u64 {
    let (msg_tokens, sys_tokens, tool_tokens) = request_token_components(messages, system, tools);
    msg_tokens + sys_tokens + tool_tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::record_pre_request_tokens;

    /// The admission token budget is checked against the pure estimator,
    /// while the admitted attempt is measured by the audit. Both must read
    /// the same request body, so the two totals have to be identical.
    #[test]
    fn estimate_request_tokens_matches_the_audit_total() {
        use serde_json::json;

        let body: serde_json::Value = serde_json::from_value(json!({
            "messages": [{"role": "user", "content": "Hello there"}],
            "system": "You are a helpful assistant.",
            "tools": [{"type": "function", "function": {"name": "calculator"}}]
        }))
        .unwrap();

        let messages = body["messages"].as_array().unwrap().clone();
        let system = Some(&body["system"]);
        let tools = Some(body["tools"].as_array().unwrap().as_slice());

        let audited = record_pre_request_tokens("estimate_tier", &messages, system, tools);
        let estimated = estimate_request_tokens(&messages, system, tools);

        assert_eq!(estimated, audited);
    }

    /// Base64 data URIs are skipped whatever their media type is: they are
    /// binary attachments, and tokenizing them would burn CPU for a useless
    /// estimate.
    #[test]
    fn base64_data_uris_are_not_tokenized() {
        use serde_json::json;

        for payload in [
            "data:image/png;base64,iVBORw0KGgo=",
            "data:application/pdf;base64,JVBERi0xLjQK",
            "data:video/mp4;base64,AAAAIGZ0eXBpc29t",
        ] {
            let value = json!(payload);
            assert_eq!(count_tokens_json(&value), 0, "payload: {payload}");
        }
    }

    /// A `data:` URI without a base64 payload is ordinary text and must
    /// still be tokenized.
    #[test]
    fn plain_data_uris_are_tokenized() {
        use serde_json::json;

        let value = json!("data:text/plain,hello");
        assert!(count_tokens_json(&value) > 0);
    }
}
