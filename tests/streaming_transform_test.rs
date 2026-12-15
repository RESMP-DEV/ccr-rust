// SPDX-License-Identifier: AGPL-3.0-or-later
//! Streaming transformer-chain coverage: per-frame response transforms on the
//! OpenAI -> Anthropic translated stream, `on_error` fallback semantics, and
//! per-stream isolation for stateful transformers (audit #2 and #3).

use bytes::Bytes;
use ccr_rust::config::TransformerEntry;
use ccr_rust::router::{stream_response_translated, BoxByteStream};
use ccr_rust::transform::{GlmTransformer, OpenAiToAnthropicTransformer};
use ccr_rust::transformer::{
    ThinkTagTransformer, Transformer, TransformerChain, TransformerRegistry,
};
use futures::StreamExt;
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

/// Events of an Anthropic SSE response, as `(event, data)` pairs.
fn anthropic_events(sse: &str) -> Vec<(String, Value)> {
    sse.split("\n\n")
        .filter_map(|frame| {
            let event = frame
                .lines()
                .find_map(|line| line.strip_prefix("event: "))?
                .to_string();
            let data = frame.lines().find_map(|line| line.strip_prefix("data: "))?;
            Some((event, serde_json::from_str::<Value>(data).ok()?))
        })
        .collect()
}

/// Text of every `content_block_delta` of an Anthropic SSE response.
fn anthropic_text_deltas(sse: &str) -> Vec<String> {
    anthropic_events(sse)
        .into_iter()
        .filter(|(event, _)| event == "content_block_delta")
        .filter_map(|(_, data)| data["delta"]["text"].as_str().map(str::to_string))
        .collect()
}

/// Anthropic SSE frames of a passthrough stream.
fn anthropic_sse(frames: &[Value]) -> String {
    let mut payload = String::new();
    for frame in frames {
        payload.push_str(&format!(
            "event: {}\ndata: {}\n\n",
            frame["type"].as_str().unwrap_or_default(),
            frame
        ));
    }
    payload
}

