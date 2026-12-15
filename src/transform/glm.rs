// SPDX-License-Identifier: AGPL-3.0-or-later
//! GLM (Z.AI) transformer for modern Z.AI API.
//!
//! Handles Z.AI-specific request/response transformations:
//! - Request: inject `reasoning_effort` parameter for GLM-5.2+ models
//! - Request: strip Anthropic-specific passthrough fields
//! - Response: extract legacy `` tags for backward compatibility
//! - Response: preserve modern `reasoning_content` field
//!
//! Modern Z.AI models (GLM-5.2+) return `reasoning_content` directly in
//! OpenAI-compatible format. Older models may use `` tags which
//! are extracted and normalized to `reasoning_content`.
//!
//! GLM-5.2 supports `reasoning_effort` values: "low", "medium", "high"

use crate::transformer::{LruStateMap, Transformer};
use anyhow::Result;
use regex::Regex;
use serde_json::Value;
use std::sync::{Arc, LazyLock, Mutex};
use tracing::trace;

const THINK_START_TAG: &str = "<think>";
const THINK_END_TAG: &str = "</think>";

static THINK_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<think>(.*?)</think>").unwrap());

/// Models that support the `reasoning_effort` parameter
const REASONING_EFFORT_MODELS: &[&str] = &["glm-5.2", "glm-5.1", "glm-5-turbo"];

/// Upper bound on streams whose `<think>` parse position is tracked at once.
const MAX_TRACKED_STREAMS: usize = 1024;

/// Check if a model supports reasoning_effort parameter
fn supports_reasoning_effort(model: &str) -> bool {
    REASONING_EFFORT_MODELS
        .iter()
        .any(|m| model.eq_ignore_ascii_case(m) || model.starts_with(&format!("{m}-")))
}

#[derive(Debug, Default, Clone)]
struct StreamState {
    in_think: bool,
    pending: String,
}

/// Namespace of the stream a chunk belongs to.
///
/// The variants are distinct, so a chunk without a usable `id` never shares
/// the state of a chunk whose `id` is literally "@unkeyed".
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum StreamId {
    /// A per-stream instance: every chunk of the instance is one stream.
    Constant,
    /// A shared instance: the chunk carries no usable `id`.
    Missing,
    /// A shared instance: the chunk carries an `id`.
    Named(String),
}

/// Key of the `<think>` parse position of one choice of one stream.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StreamKey {
    stream: StreamId,
    index: u64,
}

/// `<think>` parse position per stream and choice. The least recently used
/// entry is evicted when a frame is committed, so a shared instance cannot
/// grow forever and an active stream keeps its parse position.
#[derive(Debug, Clone)]
struct StreamStates {
    map: LruStateMap<StreamKey, StreamState>,
}

impl StreamStates {
    fn new() -> Self {
        Self {
            map: LruStateMap::new(MAX_TRACKED_STREAMS),
        }
    }

    fn entry(&mut self, key: &StreamKey) -> &mut StreamState {
        self.map.entry(key)
    }
}

/// Snapshot of the `<think>` parse position.
#[derive(Debug)]
struct GlmSnapshot {
    /// State of every stream the frame touched.
    entries: Vec<(StreamKey, Option<StreamState>)>,
    /// Monotonic recency sequence of every stream the frame touched.
    order: Vec<(StreamKey, Option<u64>)>,
}

#[derive(Debug)]
pub struct GlmTransformer {
    stream_states: Arc<Mutex<StreamStates>>,
    /// Whether the per-stream state is keyed by the response `id`.
    ///
    /// A shared instance keys its state by `id`, so concurrent streams stay
    /// isolated. A per-stream instance (see
    /// [`Transformer::fresh_for_stream`]) owns exactly one stream, so it uses
    /// a constant key: an upstream proxy that varies or omits the `id`
    /// across the chunks of one stream would otherwise reset the parse
    /// position and lose the held-back text.
    keyed_by_id: bool,
}

impl Default for GlmTransformer {
    fn default() -> Self {
        Self {
            stream_states: Arc::new(Mutex::new(StreamStates::new())),
            keyed_by_id: true,
        }
    }
}

impl Clone for GlmTransformer {
    /// A clone never shares parse position with its source.
    fn clone(&self) -> Self {
        Self {
            stream_states: Arc::new(Mutex::new(StreamStates::new())),
            keyed_by_id: self.keyed_by_id,
        }
    }
}

impl GlmTransformer {
    fn extract_thinking(content: &str) -> (String, Option<String>) {
        super::split_thinking(content, &THINK_REGEX)
    }

    fn trailing_partial_len(text: &str, token: &str) -> usize {
        let max_len = token.len().saturating_sub(1).min(text.len());
        for len in (1..=max_len).rev() {
            let Some(suffix) = text.get(text.len() - len..) else {
                continue;
            };
            if token.starts_with(suffix) {
                return len;
            }
        }
        0
    }

