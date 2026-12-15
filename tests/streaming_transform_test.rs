// SPDX-License-Identifier: AGPL-3.0-or-later
//! Streaming transformer-chain coverage: per-frame response transforms on the
//! OpenAI -> Anthropic translated stream, `on_error` fallback semantics, and
//! per-stream isolation for stateful transformers (audit #2 and #3).

use bytes::Bytes;
use ccr_rust::config::TransformerEntry;
use ccr_rust::router::{stream_response_translated, BoxByteStream};
use ccr_rust::transformer::{
    ThinkTagTransformer, Transformer, TransformerChain, TransformerRegistry,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn chunk(delta: Value) -> String {
    chunk_with_finish(delta, None)
}

fn chunk_with_finish(delta: Value, finish_reason: Option<&str>) -> String {
    json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "test-model",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]
    })
    .to_string()
}

fn payload(frames: Vec<String>) -> String {
    let mut payload = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect::<String>();
    payload.push_str("data: [DONE]\n\n");
    payload
}

async fn run_stream(chain: TransformerChain, body: String) -> String {
    let byte_stream: BoxByteStream =
        Box::pin(futures::stream::iter([Ok::<Bytes, reqwest::Error>(
            Bytes::from(body),
        )]));
    let response = stream_response_translated(byte_stream, 8, None, "test-model", chain).await;
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

fn thinktag_chain() -> TransformerChain {
    TransformerChain::new().with_transformer(Arc::new(ThinkTagTransformer))
}

#[tokio::test]
async fn translated_stream_strips_think_tags_from_openai_deltas() {
    let body = payload(vec![
        chunk(json!({"content": "<think>x</think>y"})),
        chunk_with_finish(json!({"content": ""}), Some("stop")),
    ]);
    let sse = run_stream(thinktag_chain(), body).await;

    assert!(!sse.contains("<think>"), "tag leaked into client stream");
    assert!(
        !sse.contains(">x<"),
        "think content leaked into client stream"
    );
    assert!(sse.contains(r#""text":"y""#), "expected text y in: {sse}");
}

struct CountingTransformer {
    external: bool,
    calls: Arc<AtomicUsize>,
}

impl CountingTransformer {
    fn mangle(response: &mut Value, replacement: &str) {
        if let Some(choice) = response
            .get_mut("choices")
            .and_then(|choices| choices.as_array_mut())
            .and_then(|choices| choices.first_mut())
        {
            if let Some(delta) = choice.get_mut("delta") {
                delta["content"] = json!(replacement);
            }
        }
        response["content"] = json!(replacement);
    }
}

impl Transformer for CountingTransformer {
    fn name(&self) -> &str {
        if self.external {
            "external-counter"
        } else {
            "in-process-counter"
        }
    }

    fn is_external(&self) -> bool {
        self.external
    }

    fn transform_response(&self, mut response: Value) -> anyhow::Result<Value> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.external {
            Self::mangle(&mut response, "external-ran");
            return Ok(response);
        }
        Err(anyhow::anyhow!("transform failed"))
    }
}

#[tokio::test]
async fn external_plugins_are_skipped_per_frame() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = TransformerRegistry::new();
    registry.register(
        "external-counter",
        Arc::new(CountingTransformer {
            external: true,
            calls: calls.clone(),
        }),
    );
    let chain = registry.build_chain(&[TransformerEntry::Name("external-counter".to_string())]);

    let body = payload(vec![
        chunk(json!({"content": "hello"})),
        chunk_with_finish(json!({"content": ""}), Some("stop")),
    ]);
    let sse = run_stream(chain, body).await;

    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!sse.contains("external-ran"));
    assert!(sse.contains(r#""text":"hello""#));
}

#[tokio::test]
async fn failing_in_process_transform_falls_back_without_aborting_stream() {
    let calls = Arc::new(AtomicUsize::new(0));
    let chain = TransformerChain::new().with_transformer(Arc::new(CountingTransformer {
        external: false,
        calls: calls.clone(),
    }));

    let body = payload(vec![
        chunk(json!({"content": "hello"})),
        chunk_with_finish(json!({"content": ""}), Some("stop")),
    ]);
    let sse = run_stream(chain, body).await;

    assert!(calls.load(Ordering::SeqCst) > 0);
    assert!(sse.contains(r#""text":"hello""#), "stream aborted: {sse}");
    assert!(sse.contains("message_stop"), "terminal missing: {sse}");
}

#[tokio::test]
async fn transformed_non_chunk_frame_falls_back_to_original_frame() {
    // The registry ships no transformer that rewrites a frame into a
    // non-chunk object, so reuse the external one with `is_external` false
    // through a fresh registry entry.
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = TransformerRegistry::new();
    registry.register(
        "corrupting-counter",
        Arc::new(CorruptingTransformer {
            calls: calls.clone(),
        }),
    );
    let chain = registry.build_chain(&[TransformerEntry::Name("corrupting-counter".to_string())]);

    let body = payload(vec![
        chunk(json!({"content": "hello"})),
        chunk_with_finish(json!({"content": ""}), Some("stop")),
    ]);
    let sse = run_stream(chain, body).await;

    assert!(calls.load(Ordering::SeqCst) > 0);
    assert!(sse.contains(r#""text":"hello""#), "no fallback: {sse}");
    assert!(!sse.contains("corrupted"));
}

struct CorruptingTransformer {
    calls: Arc<AtomicUsize>,
}

impl Transformer for CorruptingTransformer {
    fn name(&self) -> &str {
        "corrupting-counter"
    }

    fn transform_response(&self, _response: Value) -> anyhow::Result<Value> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        // `id` must be a string, so this no longer deserializes as a chunk.
        Ok(json!({"id": 123, "choices": []}))
    }
}

#[tokio::test]
async fn concurrent_glm_streams_do_not_share_think_state() {
    let registry = TransformerRegistry::new();
    let chain = registry.build_chain(&[TransformerEntry::Name("glm".to_string())]);

    // Interleave stream A (opens `<think>secret` and terminates without
    // `</think>` or `finish_reason`) with stream B (sends `"hello"` using the
    // same chunk id while stream A is still open inside `<think>`).
    let (tx_a, rx_a) = tokio::sync::mpsc::channel::<Result<Bytes, reqwest::Error>>(4);
    let (tx_b, rx_b) = tokio::sync::mpsc::channel::<Result<Bytes, reqwest::Error>>(4);
    let stream_a: BoxByteStream = Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx_a));
    let stream_b: BoxByteStream = Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx_b));

    let resp_a = stream_response_translated(stream_a, 8, None, "test-model", chain.clone()).await;
    let resp_b = stream_response_translated(stream_b, 8, None, "test-model", chain.clone()).await;

    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let producer = tokio::spawn(async move {
        tx_a.send(Ok(Bytes::from(format!(
            "data: {}\n\n",
            chunk(json!({"content": "<think>secret"}))
        ))))
        .await
        .unwrap();
        let _ = ready_rx.await;
        // Stream A ends inside `<think>` without closing it or sending finish_reason.
        drop(tx_a);
    });

    // Give stream A's task a turn to process `<think>secret` before stream B sends `"hello"`.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    tx_b.send(Ok(Bytes::from(payload(vec![
        chunk(json!({"content": "hello"})),
        chunk_with_finish(json!({"content": ""}), Some("stop")),
    ]))))
    .await
    .unwrap();
    drop(tx_b);

    let clean_bytes = axum::body::to_bytes(resp_b.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let _ = ready_tx.send(());
    producer.await.unwrap();
    let poisoned_bytes = axum::body::to_bytes(resp_a.into_body(), 1024 * 1024)
        .await
        .unwrap();

    let poisoned = String::from_utf8(poisoned_bytes.to_vec()).unwrap();
    let clean = String::from_utf8(clean_bytes.to_vec()).unwrap();

    assert!(poisoned.contains("message_stop"), "poisoned stream aborted");
    assert!(!clean.contains("secret"), "state leaked across streams");
    assert!(clean.contains(r#""text":"hello""#), "clean stream: {clean}");

    let subsequent = run_stream(
        chain,
        payload(vec![
            chunk(json!({"content": "hello"})),
            chunk_with_finish(json!({"content": ""}), Some("stop")),
        ]),
    )
    .await;
    assert!(!subsequent.contains("secret"));
    assert!(subsequent.contains(r#""text":"hello""#));
}
