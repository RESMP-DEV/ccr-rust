// SPDX-License-Identifier: AGPL-3.0-or-later

//! Bounded in-memory cache and SSE stream tap for authentic Gemini
//! `extra_content.google.thought_signature` values keyed by tool `call_id`.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::Value;

use super::streaming::BoxByteStream;
use super::types::OpenAIResponse;
use crate::sse::SseFrameDecoder;

pub const MAX_ENTRIES: usize = 10_000;
pub const DEFAULT_TTL: Duration = Duration::from_secs(7200);
const GEMINI_THOUGHT_SIG_BYPASS: &str = "skip_thought_signature_validator";

#[derive(Debug, Clone)]
struct CacheEntry {
    signature: String,
    recorded_at: Instant,
    seq: u64,
}

#[derive(Debug)]
pub struct ThoughtSignatureCache {
    entries: Mutex<HashMap<String, CacheEntry>>,
    ttl: Duration,
    max_entries: usize,
    next_seq: AtomicU64,
}

impl Default for ThoughtSignatureCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ThoughtSignatureCache {
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_TTL, MAX_ENTRIES)
    }

    pub fn with_limits(ttl: Duration, max_entries: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            ttl,
            max_entries,
            next_seq: AtomicU64::new(0),
        }
    }

    pub fn record(&self, call_id: &str, signature: &str) {
        if call_id.is_empty()
            || signature.is_empty()
            || signature == GEMINI_THOUGHT_SIG_BYPASS
            || self.max_entries == 0
            || self.ttl.is_zero()
        {
            return;
        }

        let now = Instant::now();
        let mut entries = self.entries.lock();
        entries.retain(|_, entry| now.saturating_duration_since(entry.recorded_at) < self.ttl);

        if !entries.contains_key(call_id) {
            while entries.len() >= self.max_entries {
                let Some(oldest_key) = entries
                    .iter()
                    .min_by_key(|(_, entry)| (entry.recorded_at, entry.seq))
                    .map(|(key, _)| key.clone())
                else {
                    break;
                };
                entries.remove(&oldest_key);
            }
        }

        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        entries.insert(
            call_id.to_string(),
            CacheEntry {
                signature: signature.to_string(),
                recorded_at: now,
                seq,
            },
        );
    }

    pub fn get(&self, call_id: &str) -> Option<String> {
        if call_id.is_empty() {
            return None;
        }

        let now = Instant::now();
        let mut entries = self.entries.lock();
        match entries.get(call_id) {
            Some(entry) if now.saturating_duration_since(entry.recorded_at) < self.ttl => {
                Some(entry.signature.clone())
            }
            Some(_) => {
                entries.remove(call_id);
                None
            }
            None => None,
        }
    }

    pub fn record_from_openai_response(&self, resp: &OpenAIResponse) {
        for choice in &resp.choices {
            let Some(tool_calls) = choice.message.tool_calls.as_deref() else {
                continue;
            };
            for tool_call in tool_calls {
                let Some(call_id) = tool_call.id.as_deref() else {
                    continue;
                };
                let Some(signature) = tool_call
                    .extra_content
                    .as_ref()
                    .and_then(|ec| ec.pointer("/google/thought_signature"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                self.record(call_id, signature);
            }
        }
    }
}

#[derive(Deserialize)]
struct GeminiSseChunk {
    #[serde(default)]
    choices: Vec<GeminiSseChoice>,
}

#[derive(Deserialize)]
struct GeminiSseChoice {
    #[serde(default)]
    delta: GeminiSseDelta,
}

#[derive(Deserialize, Default)]
struct GeminiSseDelta {
    #[serde(default)]
    tool_calls: Option<Vec<GeminiSseToolCall>>,
}

#[derive(Deserialize)]
struct GeminiSseToolCall {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    extra_content: Option<Value>,
}

fn record_sse_frame(
    data: &str,
    pending: &mut BTreeMap<usize, (Option<String>, Option<String>)>,
    cache: &ThoughtSignatureCache,
) {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return;
    }
    let Ok(chunk) = serde_json::from_str::<GeminiSseChunk>(trimmed) else {
        return;
    };
    for choice in chunk.choices {
        let Some(tool_calls) = choice.delta.tool_calls else {
            continue;
        };
        for tc in tool_calls {
            let entry = pending.entry(tc.index).or_default();
            if let Some(id) = tc.id.as_deref().filter(|id| !id.is_empty()) {
                if entry.0.as_deref() != Some(id) {
                    if entry.0.is_some() {
                        entry.1 = None;
                    }
                    entry.0 = Some(id.to_string());
                }
            }
            if let Some(sig) = tc
                .extra_content
                .as_ref()
                .and_then(|ec| ec.pointer("/google/thought_signature"))
                .and_then(Value::as_str)
                .filter(|sig| !sig.is_empty() && *sig != GEMINI_THOUGHT_SIG_BYPASS)
            {
                entry.1 = Some(sig.to_string());
            }
            if let (Some(id), Some(sig)) = (entry.0.as_deref(), entry.1.as_deref()) {
                cache.record(id, sig);
            }
        }
    }
}