    fn extract_thinking_streaming(
        state: &mut StreamState,
        chunk: &str,
    ) -> (String, Option<String>) {
        let mut input = std::mem::take(&mut state.pending);
        input.push_str(chunk);

        let mut clean = String::new();
        let mut reasoning = String::new();
        let mut cursor = 0;

        while cursor < input.len() {
            if state.in_think {
                if let Some(rel_end) = input[cursor..].find(THINK_END_TAG) {
                    let end = cursor + rel_end;
                    reasoning.push_str(&input[cursor..end]);
                    cursor = end + THINK_END_TAG.len();
                    state.in_think = false;
                } else {
                    let tail = &input[cursor..];
                    let keep = Self::trailing_partial_len(tail, THINK_END_TAG);
                    let emit_until = tail.len().saturating_sub(keep);
                    reasoning.push_str(&tail[..emit_until]);
                    if keep > 0 {
                        state.pending.push_str(&tail[emit_until..]);
                    }
                    break;
                }
            } else if let Some(rel_start) = input[cursor..].find(THINK_START_TAG) {
                let start = cursor + rel_start;
                clean.push_str(&input[cursor..start]);
                cursor = start + THINK_START_TAG.len();
                state.in_think = true;
            } else {
                let tail = &input[cursor..];
                let keep = Self::trailing_partial_len(tail, THINK_START_TAG);
                let emit_until = tail.len().saturating_sub(keep);
                clean.push_str(&tail[..emit_until]);
                if keep > 0 {
                    state.pending.push_str(&tail[emit_until..]);
                }
                break;
            }
        }

        let reasoning_opt = if reasoning.is_empty() {
            None
        } else {
            Some(reasoning)
        };
        (clean, reasoning_opt)
    }

    /// Namespace of the stream a frame belongs to.
    ///
    /// A shared instance keys by the response `id`, so concurrent streams
    /// stay isolated, and a missing `id` stays distinct from an explicit one.
    /// A per-stream instance uses a constant namespace, so a proxy that
    /// varies or omits the `id` between chunks of one stream keeps the same
    /// parse position.
    fn stream_id(&self, frame: &Value) -> StreamId {
        if !self.keyed_by_id {
            return StreamId::Constant;
        }
        frame
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(|id| StreamId::Named(id.to_string()))
            .unwrap_or(StreamId::Missing)
    }

    /// Keys of the streams a frame touches.
    ///
    /// Only these keys are snapshotted for a frame, so a rollback never
    /// clones or replaces the state of unrelated streams.
    fn frame_keys(&self, frame: &Value) -> Vec<StreamKey> {
        let stream = self.stream_id(frame);
        let Some(choices) = frame.get("choices").and_then(Value::as_array) else {
            return vec![StreamKey { stream, index: 0 }];
        };
        choices
            .iter()
            .enumerate()
            .map(|(position, choice)| {
                let index = choice
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(position as u64);
                StreamKey {
                    stream: stream.clone(),
                    index,
                }
            })
            .collect()
    }

    /// Take any carried partial-tag text for `stream_key` when not inside a
    /// thinking block, clearing the pending buffer in all cases.
    fn take_streaming_carry(&self, stream_key: &StreamKey) -> Option<String> {
        let mut states = self
            .stream_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        states.map.get_mut(stream_key).and_then(|state| {
            let pending = std::mem::take(&mut state.pending);
            if state.in_think || pending.is_empty() {
                None
            } else {
                Some(pending)
            }
        })
    }

    fn process_parent(&self, parent: &mut Value, is_streaming_delta: bool, stream_key: &StreamKey) {
        let Some(obj) = parent.as_object_mut() else {
            return;
        };

        // Modern GLM-5.2+ API returns native reasoning_content field.
        // Preserve both content and reasoning_content as-is, but resolve any
        // earlier carry before returning so buffered text precedes this delta.
        if obj.contains_key("reasoning_content") {
            if is_streaming_delta {
                if let Some(pending) = self.take_streaming_carry(stream_key) {
                    prepend_delta_object_content(obj, &pending);
                }
            }
            trace!("Modern GLM API detected - preserving content and reasoning_content");
            return;
        }

        let Some(content_val) = obj.get("content").cloned() else {
            return;
        };

        let (new_content, reasoning) = match content_val {
            Value::String(s) => {
                let (clean_text, reasoning_opt) = if is_streaming_delta {
                    let mut states = self
                        .stream_states
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    Self::extract_thinking_streaming(states.entry(stream_key), &s)
                } else {
                    Self::extract_thinking(&s)
                };
                (Some(Value::String(clean_text)), reasoning_opt)
            }
            Value::Array(blocks) => {
                let mut all_reasoning = Vec::new();
                let mut new_blocks: Vec<Value> = blocks
                    .into_iter()
                    .map(|mut block| {
                        let Some(text_str) = block.get("text").and_then(Value::as_str) else {
                            return block;
                        };
                        let (clean_text, reasoning_opt) = Self::extract_thinking(text_str);
                        if let Some(r) = reasoning_opt {
                            all_reasoning.push(r);
                        }
                        if let Some(block_obj) = block.as_object_mut() {
                            block_obj.insert("text".to_string(), Value::String(clean_text));
                        }
                        block
                    })
                    .collect();

                if is_streaming_delta {
                    if let Some(carry) = self.take_streaming_carry(stream_key) {
                        prepend_array_content(&mut new_blocks, &carry);
                    }
                }

                let reasoning_opt = if all_reasoning.is_empty() {
                    None
                } else {
                    Some(all_reasoning.join("\n"))
                };
                (Some(Value::Array(new_blocks)), reasoning_opt)
            }
            _ => (None, None),
        };

        if let Some(content) = new_content {
            obj.insert("content".to_string(), content);
        }
        if let Some(extracted) = reasoning {
            let merged_reasoning = match obj.get("reasoning_content").and_then(Value::as_str) {
                Some(existing) if !existing.is_empty() => format!("{existing}\n{extracted}"),
                _ => extracted,
            };
            obj.insert(
                "reasoning_content".to_string(),
                Value::String(merged_reasoning),
            );
        }
    }
}