fn thinktag_chain() -> TransformerChain {
    TransformerChain::new().with_transformer(Arc::new(ThinkTagTransformer::default()))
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
async fn split_think_tags_do_not_leak_across_stream_frames() {
    // The tag, the reasoning content, and the closing tag arrive in
    // different frames: none of them may reach the client.
    let body = payload(vec![
        chunk(json!({"content": "<thi"})),
        chunk(json!({"content": "nk>sec"})),
        chunk(json!({"content": "ret</thi"})),
        chunk(json!({"content": "nk>visible"})),
        chunk_with_finish(json!({"content": ""}), Some("stop")),
    ]);
    let sse = run_stream(thinktag_chain(), body).await;

    assert!(
        !sse.contains("think"),
        "tag leaked into client stream: {sse}"
    );
    assert!(!sse.contains(">"), "tag leaked into client stream: {sse}");
    assert!(!sse.contains("sec"), "think content leaked: {sse}");
    assert!(!sse.contains("ret"), "think content leaked: {sse}");
    assert!(sse.contains(r#""text":"visible""#), "text lost: {sse}");
}

#[tokio::test]
async fn shape_incompatible_transformer_does_not_disable_the_chain() {
    // `openai-to-anthropic` converts a complete OpenAI response and cannot
    // handle a streaming chunk: it must be skipped, not fail the chain.
    let body = payload(vec![
        chunk(json!({"content": "<think>x</think>hello"})),
        chunk_with_finish(json!({"content": ""}), Some("stop")),
    ]);

    for order in 0..2 {
        let chain = if order == 0 {
            TransformerChain::new()
                .with_transformer(Arc::new(OpenAiToAnthropicTransformer))
                .with_transformer(Arc::new(ThinkTagTransformer::default()))
        } else {
            TransformerChain::new()
                .with_transformer(Arc::new(ThinkTagTransformer::default()))
                .with_transformer(Arc::new(OpenAiToAnthropicTransformer))
        };

        let sse = run_stream(chain, body.clone()).await;
        assert!(
            sse.contains(r#""text":"hello""#),
            "the working transformer was disabled, order {order}: {sse}"
        );
        assert!(
            !sse.contains("<think>"),
            "the working transformer was disabled, order {order}: {sse}"
        );
    }
}

#[test]
fn shared_glm_instance_keeps_streams_separate() {
    // One shared transformer instance, two interleaved streams: the parse
    // position of one stream must not affect the other.
    let transformer = GlmTransformer::default();

    let stream_a = transformer
        .transform_response(json!({
            "id": "stream-a",
            "choices": [{"index": 0, "delta": {"content": "<think>secret"}}]
        }))
        .unwrap();
    assert_eq!(stream_a["choices"][0]["delta"]["content"], "");

    let stream_b = transformer
        .transform_response(json!({
            "id": "stream-b",
            "choices": [{"index": 0, "delta": {"content": "hello"}}]
        }))
        .unwrap();
    assert_eq!(stream_b["choices"][0]["delta"]["content"], "hello");
    assert!(stream_b["choices"][0]["delta"]
        .get("reasoning_content")
        .is_none());

    let stream_a_end = transformer
        .transform_response(json!({
            "id": "stream-a",
            "choices": [{"index": 0, "delta": {"content": "</think>"}}]
        }))
        .unwrap();
    assert_eq!(stream_a_end["choices"][0]["delta"]["content"], "");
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

    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let producer = tokio::spawn(async move {
        tx_a.send(Ok(Bytes::from(format!(
            "data: {}\n\n",
            chunk(json!({"content": "<think>secret"}))
        ))))
        .await
        .unwrap();
        let _ = release_rx.await;
        // Stream A ends inside `<think>` without closing it or sending finish_reason.
        drop(tx_a);
    });

    // Deterministic synchronization: stream A emits its first output only
    // after it processed the `<think>secret` frame, so the interleaving is
    // proven by the stream output instead of a sleep.
    let mut body_a = resp_a.into_body().into_data_stream();
    let first_a = body_a
        .next()
        .await
        .expect("stream A produced no output")
        .expect("stream A failed");
    assert!(!first_a.is_empty(), "stream A produced an empty frame");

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
    let _ = release_tx.send(());
    producer.await.unwrap();

    let mut poisoned_bytes = first_a.to_vec();
    while let Some(chunk) = body_a.next().await {
        poisoned_bytes.extend_from_slice(&chunk.expect("stream A failed"));
    }

    let poisoned = String::from_utf8(poisoned_bytes).unwrap();
    let clean = String::from_utf8(clean_bytes.to_vec()).unwrap();

    assert!(poisoned.contains("message_stop"), "poisoned stream aborted");
    // Stream A must really have been transformed: its raw tag and reasoning
    // text never reach the client as a text delta.
    for text in anthropic_text_deltas(&poisoned) {
        assert!(
            !text.contains("<think>"),
            "stream A emitted the raw think tag as text: {poisoned}"
        );
        assert!(
            !text.contains("secret"),
            "stream A emitted reasoning as text: {poisoned}"
        );
    }
    assert!(
        !poisoned.contains("<think>"),
        "stream A emitted the raw think tag: {poisoned}"
    );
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

/// A stateful transformer that rewrites a frame into a non-chunk object.
#[derive(Clone)]
struct StateCorruptingTransformer {
    parse_position: Arc<AtomicUsize>,
}

impl Transformer for StateCorruptingTransformer {
    fn name(&self) -> &str {
        "state-corrupting"
    }

    fn transform_response(&self, _response: Value) -> anyhow::Result<Value> {
        // A stateful transformer advances its parse position before it
        // produces a frame the router cannot use.
        self.parse_position.fetch_add(1, Ordering::SeqCst);
        // `id` must be a string, so this no longer deserializes as a chunk.
        Ok(json!({"id": 123, "choices": []}))
    }

    fn snapshot_state(&self, _frame: &Value) -> Option<Box<dyn std::any::Any + Send>> {
        Some(Box::new(self.parse_position.load(Ordering::SeqCst)))
    }

    fn restore_state(&self, snapshot: Box<dyn std::any::Any + Send>) {
        if let Ok(position) = snapshot.downcast::<usize>() {
            self.parse_position.store(*position, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn fallback_to_the_original_chunk_does_not_commit_the_transformer_state() {
    let parse_position = Arc::new(AtomicUsize::new(0));
    let chain = TransformerChain::new().with_transformer(Arc::new(StateCorruptingTransformer {
        parse_position: parse_position.clone(),
    }));

    let body = payload(vec![
        chunk(json!({"content": "hello"})),
        chunk_with_finish(json!({"content": ""}), Some("stop")),
    ]);
    let sse = run_stream(chain, body).await;

    assert!(sse.contains(r#""text":"hello""#), "no fallback: {sse}");
    assert_eq!(
        parse_position.load(Ordering::SeqCst),
        0,
        "the state of the rejected frame was committed"
    );
}

#[tokio::test]
async fn done_flushes_the_text_held_back_for_a_possible_tag() {
    // The provider ends with `[DONE]` and sends no `finish_reason` chunk:
    // the text ThinkTag held back for a possible tag must still be delivered
    // before the open block is closed, and the stop reason must stay null.
    let body = payload(vec![chunk(json!({"content": "answer <thi"}))]);
    let sse = run_stream(thinktag_chain(), body).await;

    assert_eq!(
        anthropic_text_deltas(&sse),
        vec!["answer ", "<thi"],
        "the held-back text was lost at [DONE]: {sse}"
    );
    let events = anthropic_events(&sse);
    let stop_position = events
        .iter()
        .position(|(event, _)| event == "content_block_stop")
        .expect("the text block was never closed");
    let flushed_position = events
        .iter()
        .position(|(_, data)| data["delta"]["text"] == "<thi")
        .expect("the flushed text is missing");
    assert!(
        flushed_position < stop_position,
        "the flushed text arrived after the block was closed: {sse}"
    );
    let message_delta = events
        .iter()
        .find(|(event, _)| event == "message_delta")
        .map(|(_, data)| data.clone())
        .expect("the message terminal is missing");
    assert_eq!(
        message_delta["delta"]["stop_reason"],
        Value::Null,
        "the [DONE] flush changed the stop reason: {sse}"
    );
}

#[tokio::test]
async fn done_does_not_flush_text_held_inside_a_thinking_block() {
    let body = payload(vec![chunk(json!({"content": "<think>hidden <thi"}))]);
    let sse = run_stream(thinktag_chain(), body).await;

    assert_eq!(
        anthropic_text_deltas(&sse),
        Vec::<String>::new(),
        "reasoning was flushed as text at [DONE]: {sse}"
    );
    assert!(
        !sse.contains("hidden"),
        "reasoning leaked into the stream: {sse}"
    );
}

#[tokio::test]
async fn upstream_output_tokens_are_estimated_from_the_original_chunk() {
    // The provider reports no usage, so the output estimate counts the text
    // the provider produced. ThinkTag leaves only `ok`, so an estimate taken
    // from the transformed chunk would be zero.
    let reasoning = "x".repeat(80);
    let body = payload(vec![chunk_with_finish(
        json!({"content": format!("<think>{reasoning}</think>ok")}),
        Some("stop"),
    )]);
    let sse = run_stream(thinktag_chain(), body).await;

    assert_eq!(anthropic_text_deltas(&sse), vec!["ok"], "text lost: {sse}");
    let usage = anthropic_events(&sse)
        .iter()
        .find(|(event, _)| event == "message_delta")
        .and_then(|(_, data)| data.get("usage").cloned())
        .expect("the message terminal carries no usage");
    let output_tokens = usage["output_tokens"]
        .as_u64()
        .expect("output_tokens is not a number");
    assert!(
        output_tokens >= 20,
        "the estimate ignored the upstream output: {usage} ({sse})"
    );
}

#[tokio::test]
async fn anthropic_passthrough_delivers_flushed_text_before_the_block_stop() {
    // Neither frame parses as an OpenAI chunk, so both take the passthrough
    // path: the flushed text must still arrive as a delta before the stop.
    let body = anthropic_sse(&[
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "hello <thi"}
        }),
        json!({"type": "content_block_stop", "index": 0}),
    ]);
    let sse = run_stream(thinktag_chain(), body).await;

    assert_eq!(
        anthropic_text_deltas(&sse),
        vec!["hello ", "<thi"],
        "the flushed text was not delivered: {sse}"
    );
    let events = anthropic_events(&sse);
    let stop_position = events
        .iter()
        .position(|(event, _)| event == "content_block_stop")
        .expect("the stop frame was not forwarded");
    let flushed_position = events
        .iter()
        .position(|(_, data)| data["delta"]["text"] == "<thi")
        .expect("the flushed delta is missing");
    assert!(
        flushed_position < stop_position,
        "the flushed text arrived after the block was closed: {sse}"
    );
    assert!(
        !sse.contains("_ccr_flushed"),
        "the private flush key leaked to the client: {sse}"
    );
}

#[tokio::test]
async fn anthropic_passthrough_message_stop_closes_the_flushed_blocks() {
    // The message ends before the block is closed: the held-back text of the
    // block is delivered and the block is closed before `message_stop`.
    let body = anthropic_sse(&[
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "hello <thi"}
        }),
        json!({"type": "message_stop"}),
    ]);
    let sse = run_stream(thinktag_chain(), body).await;

    assert_eq!(
        anthropic_text_deltas(&sse),
        vec!["hello ", "<thi"],
        "the held-back text was lost at message_stop: {sse}"
    );
    let events = anthropic_events(&sse);
    let stop_position = events
        .iter()
        .position(|(event, _)| event == "content_block_stop")
        .expect("the flushed block was not closed");
    let message_stop_position = events
        .iter()
        .rposition(|(event, _)| event == "message_stop")
        .expect("the message terminal is missing");
    assert!(
        stop_position < message_stop_position,
        "the block was closed after the message terminal: {sse}"
    );
    assert_eq!(events[stop_position].1["index"], 0);
}

#[tokio::test]
async fn anthropic_passthrough_keeps_a_raw_stop_frame_unchanged() {
    // With no transformer the passthrough frame is upstream payload: its
    // `text` extension must not become a synthetic text delta.
    let body = anthropic_sse(&[json!({
        "type": "content_block_stop",
        "index": 0,
        "text": "upstream extension"
    })]);
    let sse = run_stream(TransformerChain::new(), body).await;

    assert!(
        anthropic_text_deltas(&sse).is_empty(),
        "a raw frame emitted a synthetic delta: {sse}"
    );
    assert!(
        sse.contains(r#""text":"upstream extension""#),
        "the raw payload was not preserved: {sse}"
    );
}

#[tokio::test]
async fn done_flushes_pending_text_for_nonzero_upstream_choice_index() {
    let body = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({
            "id": "chatcmpl-choice1",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "test-model",
            "choices": [{"index": 1, "delta": {"role": "assistant", "content": "answer <thi"}}]
        }),
        json!({
            "id": "chatcmpl-choice1",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "test-model",
            "choices": [],
            "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
        })
    );
    let sse = run_stream(thinktag_chain(), body).await;

    assert_eq!(
        anthropic_text_deltas(&sse),
        vec!["answer ", "<thi"],
        "choice 1 carry was lost across usage chunk and [DONE]: {sse}"
    );
}

#[tokio::test]
async fn eof_without_done_flushes_pending_visible_text() {
    let body = format!("data: {}\n\n", chunk(json!({"content": "answer <thi"})));
    let sse = run_stream(thinktag_chain(), body).await;

    assert_eq!(
        anthropic_text_deltas(&sse),
        vec!["answer ", "<thi"],
        "held-back text was lost on EOF without [DONE]: {sse}"
    );
}