struct TapState {
    inner: BoxByteStream,
    decoder: SseFrameDecoder,
    pending: BTreeMap<usize, (Option<String>, Option<String>)>,
    cache: Arc<ThoughtSignatureCache>,
    finished: bool,
}

pub(super) fn tap_gemini_sse_stream(
    byte_stream: BoxByteStream,
    cache: Arc<ThoughtSignatureCache>,
) -> BoxByteStream {
    let state = TapState {
        inner: byte_stream,
        decoder: SseFrameDecoder::new(),
        pending: BTreeMap::new(),
        cache,
        finished: false,
    };

    Box::pin(futures::stream::unfold(state, |mut state| async move {
        if state.finished {
            return None;
        }
        match state.inner.next().await {
            Some(Ok(bytes)) => {
                for frame in state.decoder.push(&bytes) {
                    record_sse_frame(&frame.data, &mut state.pending, &state.cache);
                }
                Some((Ok(bytes), state))
            }
            Some(Err(err)) => {
                for frame in state.decoder.finish() {
                    record_sse_frame(&frame.data, &mut state.pending, &state.cache);
                }
                state.finished = true;
                Some((Err(err), state))
            }
            None => {
                for frame in state.decoder.finish() {
                    record_sse_frame(&frame.data, &mut state.pending, &state.cache);
                }
                None
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use futures::stream;
    use serde_json::json;

    fn make_byte_stream(chunks: Vec<&'static str>) -> BoxByteStream {
        Box::pin(stream::iter(chunks.into_iter().map(|chunk| {
            Ok::<Bytes, reqwest::Error>(Bytes::from_static(chunk.as_bytes()))
        })))
    }

    async fn drain_stream(mut stream: BoxByteStream) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            out.extend_from_slice(&item.expect("stream chunk should succeed"));
        }
        out
    }

    #[test]
    fn record_ignores_empty_and_bypass_sentinel() {
        let cache = ThoughtSignatureCache::new();
        cache.record("", "sig-1");
        cache.record("call_1", "");
        cache.record("call_1", GEMINI_THOUGHT_SIG_BYPASS);

        assert_eq!(cache.get(""), None);
        assert_eq!(cache.get("call_1"), None);

        cache.record("call_1", "sig-authentic");
        assert_eq!(cache.get("call_1").as_deref(), Some("sig-authentic"));
    }

    #[test]
    fn cache_expires_entries_after_ttl() {
        let cache = ThoughtSignatureCache::with_limits(Duration::from_millis(20), 10);
        cache.record("call_ttl", "sig-ttl");
        assert_eq!(cache.get("call_ttl").as_deref(), Some("sig-ttl"));

        std::thread::sleep(Duration::from_millis(35));
        assert_eq!(cache.get("call_ttl"), None);
    }

    #[test]
    fn cache_evicts_expired_before_oldest_and_evicts_oldest_at_capacity() {
        let cache = ThoughtSignatureCache::with_limits(Duration::from_secs(60), 2);
        cache.record("call_1", "sig-1");
        cache.record("call_2", "sig-2");
        cache.record("call_3", "sig-3");

        assert_eq!(cache.get("call_1"), None);
        assert_eq!(cache.get("call_2").as_deref(), Some("sig-2"));
        assert_eq!(cache.get("call_3").as_deref(), Some("sig-3"));

        let ttl_cache = ThoughtSignatureCache::with_limits(Duration::from_millis(20), 2);
        ttl_cache.record("old_expired", "sig-old");
        std::thread::sleep(Duration::from_millis(35));
        ttl_cache.record("fresh_1", "sig-f1");
        ttl_cache.record("fresh_2", "sig-f2");

        assert_eq!(ttl_cache.get("old_expired"), None);
        assert_eq!(ttl_cache.get("fresh_1").as_deref(), Some("sig-f1"));
        assert_eq!(ttl_cache.get("fresh_2").as_deref(), Some("sig-f2"));
    }

    #[test]
    fn record_from_openai_response_extracts_authentic_signatures() {
        let resp: OpenAIResponse = serde_json::from_value(json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "created": 1730000000,
            "model": "gemini-4-hydrogen",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "call_ok",
                            "type": "function",
                            "function": {"name": "a", "arguments": "{}"},
                            "extra_content": {"google": {"thought_signature": "sig-nonstream"}}
                        },
                        {
                            "id": "call_bypass",
                            "type": "function",
                            "function": {"name": "b", "arguments": "{}"},
                            "extra_content": {"google": {"thought_signature": GEMINI_THOUGHT_SIG_BYPASS}}
                        },
                        {
                            "id": "call_missing",
                            "type": "function",
                            "function": {"name": "c", "arguments": "{}"}
                        }
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        }))
        .expect("valid OpenAIResponse");

        let cache = ThoughtSignatureCache::new();
        cache.record_from_openai_response(&resp);

        assert_eq!(cache.get("call_ok").as_deref(), Some("sig-nonstream"));
        assert_eq!(cache.get("call_bypass"), None);
        assert_eq!(cache.get("call_missing"), None);
    }

    #[tokio::test]
    async fn sse_tap_same_chunk_preserves_bytes_and_records_signature() {
        let cache = Arc::new(ThoughtSignatureCache::new());
        let frame = concat!(
            r#"data: {"id":"c1","object":"chat.completion.chunk","created":1,"model":"gemini","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_same","type":"function","function":{"name":"fn","arguments":"{}"},"extra_content":{"google":{"thought_signature":"sig-same"}}}]}}]}"#,
            "\n\n",
            "data: [DONE]\n\n"
        );
        let tapped = tap_gemini_sse_stream(make_byte_stream(vec![frame]), cache.clone());
        let out = drain_stream(tapped).await;

        assert_eq!(out, frame.as_bytes());
        assert_eq!(cache.get("call_same").as_deref(), Some("sig-same"));
    }

    #[tokio::test]
    async fn sse_tap_split_chunk_id_first_and_sig_first() {
        let cache = Arc::new(ThoughtSignatureCache::new());
        let chunks = vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_id_first\",\"function\":{\"name\":\"a\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"extra_content\":{\"google\":{\"thought_signature\":\"sig-id-first\"}}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"extra_content\":{\"google\":{\"thought_signature\":\"sig-first\"}}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_sig_first\",\"function\":{\"name\":\"b\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let expected: Vec<u8> = chunks.iter().flat_map(|c| c.as_bytes()).copied().collect();
        let tapped = tap_gemini_sse_stream(make_byte_stream(chunks), cache.clone());
        let out = drain_stream(tapped).await;

        assert_eq!(out, expected);
        assert_eq!(cache.get("call_id_first").as_deref(), Some("sig-id-first"));
        assert_eq!(cache.get("call_sig_first").as_deref(), Some("sig-first"));
    }

    #[tokio::test]
    async fn sse_tap_parallel_tool_calls_and_tcp_fragmentation() {
        let cache = Arc::new(ThoughtSignatureCache::new());
        let chunks = vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_p0\"},",
            "{\"index\":1,\"id\":\"call_p1\"}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"extra_content\":{\"google\":{\"thought_signature\":\"sig-p1\"}}},",
            "{\"index\":0,\"extra_content\":{\"google\":{\"thought_signature\":\"sig-p0\"}}}]}}]}\n\n",
        ];
        let tapped = tap_gemini_sse_stream(make_byte_stream(chunks), cache.clone());
        let _ = drain_stream(tapped).await;

        assert_eq!(cache.get("call_p0").as_deref(), Some("sig-p0"));
        assert_eq!(cache.get("call_p1").as_deref(), Some("sig-p1"));
    }

    #[tokio::test]
    async fn sse_tap_flushes_tail_frame_on_eof() {
        let cache = Arc::new(ThoughtSignatureCache::new());
        let tail_without_blank_line =
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_tail\",\"extra_content\":{\"google\":{\"thought_signature\":\"sig-tail\"}}}]}}]}\n";
        let tapped = tap_gemini_sse_stream(
            make_byte_stream(vec![tail_without_blank_line]),
            cache.clone(),
        );
        let out = drain_stream(tapped).await;

        assert_eq!(out, tail_without_blank_line.as_bytes());
        assert_eq!(cache.get("call_tail").as_deref(), Some("sig-tail"));
    }
}