impl Transformer for GlmTransformer {
    fn name(&self) -> &str {
        "glm"
    }

    fn fresh_for_stream(&self) -> Option<Arc<dyn Transformer>> {
        Some(Arc::new(Self {
            stream_states: Arc::new(Mutex::new(StreamStates::new())),
            keyed_by_id: false,
        }))
    }

    fn snapshot_state(&self, frame: &Value) -> Option<Box<dyn std::any::Any + Send>> {
        let keys = self.frame_keys(frame);
        let mut states = self
            .stream_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        states.map.begin_tracked();
        Some(Box::new(GlmSnapshot {
            entries: states.map.snapshot_entries(&keys),
            order: states.map.snapshot_order(&keys),
        }))
    }

    fn restore_state(&self, snapshot: Box<dyn std::any::Any + Send>) {
        let Ok(snapshot) = snapshot.downcast::<GlmSnapshot>() else {
            return;
        };
        let mut guard = self
            .stream_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .map
            .restore(snapshot.entries.clone(), snapshot.order.clone());
        guard.map.end_tracked(false);
    }

    fn commit_state(&self, _snapshot: Box<dyn std::any::Any + Send>) {
        // The eviction of the least recently used stream is deferred to the
        // commit of the frame: a rolled-back frame must not remove the state
        // of another stream.
        let mut guard = self
            .stream_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.map.end_tracked(true);
    }

    fn transform_request(&self, mut request: Value) -> Result<Value> {
        let model = if let Some(obj) = request.as_object_mut() {
            let model = obj
                .get("model")
                .and_then(|m| m.as_str())
                .unwrap_or("")
                .to_string();

            // Inject reasoning_effort for supported models if not already set
            if supports_reasoning_effort(&model) && !obj.contains_key("reasoning_effort") {
                // Default to "medium" effort for balanced performance
                obj.insert(
                    "reasoning_effort".to_string(),
                    Value::String("medium".to_string()),
                );
                trace!("Injected reasoning_effort=medium for model {}", model);
            }

            obj.remove("metadata");
            obj.remove("anthropic-beta");
            obj.remove("anthropic-version");
            obj.remove("anthropic_version");
            model
        } else {
            return Ok(request);
        };

        // Prior assistant reasoning stays in Anthropic-style `thinking`
        // blocks here. The OpenAI translation layer converts them to
        // `reasoning_content` (and signed `reasoning_blocks`) once, so the
        // Anthropic-protocol path keeps the provider-native shape.

        trace!("GLM request transformed for model {}", model);
        Ok(request)
    }

    fn transform_response(&self, mut response: Value) -> Result<Value> {
        trace!(response = ?response, "Starting GLM transform");

        // Chunks of one stream share a stream namespace and a choice index;
        // a shared instance keys by the response `id`, a per-stream instance
        // uses one constant namespace.
        let stream = self.stream_id(&response);
        if let Some(choices) = response.get_mut("choices").and_then(|c| c.as_array_mut()) {
            for (position, choice) in choices.iter_mut().enumerate() {
                // The choice index identifies the stream of that choice; the
                // array position is only the fallback for a chunk that
                // carries no index.
                let index = choice
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(position as u64);
                let stream_key = StreamKey {
                    stream: stream.clone(),
                    index,
                };
                if let Some(message) = choice.get_mut("message") {
                    self.process_parent(message, false, &stream_key);
                }
                if let Some(delta) = choice.get_mut("delta") {
                    self.process_parent(delta, true, &stream_key);
                }
                // A finished stream releases its slot, so an unterminated
                // `<think>` cannot leak into a later response with this id.
                if choice
                    .get("finish_reason")
                    .is_some_and(|reason| !reason.is_null())
                {
                    let flushed = {
                        let mut states = self
                            .stream_states
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        // The held-back text is taken before the slot is
                        // removed, so a terminal delta without content does
                        // not lose the tail of the stream.
                        let pending = states.map.get_mut(&stream_key).map(|state| {
                            let pending = std::mem::take(&mut state.pending);
                            (pending, state.in_think)
                        });
                        states.map.remove(&stream_key);
                        pending
                    };
                    // Text held inside a thinking block stays dropped.
                    if let Some((text, false)) = flushed {
                        if !text.is_empty() {
                            append_delta_content(choice, &text);
                        }
                    }
                }
            }
        } else {
            let stream_key = StreamKey { stream, index: 0 };
            self.process_parent(&mut response, false, &stream_key);
        }

        {
            let mut states = self
                .stream_states
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            states.map.evict_if_untracked();
        }

        trace!(response = ?response, "Finished GLM transform");
        Ok(response)
    }
}

/// Prepend carried text before the first text element of a `content` array.
fn prepend_array_content(blocks: &mut Vec<Value>, prefix: &str) {
    if let Some(first_block) = blocks
        .iter_mut()
        .find(|block| block.get("text").and_then(Value::as_str).is_some())
    {
        if let Some(existing) = first_block
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            if let Some(obj) = first_block.as_object_mut() {
                obj.insert(
                    "text".to_string(),
                    Value::String(format!("{prefix}{existing}")),
                );
            }
        }
    } else {
        blocks.insert(0, serde_json::json!({"type": "text", "text": prefix}));
    }
}

/// Prepend carried text before existing content on a delta object that
/// bypassed streaming tag parsing (e.g. a delta carrying `reasoning_content`).
fn prepend_delta_object_content(delta: &mut serde_json::Map<String, Value>, prefix: &str) {
    match delta.get_mut("content") {
        Some(Value::String(existing)) => {
            let mut merged = String::with_capacity(prefix.len() + existing.len());
            merged.push_str(prefix);
            merged.push_str(existing);
            *existing = merged;
        }
        Some(Value::Array(blocks)) => {
            prepend_array_content(blocks, prefix);
        }
        _ => {
            delta.insert("content".to_string(), Value::String(prefix.to_string()));
        }
    }
}

/// Append flushed text to the `delta.content` of one OpenAI choice.
///
/// Preserves array content when present and creates the field when absent or null.
fn append_delta_content(choice: &mut Value, text: &str) {
    let Some(obj) = choice.as_object_mut() else {
        return;
    };
    match obj.get_mut("delta").and_then(Value::as_object_mut) {
        Some(delta) => match delta.get_mut("content") {
            Some(Value::String(existing)) => {
                existing.push_str(text);
            }
            Some(Value::Array(blocks)) => {
                if let Some(last_block) = blocks
                    .iter_mut()
                    .rev()
                    .find(|block| block.get("text").and_then(Value::as_str).is_some())
                {
                    if let Some(existing) = last_block
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                    {
                        if let Some(block_obj) = last_block.as_object_mut() {
                            block_obj.insert(
                                "text".to_string(),
                                Value::String(format!("{existing}{text}")),
                            );
                        }
                    }
                } else {
                    blocks.push(serde_json::json!({"type": "text", "text": text}));
                }
            }
            _ => {
                delta.insert("content".to_string(), Value::String(text.to_string()));
            }
        },
        None => {
            obj.insert("delta".to_string(), serde_json::json!({"content": text}));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn glm53_uses_provider_default_max_effort() {
        let transformer = GlmTransformer::default();
        let request = json!({
            "model": "glm-5.3",
            "messages": [{"role": "user", "content": "Hello"}]
        });

        let transformed = transformer.transform_request(request).unwrap();
        assert!(transformed.get("reasoning_effort").is_none());
    }

    #[test]
    fn assistant_thinking_stays_in_anthropic_shape() {
        let transformer = GlmTransformer::default();
        let request = json!({
            "model": "glm-5.2",
            "messages": [{
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "Select the tool."},
                    {"type": "tool_use", "id": "call", "name": "get_weather", "input": {}}
                ]
            }]
        });

        // The OpenAI translation layer converts thinking blocks once, so the
        // Anthropic-shaped request keeps them intact until then.
        let transformed = transformer.transform_request(request).unwrap();
        let message = &transformed["messages"][0];
        assert!(message.get("reasoning_content").is_none());
        let blocks = message["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["thinking"], "Select the tool.");
        assert_eq!(blocks[1]["type"], "tool_use");
    }

    #[test]
    fn extracts_single_think_block() {
        let transformer = GlmTransformer::default();
        let response = json!({
            "content": "Here is the answer. <think>I am thinking.</think>"
        });

        let transformed = transformer.transform_response(response).unwrap();
        assert_eq!(transformed["content"], "Here is the answer.");
        assert_eq!(transformed["reasoning_content"], "I am thinking.");
    }

    #[test]
    fn extracts_multiple_think_blocks() {
        let transformer = GlmTransformer::default();
        let response = json!({
            "content": "Answer. <think>Step 1.</think> More answer. <think>Step 2.</think>"
        });

        let transformed = transformer.transform_response(response).unwrap();
        assert_eq!(transformed["content"], "Answer.  More answer.");
        assert_eq!(transformed["reasoning_content"], "Step 1.\nStep 2.");
    }

    #[test]
    fn passthrough_when_no_think_tags() {
        let transformer = GlmTransformer::default();
        let response = json!({
            "content": "Just a plain response."
        });
        let original_response = response.clone();

        let transformed = transformer.transform_response(response).unwrap();
        assert_eq!(transformed["content"], original_response["content"]);
        assert!(transformed.get("reasoning_content").is_none());
    }

    #[test]
    fn handles_anthropic_style_content_array() {
        let transformer = GlmTransformer::default();
        let response = json!({
            "content": [
                {
                    "type": "text",
                    "text": "Here is the answer. <think>I am thinking.</think>"
                }
            ]
        });

        let transformed = transformer.transform_response(response).unwrap();
        assert_eq!(transformed["content"][0]["text"], "Here is the answer.");
        assert_eq!(transformed["reasoning_content"], "I am thinking.");
    }

    #[test]
    fn handles_streaming_delta() {
        let transformer = GlmTransformer::default();
        let response = json!({
            "choices": [
                {
                    "delta": {
                        "content": " and more...<think>...and more thinking</think>"
                    }
                }
            ]
        });

        let transformed = transformer.transform_response(response).unwrap();
        let delta = &transformed["choices"][0]["delta"];
        assert_eq!(delta["content"], " and more...");
        assert_eq!(delta["reasoning_content"], "...and more thinking");
    }

    #[test]
    fn handles_multiline_think_block() {
        let transformer = GlmTransformer::default();
        let content = "The answer is 42.\n<think>First, I need to understand the question.
It is the a-team question of life, the universe, and everything.
Then, I recall the answer from my knowledge base.</think>";
        let response = json!({ "content": content });

        let transformed = transformer.transform_response(response).unwrap();
        assert_eq!(transformed["content"], "The answer is 42.");
        assert_eq!(
            transformed["reasoning_content"],
            "First, I need to understand the question.\nIt is the a-team question of life, the universe, and everything.\nThen, I recall the answer from my knowledge base."
        );
    }

    #[test]
    fn streaming_accumulates_partial_tags_across_chunks() {
        let transformer = GlmTransformer::default();

        let chunk_1 = json!({
            "choices": [{
                "delta": {
                    "content": "Before <thi"
                }
            }]
        });
        let transformed_1 = transformer.transform_response(chunk_1).unwrap();
        let delta_1 = &transformed_1["choices"][0]["delta"];
        assert_eq!(delta_1["content"], "Before ");
        assert!(delta_1.get("reasoning_content").is_none());

        let chunk_2 = json!({
            "choices": [{
                "delta": {
                    "content": "nk>reason"
                }
            }]
        });
        let transformed_2 = transformer.transform_response(chunk_2).unwrap();
        let delta_2 = &transformed_2["choices"][0]["delta"];
        assert_eq!(delta_2["content"], "");
        assert_eq!(delta_2["reasoning_content"], "reason");

        let chunk_3 = json!({
            "choices": [{
                "delta": {
                    "content": "ing</think> after"
                }
            }]
        });
        let transformed_3 = transformer.transform_response(chunk_3).unwrap();
        let delta_3 = &transformed_3["choices"][0]["delta"];
        assert_eq!(delta_3["content"], " after");
        assert_eq!(delta_3["reasoning_content"], "ing");
    }

    #[test]
    fn preserves_modern_glm_native_reasoning_content() {
        let transformer = GlmTransformer::default();
        // Modern GLM-5.2 returns native reasoning_content without think tags
        let response = json!({
            "choices": [{
                "message": {
                    "content": "2 + 2 = 4",
                    "reasoning_content": "First, I need to understand the question.\nThen, I calculate the result.",
                    "role": "assistant"
                }
            }]
        });

        let transformed = transformer.transform_response(response).unwrap();
        let message = &transformed["choices"][0]["message"];
        // Both fields should be preserved as-is
        assert_eq!(message["content"], "2 + 2 = 4");
        assert_eq!(
            message["reasoning_content"],
            "First, I need to understand the question.\nThen, I calculate the result."
        );
    }

    #[test]
    fn preserves_modern_glm_with_only_reasoning_content() {
        let transformer = GlmTransformer::default();
        // Edge case: response with reasoning_content but empty content
        let response = json!({
            "choices": [{
                "message": {
                    "content": "",
                    "reasoning_content": "This is the reasoning.",
                    "role": "assistant"
                }
            }]
        });

        let transformed = transformer.transform_response(response).unwrap();
        let message = &transformed["choices"][0]["message"];
        assert_eq!(message["content"], "");
        assert_eq!(message["reasoning_content"], "This is the reasoning.");
    }

    #[test]
    fn interleaved_stream_ids_keep_think_state_separate() {
        let transformer = GlmTransformer::default();

        let secret = json!({
            "id": "stream-1",
            "choices": [{"delta": {"content": "<think>secret"}}]
        });
        let transformed_secret = transformer.transform_response(secret).unwrap();
        let secret_delta = &transformed_secret["choices"][0]["delta"];
        assert_eq!(secret_delta["reasoning_content"], "secret");
        assert_eq!(secret_delta["content"], "");

        let hello = json!({
            "id": "stream-2",
            "choices": [{"delta": {"content": "hello"}}]
        });
        let transformed_hello = transformer.transform_response(hello).unwrap();
        let hello_delta = &transformed_hello["choices"][0]["delta"];
        assert_eq!(hello_delta["content"], "hello");
        assert!(hello_delta.get("reasoning_content").is_none());
    }

    #[test]
    fn finished_stream_inside_think_does_not_poison_next_stream() {
        let transformer = GlmTransformer::default();

        let truncated = json!({
            "id": "stream-1",
            "choices": [{
                "delta": {"content": "<think>secret"},
                "finish_reason": "stop"
            }]
        });
        transformer.transform_response(truncated).unwrap();

        let next = json!({
            "id": "stream-1",
            "choices": [{"delta": {"content": "hello"}}]
        });
        let transformed = transformer.transform_response(next).unwrap();
        let delta = &transformed["choices"][0]["delta"];
        assert_eq!(delta["content"], "hello");
        assert!(delta.get("reasoning_content").is_none());
    }

    #[test]
    fn responses_without_a_usable_id_use_the_unkeyed_slot() {
        let transformer = GlmTransformer::default();

        // A missing id uses the unkeyed slot.
        let missing = transformer
            .transform_response(json!({
                "choices": [{"index": 0, "delta": {"content": "<think>secret"}}]
            }))
            .unwrap();
        assert_eq!(missing["choices"][0]["delta"]["content"], "");
        assert_eq!(
            missing["choices"][0]["delta"]["reasoning_content"],
            "secret"
        );

        // A non-string id uses the same slot and is handled cleanly.
        let numeric = transformer
            .transform_response(json!({
                "id": 42,
                "choices": [{"index": 0, "delta": {"content": "still secret"}}]
            }))
            .unwrap();
        assert_eq!(numeric["choices"][0]["delta"]["content"], "");
        assert_eq!(
            numeric["choices"][0]["delta"]["reasoning_content"],
            "still secret"
        );

        // A keyed stream keeps its own slot.
        let keyed = transformer
            .transform_response(json!({
                "id": "stream-1",
                "choices": [{"index": 0, "delta": {"content": "hello"}}]
            }))
            .unwrap();
        assert_eq!(keyed["choices"][0]["delta"]["content"], "hello");
        assert!(keyed["choices"][0]["delta"]
            .get("reasoning_content")
            .is_none());
    }

    #[test]
    fn the_choice_index_is_part_of_the_stream_key() {
        let transformer = GlmTransformer::default();

        let transformed = transformer
            .transform_response(json!({
                "id": "stream-1",
                "choices": [
                    {"index": 0, "delta": {"content": "<think>secret"}},
                    {"index": 1, "delta": {"content": "hello"}}
                ]
            }))
            .unwrap();

        assert_eq!(transformed["choices"][0]["delta"]["content"], "");
        assert_eq!(
            transformed["choices"][0]["delta"]["reasoning_content"],
            "secret"
        );
        assert_eq!(transformed["choices"][1]["delta"]["content"], "hello");
        assert!(transformed["choices"][1]["delta"]
            .get("reasoning_content")
            .is_none());
    }

    #[test]
    fn eviction_refreshes_the_order_on_access() {
        let mut states = StreamStates::new();
        for index in 0..MAX_TRACKED_STREAMS {
            let key = StreamKey {
                stream: StreamId::Named(format!("stream-{index}")),
                index: 0,
            };
            states.entry(&key);
        }

        // Accessing the oldest entry makes it the most recently used one.
        let accessed = StreamKey {
            stream: StreamId::Named("stream-0".to_string()),
            index: 0,
        };
        states.entry(&accessed);
        // One more entry exceeds the bound.
        let new_key = StreamKey {
            stream: StreamId::Named("stream-new".to_string()),
            index: 0,
        };
        states.entry(&new_key);

        // The eviction happens when the frame is committed, so a
        // rolled-back frame cannot remove the state of another stream.
        assert!(tracked(&states, &new_key));
        states.map.evict_over_capacity();

        let evicted = StreamKey {
            stream: StreamId::Named("stream-1".to_string()),
            index: 0,
        };
        assert!(tracked(&states, &accessed));
        assert!(!tracked(&states, &evicted));
        assert!(tracked(&states, &new_key));
    }

    /// Whether the state map tracks a stream key.
    fn tracked(states: &StreamStates, key: &StreamKey) -> bool {
        states.map.keys().any(|tracked| tracked == key)
    }

    #[test]
    fn a_missing_id_is_not_the_explicit_unkeyed_slot() {
        let transformer = GlmTransformer::default();

        // The first stream has no usable id and opens a thinking block.
        transformer
            .transform_response(json!({
                "choices": [{"index": 0, "delta": {"content": "<think>secret"}}]
            }))
            .unwrap();

        // A second stream with the literal id "@unkeyed" keeps its own
        // state, so its ordinary text is not classified as reasoning.
        let transformed = transformer
            .transform_response(json!({
                "id": "@unkeyed",
                "choices": [{"index": 0, "delta": {"content": "hello"}}]
            }))
            .unwrap();
        assert_eq!(transformed["choices"][0]["delta"]["content"], "hello");
        assert!(transformed["choices"][0]["delta"]
            .get("reasoning_content")
            .is_none());
    }

    #[test]
    fn a_finished_stream_flushes_the_held_back_text() {
        let transformer = GlmTransformer::default();

        transformer
            .transform_response(json!({
                "id": "stream-1",
                "choices": [{"index": 0, "delta": {"content": "answer <thi"}}]
            }))
            .unwrap();

        // The terminal delta carries no content: the held-back text is
        // appended to it before the slot is removed.
        let terminal = transformer
            .transform_response(json!({
                "id": "stream-1",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
            }))
            .unwrap();
        assert_eq!(terminal["choices"][0]["delta"]["content"], "<thi");
        assert!(terminal["choices"][0]["delta"]
            .get("reasoning_content")
            .is_none());

        // The slot was removed, so a later stream with the same id starts
        // with an empty parse position.
        let later = transformer
            .transform_response(json!({
                "id": "stream-1",
                "choices": [{"index": 0, "delta": {"content": "fresh"}}]
            }))
            .unwrap();
        assert_eq!(later["choices"][0]["delta"]["content"], "fresh");
    }

    #[test]
    fn a_finished_stream_inside_a_think_block_drops_the_held_back_text() {
        let transformer = GlmTransformer::default();

        transformer
            .transform_response(json!({
                "id": "stream-1",
                "choices": [{"index": 0, "delta": {"content": "<think>hidden <thi"}}]
            }))
            .unwrap();

        let terminal = transformer
            .transform_response(json!({
                "id": "stream-1",
                "choices": [{"index": 0, "delta": {"content": null}, "finish_reason": "stop"}]
            }))
            .unwrap();
        let content = terminal["choices"][0]["delta"].get("content");
        assert!(
            content.is_none_or(|content| content.is_null()),
            "reasoning content leaked at the end of the stream: {terminal}"
        );
    }

    #[test]
    fn fresh_for_stream_and_clone_start_empty() {
        let transformer = GlmTransformer::default();
        let in_think = json!({
            "id": "stream-1",
            "choices": [{"delta": {"content": "<think>secret"}}]
        });
        transformer.transform_response(in_think).unwrap();

        let fresh: Arc<dyn Transformer> = transformer.fresh_for_stream().expect("glm is stateful");
        let hello = json!({
            "id": "stream-1",
            "choices": [{"delta": {"content": "hello"}}]
        });
        let transformed = fresh.transform_response(hello).unwrap();
        let delta = &transformed["choices"][0]["delta"];
        assert_eq!(delta["content"], "hello");
        assert!(delta.get("reasoning_content").is_none());

        let cloned = transformer.clone();
        let transformed = cloned
            .transform_response(json!({
                "id": "stream-1",
                "choices": [{"delta": {"content": "hello"}}]
            }))
            .unwrap();
        assert_eq!(transformed["choices"][0]["delta"]["content"], "hello");
    }

    #[test]
    fn per_stream_instance_keeps_think_state_across_varying_ids() {
        let transformer = GlmTransformer::default();
        let fresh: Arc<dyn Transformer> = transformer.fresh_for_stream().expect("glm is stateful");

        // The upstream proxy varies the `id` between the chunks of one
        // stream: the per-stream instance must not reset its parse
        // position, so the thinking block stays open.
        let first = fresh
            .transform_response(json!({
                "id": "chunk-1",
                "choices": [{"index": 0, "delta": {"content": "<think>secret"}}]
            }))
            .unwrap();
        assert_eq!(first["choices"][0]["delta"]["content"], "");
        assert_eq!(first["choices"][0]["delta"]["reasoning_content"], "secret");

        let second = fresh
            .transform_response(json!({
                "id": "chunk-2",
                "choices": [{"index": 0, "delta": {"content": "still secret"}}]
            }))
            .unwrap();
        assert_eq!(
            second["choices"][0]["delta"]["content"], "",
            "the per-stream state was reset by a changed id"
        );
        assert_eq!(
            second["choices"][0]["delta"]["reasoning_content"],
            "still secret"
        );

        // A chunk without an `id` continues the same stream.
        let third = fresh
            .transform_response(json!({
                "choices": [{"index": 0, "delta": {"content": "more"}}]
            }))
            .unwrap();
        assert_eq!(third["choices"][0]["delta"]["content"], "");
        assert_eq!(third["choices"][0]["delta"]["reasoning_content"], "more");
    }

    #[test]
    fn shared_instance_still_isolates_streams_by_id() {
        let transformer = GlmTransformer::default();

        let secret = json!({
            "id": "stream-1",
            "choices": [{"index": 0, "delta": {"content": "<think>secret"}}]
        });
        transformer.transform_response(secret).unwrap();

        // Another stream with a different id keeps its own state.
        let hello = transformer
            .transform_response(json!({
                "id": "stream-2",
                "choices": [{"index": 0, "delta": {"content": "hello"}}]
            }))
            .unwrap();
        assert_eq!(hello["choices"][0]["delta"]["content"], "hello");
        assert!(hello["choices"][0]["delta"]
            .get("reasoning_content")
            .is_none());

        // The first stream is still inside its thinking block.
        let continued = transformer
            .transform_response(json!({
                "id": "stream-1",
                "choices": [{"index": 0, "delta": {"content": "more"}}]
            }))
            .unwrap();
        assert_eq!(continued["choices"][0]["delta"]["content"], "");
        assert_eq!(
            continued["choices"][0]["delta"]["reasoning_content"],
            "more"
        );
    }

    #[test]
    fn glm_keys_the_stream_state_by_the_choice_index() {
        let transformer = GlmTransformer::default();

        // The choices of the first frame are reordered: the choice with index
        // 0 is the second entry of the array.
        let first = transformer
            .transform_response(json!({
                "id": "stream-1",
                "choices": [
                    {"index": 1, "delta": {"content": "<think>hidden"}},
                    {"index": 0, "delta": {"content": "visible"}}
                ]
            }))
            .unwrap();
        assert_eq!(first["choices"][1]["delta"]["content"], "visible");
        assert!(first["choices"][1]["delta"]
            .get("reasoning_content")
            .is_none());

        // The next frame continues choice 0, which never entered a thinking
        // block.
        let second = transformer
            .transform_response(json!({
                "id": "stream-1",
                "choices": [{"index": 0, "delta": {"content": "tail"}}]
            }))
            .unwrap();
        assert_eq!(
            second["choices"][0]["delta"]["content"], "tail",
            "the choice index was ignored and the states of two choices were mixed"
        );
        assert!(second["choices"][0]["delta"]
            .get("reasoning_content")
            .is_none());
    }

    #[test]
    fn glm_snapshot_covers_only_the_touched_stream() {
        let transformer = GlmTransformer::default();

        // The first stream enters a thinking block.
        transformer
            .transform_response(json!({
                "id": "stream-1",
                "choices": [{"index": 0, "delta": {"content": "<think>hidden"}}]
            }))
            .unwrap();

        // A snapshot of another stream must not carry the state of the first
        // one.
        let snapshot = transformer
            .snapshot_state(&json!({
                "id": "stream-2",
                "choices": [{"index": 0, "delta": {"content": "other"}}]
            }))
            .expect("the transformer snapshots its state");
        transformer.restore_state(snapshot);

        // The state of the first stream survived the restore, so its text is
        // still treated as reasoning content.
        let observed = transformer
            .transform_response(json!({
                "id": "stream-1",
                "choices": [{"index": 0, "delta": {"content": "tail"}}]
            }))
            .unwrap();
        assert_eq!(
            observed["choices"][0]["delta"]["content"], "",
            "the state of an untouched stream was replaced by the snapshot"
        );
    }

    #[test]
    fn glm_preserves_order_of_carry_before_bypassed_delta() {
        let transformer = GlmTransformer::default();

        let first = transformer
            .transform_response(json!({
                "id": "stream-bypass",
                "choices": [{"index": 0, "delta": {"content": "answer <thi"}}]
            }))
            .unwrap();
        assert_eq!(first["choices"][0]["delta"]["content"], "answer ");

        let second = transformer
            .transform_response(json!({
                "id": "stream-bypass",
                "choices": [{
                    "index": 0,
                    "delta": {"content": "tail", "reasoning_content": null},
                    "finish_reason": "stop"
                }]
            }))
            .unwrap();
        assert_eq!(
            second["choices"][0]["delta"]["content"], "<thitail",
            "carried text must precede content from a delta that bypasses tag parsing"
        );
    }

    #[test]
    fn glm_direct_calls_enforce_max_tracked_streams_bound() {
        let transformer = GlmTransformer::default();
        for i in 0..=MAX_TRACKED_STREAMS {
            transformer
                .transform_response(json!({
                    "id": format!("stream-{i}"),
                    "choices": [{"index": 0, "delta": {"content": "<think>hidden"}}]
                }))
                .unwrap();
        }

        let count = transformer
            .stream_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map
            .keys()
            .count();
        assert_eq!(
            count, MAX_TRACKED_STREAMS,
            "direct transform_response calls must enforce the capacity limit"
        );
    }

    #[test]
    fn glm_preserves_order_of_carry_before_array_delta() {
        let transformer = GlmTransformer::default();

        let first = transformer
            .transform_response(json!({
                "id": "stream-array",
                "choices": [{"index": 0, "delta": {"content": "answer <thi"}}]
            }))
            .unwrap();
        assert_eq!(first["choices"][0]["delta"]["content"], "answer ");

        let second = transformer
            .transform_response(json!({
                "id": "stream-array",
                "choices": [{
                    "index": 0,
                    "delta": {"content": [{"type": "text", "text": "tail"}]},
                    "finish_reason": "stop"
                }]
            }))
            .unwrap();
        assert_eq!(
            second["choices"][0]["delta"]["content"],
            json!([{"type": "text", "text": "<thitail"}]),
            "carried text must precede array content rather than being appended after it"
        );
    }
}
