// SPDX-License-Identifier: AGPL-3.0-or-later
//! Built-in concrete transformer implementations.
//!
//! These transformers handle format conversions between various LLM API formats
//! (Anthropic ↔ OpenAI), token limits, reasoning tags, and tool metadata.

use super::uuid_nopanic;
use super::{FlushedTextBlock, FrameFlush, LruStateMap, Transformer};
use anyhow::Result;
use regex::Regex;
use serde_json::Value;
use std::sync::{Arc, Mutex};

/// Give every `tool_use` block that has no id one, so a provider that omits
/// ids still produces a well-formed Anthropic response.
pub(crate) fn ensure_tool_use_ids(response: &mut Value) {
    let Some(content_array) = response.get_mut("content").and_then(|c| c.as_array_mut()) else {
        return;
    };
    for block in content_array {
        let Some(block_obj) = block.as_object_mut() else {
            continue;
        };
        if block_obj.get("type") == Some(&Value::String("tool_use".to_string()))
            && !block_obj.contains_key("id")
        {
            block_obj.insert(
                "id".to_string(),
                Value::String(format!("toolu_{}", uuid_nopanic::timestamp_ms())),
            );
        }
    }
}

/// Anthropic to OpenAI transformer.
///
/// Converts Anthropic API format to OpenAI API format.
/// Handles:
/// - Message content blocks (array → string or keep array for multimodal)
/// - Tool definitions (input_schema → parameters)
/// - Tool choice (type conversion)
/// - Remove Anthropic-specific fields (metadata, stop_sequences)
#[derive(Debug, Clone)]
pub struct AnthropicToOpenaiTransformer;

impl Transformer for AnthropicToOpenaiTransformer {
    fn name(&self) -> &str {
        "anthropic-to-openai"
    }

    fn transform_request(&self, mut request: Value) -> Result<Value> {
        // Extract and handle the system field (Anthropic-specific)
        // Anthropic: system field at top level
        // OpenAI: system message prepended to messages array
        if let Some(request_obj) = request.as_object_mut() {
            if let Some(system) = request_obj.remove("system") {
                // Convert system prompt to string (Anthropic allows string or array of blocks)
                let system_content: String = if let Some(s) = system.as_str() {
                    s.to_string()
                } else if let Some(blocks) = system.as_array() {
                    // Handle array of content blocks
                    let text_blocks: Vec<&str> = blocks
                        .iter()
                        .filter_map(|block| block.get("text").and_then(|t| t.as_str()))
                        .collect();
                    text_blocks.join("\n\n")
                } else {
                    // Unknown format, convert to string
                    system.to_string()
                };

                // Prepend system message to messages array
                if let Some(messages) = request_obj.get_mut("messages") {
                    if let Some(messages_array) = messages.as_array_mut() {
                        let system_message = serde_json::json!({
                            "role": "system",
                            "content": system_content
                        });
                        messages_array.insert(0, system_message);
                    }
                } else {
                    // No messages array yet, create one with just the system message
                    let messages = serde_json::json!([{
                        "role": "system",
                        "content": system_content
                    }]);
                    request_obj.insert("messages".to_string(), messages);
                }
            }
        }

        // Transform messages from Anthropic content blocks to OpenAI format
        if let Some(messages) = request.get_mut("messages") {
            if let Some(messages_array) = messages.as_array_mut() {
                for message in messages_array {
                    if let Some(message_obj) = message.as_object_mut() {
                        if let Some(content) = message_obj.get_mut("content") {
                            // Anthropic: content can be a string or an array of content blocks
                            // OpenAI: content can be a string or an array (for multimodal)

                            // If content is a string, leave it as is (both formats support strings)
                            if content.is_string() {
                                continue;
                            }

                            // If content is an array, check if we need to convert it
                            if let Some(content_array) = content.as_array_mut() {
                                // Check if all blocks are text blocks with no special handling
                                let all_simple_text = content_array.iter().all(|block| {
                                    matches!(
                                        block.get("type").and_then(|t| t.as_str()),
                                        Some("text")
                                    )
                                });

                                if all_simple_text {
                                    // Convert single or multiple text blocks to a simple string
                                    let combined_text: String = content_array
                                        .iter()
                                        .filter_map(|block| {
                                            block.get("text").and_then(|t| t.as_str())
                                        })
                                        .collect::<Vec<&str>>()
                                        .join("\n\n");
                                    *content = Value::String(combined_text);
                                } else {
                                    // Mixed content (text + image, etc.) - convert to OpenAI format
                                    // Anthropic: {"type": "image", "source": {"type": "base64", ...}}
                                    // OpenAI: {"type": "image_url", "image_url": {"url": "..."}}
                                    for block in content_array.iter_mut() {
                                        if let Some(block_obj) = block.as_object_mut() {
                                            if block_obj.get("type")
                                                == Some(&Value::String("image".to_string()))
                                            {
                                                if let Some(source) = block_obj.get("source") {
                                                    let image_url =
                                                        if let Some(data) = source.get("data") {
                                                            // Base64 encoded data
                                                            let media_type = source
                                                                .get("media_type")
                                                                .and_then(|m| m.as_str())
                                                                .unwrap_or("image/jpeg");
                                                            format!(
                                                                "data:{};base64,{}",
                                                                media_type,
                                                                data.as_str().unwrap_or("")
                                                            )
                                                        } else {
                                                            // URL-based source
                                                            source
                                                                .get("url")
                                                                .and_then(|u| u.as_str())
                                                                .unwrap_or("")
                                                                .to_string()
                                                        };

                                                    *block = serde_json::json!({
                                                        "type": "image_url",
                                                        "image_url": {"url": image_url}
                                                    });
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Transform tools from Anthropic to OpenAI format
        if let Some(tools) = request.get_mut("tools") {
            if let Some(tools_array) = tools.as_array_mut() {
                for tool in tools_array {
                    if let Some(tool_obj) = tool.as_object_mut() {
                        // Anthropic: {"name": "...", "description": "...", "input_schema": {...}}
                        // OpenAI: {"type": "function", "function": {"name": "...", "description": "...", "parameters": {...}}}

                        let name = tool_obj.get("name").cloned();
                        let description = tool_obj.get("description").cloned();
                        let input_schema = tool_obj.get("input_schema").cloned();

                        if let (Some(n), Some(d), Some(is)) = (name, description, input_schema) {
                            *tool = serde_json::json!({
                                "type": "function",
                                "function": {
                                    "name": n,
                                    "description": d,
                                    "parameters": is
                                }
                            });
                        }
                    }
                }
            }
        }

        // Transform tool_choice from Anthropic to OpenAI format
        if let Some(tool_choice) = request.get_mut("tool_choice") {
            let new_tool_choice = match tool_choice {
                // Anthropic: {"type": "tool", "name": "..."}
                // OpenAI: {"type": "function", "function": {"name": "..."}}
                Value::Object(map)
                    if map.get("type") == Some(&Value::String("tool".to_string())) =>
                {
                    map.get("name").cloned().map(|name| {
                        serde_json::json!({
                            "type": "function",
                            "function": {"name": name}
                        })
                    })
                }
                // Anthropic: "any" → OpenAI: "required"
                Value::String(s) if s == "any" => Some(Value::String("required".to_string())),
                // "auto" stays the same
                Value::String(s) if s == "auto" => None,
                // Already in OpenAI format, leave as is
                Value::Object(map)
                    if map.get("type") == Some(&Value::String("function".to_string())) =>
                {
                    None
                }
                _ => None,
            };

            if let Some(tc) = new_tool_choice {
                *tool_choice = tc;
            }
        }

        // max_tokens is required in Anthropic but optional in OpenAI - keep it as-is

        // Remove Anthropic-specific fields
        if let Some(request_obj) = request.as_object_mut() {
            // Remove metadata field (Anthropic-specific)
            request_obj.remove("metadata");

            // Convert stop_sequences to stop (if present)
            if let Some(stop_sequences) = request_obj.remove("stop_sequences") {
                // Anthropic: stop_sequences: ["string", ...]
                // OpenAI: stop: "string" or stop: ["string", ...]
                request_obj.insert("stop".to_string(), stop_sequences);
            }
        }

        Ok(request)
    }

    fn transform_response(&self, mut response: Value) -> Result<Value> {
        // Convert OpenAI tool calls back to Anthropic format
        if let Some(content) = response.get_mut("content") {
            if let Some(content_array) = content.as_array_mut() {
                for block in content_array {
                    if let Some(block_obj) = block.as_object_mut() {
                        // Ensure tool_use blocks have IDs
                        if block_obj.get("type") == Some(&Value::String("tool_use".to_string()))
                            && !block_obj.contains_key("id")
                        {
                            block_obj.insert(
                                "id".to_string(),
                                Value::String(format!("toolu_{}", uuid_nopanic::timestamp_ms())),
                            );
                        }
                    }
                }
            }
        }
        Ok(response)
    }
}

/// Tool use enhancement transformer.
///
/// Ensures tool calls are properly formatted and adds any missing metadata.
#[derive(Debug, Clone)]
pub struct ToolUseTransformer;

impl Transformer for ToolUseTransformer {
    fn name(&self) -> &str {
        "tooluse"
    }

    fn transform_request(&self, mut request: Value) -> Result<Value> {
        // Ensure tools are properly formatted for providers that need it
        if let Some(tools_array) = request.get_mut("tools").and_then(|t| t.as_array_mut()) {
            for tool in tools_array {
                if let Some(tool_obj) = tool.as_object_mut() {
                    // Ensure tool has required fields
                    if !tool_obj.contains_key("input_schema") {
                        tool_obj.insert(
                            "input_schema".to_string(),
                            Value::Object(serde_json::Map::new()),
                        );
                    }
                }
            }
        }
        Ok(request)
    }

    fn transform_response(&self, mut response: Value) -> Result<Value> {
        ensure_tool_use_ids(&mut response);
        Ok(response)
    }
}

/// Max tokens transformer.
///
/// Ensures requests respect max_tokens limits.
#[derive(Debug, Clone)]
pub struct MaxTokenTransformer {
    max_tokens: u32,
    only_if_missing: bool,
    override_if_higher: Option<bool>,
}

impl MaxTokenTransformer {
    /// Create a transformer with the legacy capping behavior: lower an
    /// existing value down to the configured limit, fill in a missing value.
    pub fn new(max_tokens: u32) -> Self {
        Self {
            max_tokens,
            only_if_missing: false,
            override_if_higher: None,
        }
    }

    /// Create an option-configured transformer.
    ///
    /// - `only_if_missing`: never touch an existing `max_tokens`.
    /// - `override_if_higher`: `Some(true)` replaces only lower values,
    ///   `Some(false)` always sets the configured value, and omission keeps
    ///   the legacy capping behavior.
    pub fn with_options(
        max_tokens: u32,
        only_if_missing: bool,
        override_if_higher: Option<bool>,
    ) -> Self {
        Self {
            max_tokens,
            only_if_missing,
            override_if_higher,
        }
    }

    /// Build from the config options object, defaulting to 65536 tokens.
    ///
    /// Returns an error message when a supplied option value is malformed,
    /// out of range, or when `only_if_missing` conflicts with
    /// `override_if_higher`.
    pub fn from_options(options: &serde_json::Value) -> Result<Self, String> {
        let parsed = MaxTokenOptions::from_options(options)?;
        Ok(Self::with_options(
            parsed.max_tokens,
            parsed.only_if_missing,
            parsed.override_if_higher,
        ))
    }
}

/// Validated options for the `maxtoken` transformer.
///
/// Parsing is strict: a present but malformed or out-of-range value is an
/// error instead of a silent fallback to the default limit, and mutually
/// exclusive options are rejected.
#[derive(Debug, Clone)]
pub struct MaxTokenOptions {
    /// The configured output token limit.
    pub max_tokens: u32,
    /// Never touch an existing `max_tokens`.
    pub only_if_missing: bool,
    /// `Some(true)` raises lower values only, `Some(false)` always sets the
    /// configured value, `None` keeps the legacy capping behavior.
    pub override_if_higher: Option<bool>,
}

impl MaxTokenOptions {
    /// Default output token limit when `max_tokens` is omitted.
    pub const DEFAULT_MAX_TOKENS: u32 = 65536;

    /// Parse and validate the `maxtoken` options object.
    pub fn from_options(options: &serde_json::Value) -> Result<Self, String> {
        let max_tokens = match options.get("max_tokens") {
            None => Self::DEFAULT_MAX_TOKENS,
            Some(raw) => {
                let value = raw.as_u64().ok_or_else(|| {
                    "maxtoken option 'max_tokens' must be a positive integer".to_string()
                })?;
                if value == 0 || value > u64::from(u32::MAX) {
                    return Err(format!(
                        "maxtoken option 'max_tokens' must be between 1 and {}",
                        u32::MAX
                    ));
                }
                value as u32
            }
        };

        let only_if_missing = match options.get("only_if_missing") {
            None => false,
            Some(raw) => raw
                .as_bool()
                .ok_or_else(|| "maxtoken option 'only_if_missing' must be a boolean".to_string())?,
        };

        let override_if_higher = match options.get("override_if_higher") {
            None => None,
            Some(raw) => Some(raw.as_bool().ok_or_else(|| {
                "maxtoken option 'override_if_higher' must be a boolean".to_string()
            })?),
        };

        if only_if_missing && override_if_higher.is_some() {
            return Err(
                "maxtoken options 'only_if_missing' and 'override_if_higher' are mutually exclusive"
                    .to_string(),
            );
        }

        Ok(Self {
            max_tokens,
            only_if_missing,
            override_if_higher,
        })
    }
}

impl Transformer for MaxTokenTransformer {
    fn name(&self) -> &str {
        "maxtoken"
    }

    fn transform_request(&self, mut request: Value) -> Result<Value> {
        match request.get_mut("max_tokens") {
            None | Some(Value::Null) => {
                request
                    .as_object_mut()
                    .map(|obj| obj.insert("max_tokens".to_string(), self.max_tokens.into()));
            }
            Some(_max_tokens) if self.only_if_missing => {}
            Some(max_tokens) => {
                let configured = u64::from(self.max_tokens);
                let should_set = match self.override_if_higher {
                    Some(true) => {
                        !matches!(max_tokens.as_u64(), Some(current) if current >= configured)
                    }
                    Some(false) => true,
                    None => matches!(max_tokens.as_u64(), Some(current) if current > configured),
                };
                if should_set {
                    *max_tokens = Value::Number(serde_json::Number::from(self.max_tokens));
                }
            }
        }
        Ok(request)
    }
}

/// Reasoning transformer for DeepSeek-R1 and other reasoning models.
///
/// Handles the special reasoning_content field in responses.
#[derive(Debug, Clone)]
pub struct ReasoningTransformer;

impl Transformer for ReasoningTransformer {
    fn name(&self) -> &str {
        "reasoning"
    }

    fn transform_response(&self, mut response: Value) -> Result<Value> {
        // Extract thinking field before mutable borrow of content
        let thinking_text = response
            .get("thinking")
            .and_then(|t| t.as_str())
            .map(String::from);

        // Ensure reasoning content is properly formatted in content blocks
        if let Some(content) = response.get_mut("content") {
            if let Some(content_array) = content.as_array_mut() {
                // Check if there's a thinking block
                let has_thinking = content_array
                    .iter()
                    .any(|block| block.get("type") == Some(&Value::String("thinking".to_string())));

                // Some providers return reasoning in a different format
                if !has_thinking {
                    if let Some(text) = thinking_text {
                        // Convert to proper thinking content block
                        let thinking_block = serde_json::json!({
                            "type": "thinking",
                            "thinking": text,
                            "signature": ""
                        });
                        content_array.insert(0, thinking_block);
                    }
                }
            }
        }
        Ok(response)
    }
}

/// Enhance tool transformer.
///
/// Adds additional metadata to tool calls for better handling.
#[derive(Debug, Clone)]
pub struct EnhanceToolTransformer;

impl Transformer for EnhanceToolTransformer {
    fn name(&self) -> &str {
        "enhancetool"
    }

    fn transform_response(&self, mut response: Value) -> Result<Value> {
        // Add cache_control metadata to tool_use blocks
        if let Some(content) = response.get_mut("content") {
            if let Some(content_array) = content.as_array_mut() {
                for block in content_array {
                    if let Some(block_obj) = block.as_object_mut() {
                        if block_obj.get("type") == Some(&Value::String("tool_use".to_string())) {
                            // Add cache control if missing
                            if !block_obj.contains_key("cache_control") {
                                let mut cache_control = serde_json::Map::new();
                                cache_control.insert(
                                    "type".to_string(),
                                    Value::String("ephemeral".to_string()),
                                );
                                block_obj.insert(
                                    "cache_control".to_string(),
                                    Value::Object(cache_control),
                                );
                            }
                        }
                    }
                }
            }
        }
        Ok(response)
    }
}

/// Think tag transformer.
///
/// Strips thinking/reasoning tags from response text content.
/// Removes <think>, <thinking>, and <reasoning> blocks and their content.
///
/// Stripping is stateful across streaming frames: a tag that is split
/// across deltas (`<thi` + `nk>`) and the reasoning content between an
/// opening and a closing tag never reach the client. The parse position is
/// tracked per stream, so concurrent streams cannot corrupt each other.
#[derive(Debug)]
pub struct ThinkTagTransformer {
    states: Arc<Mutex<ThinkTagStates>>,
    /// Stream id of the Anthropic event stream currently being processed.
    anthropic_stream_id: Arc<Mutex<Option<String>>>,
    /// Whether the OpenAI parse position is keyed by the chunk `id`.
    ///
    /// A shared instance keys its state by `id`, so concurrent streams stay
    /// isolated. A per-stream instance (see
    /// [`Transformer::fresh_for_stream`]) owns exactly one stream, so it uses
    /// a constant namespace: an upstream proxy that varies or omits the `id`
    /// across the chunks of one stream would otherwise reset the parse
    /// position and lose the held-back text.
    keyed_by_id: bool,
}

impl Default for ThinkTagTransformer {
    fn default() -> Self {
        Self {
            states: Arc::new(Mutex::new(ThinkTagStates::new())),
            anthropic_stream_id: Arc::new(Mutex::new(None)),
            keyed_by_id: true,
        }
    }
}

impl Clone for ThinkTagTransformer {
    /// A clone never shares a parse position with its source.
    fn clone(&self) -> Self {
        Self {
            states: Arc::new(Mutex::new(ThinkTagStates::new())),
            anthropic_stream_id: Arc::new(Mutex::new(None)),
            keyed_by_id: self.keyed_by_id,
        }
    }
}

/// Opening/closing tag pairs that are stripped from response text.
const THINK_TAG_PAIRS: &[(&str, &str)] = &[
    ("<think>", "</think>"),
    ("<thinking>", "</thinking>"),
    ("<reasoning>", "</reasoning>"),
];

/// Upper bound on streams whose think-tag parse position is tracked at once.
const MAX_TRACKED_STREAMS: usize = 1024;

/// Namespace of the OpenAI parse position of a per-stream instance.
///
/// A per-stream instance owns exactly one stream, so its parse position
/// does not depend on the chunk `id`. The namespace is distinct from every
/// chunk id, so it can never collide with the state of another stream.
const OPENAI_STREAM_NAMESPACE: &str = "@stream";

/// Parse position of one stream: text held back because it may still turn
/// into a tag, plus whether the stream is inside a thinking block.
#[derive(Debug, Default, Clone)]
struct ThinkTagState {
    pending: String,
    in_think: bool,
    close_tag: Option<&'static str>,
}

/// Think-tag parse position per stream, keyed by stream and choice.
///
/// The least recently used entry is evicted when a frame is committed, so a
/// shared instance cannot grow forever and an active stream keeps its state.
#[derive(Debug, Clone)]
struct ThinkTagStates {
    map: LruStateMap<String, ThinkTagState>,
}

impl ThinkTagStates {
    fn new() -> Self {
        Self {
            map: LruStateMap::new(MAX_TRACKED_STREAMS),
        }
    }

    fn entry(&mut self, key: &str) -> &mut ThinkTagState {
        self.map.entry(&key.to_string())
    }

    /// Release the held-back text of one stream.
    ///
    /// Text held inside a thinking block is dropped together with the block.
    /// The state of the stream is released either way, so a finished block
    /// cannot leak its parse position into the next one.
    fn take_pending(&mut self, key: &str) -> Option<String> {
        let state = self.map.remove(&key.to_string())?;
        if state.in_think {
            None
        } else {
            Some(state.pending)
        }
    }

    /// Release the held-back text of every stream whose key starts with
    /// `prefix`, together with the content block index of that stream.
    fn take_pending_with_prefix(&mut self, prefix: &str) -> Vec<(Option<u64>, String)> {
        let keys: Vec<String> = self
            .map
            .keys()
            .filter(|key| is_prefix_match(key, prefix))
            .cloned()
            .collect();
        keys.iter()
            .filter_map(|key| {
                let index = block_index_of(key, prefix);
                self.take_pending(key).map(|text| (index, text))
            })
            .collect()
    }
}

/// Whether `key` is `prefix` itself or a block key under `prefix`.
fn is_prefix_match(key: &str, prefix: &str) -> bool {
    key == prefix
        || key
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(':'))
}

/// Content block index of a state key.
///
/// A key is the prefix of the Anthropic message, optionally followed by the
/// index of the content block.
fn block_index_of(key: &str, prefix: &str) -> Option<u64> {
    let suffix = key.strip_prefix(prefix)?.strip_prefix(':')?;
    suffix.parse().ok()
}

/// Longest suffix of `text` that is a prefix of `token`.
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

/// Strip thinking tags from one streaming text chunk.
///
/// Text that can still become the start of a tag is held back in
/// `state.pending` until the next chunk arrives, and text inside a thinking
/// block is dropped together with the tags.
fn strip_think_tags_streaming(state: &mut ThinkTagState, chunk: &str) -> String {
    let mut input = std::mem::take(&mut state.pending);
    input.push_str(chunk);

    let mut out = String::new();
    let mut cursor = 0usize;

    loop {
        if state.in_think {
            let Some(close_tag) = state.close_tag else {
                state.in_think = false;
                continue;
            };
            let rest = &input[cursor..];
            match rest.find(close_tag) {
                Some(rel_end) => {
                    cursor += rel_end + close_tag.len();
                    state.in_think = false;
                    state.close_tag = None;
                }
                None => {
                    // Everything but a possible partial closing tag is
                    // reasoning content and never reaches the client.
                    let keep = trailing_partial_len(rest, close_tag);
                    state.pending.push_str(&rest[rest.len() - keep..]);
                    break;
                }
            }
            continue;
        }

        let rest = &input[cursor..];
        let Some(rel_open) = rest.find('<') else {
            out.push_str(rest);
            break;
        };
        let open_at = cursor + rel_open;
        let tail = &input[open_at..];

        // Text before the `<` is visible content: it is never held back and
        // never dropped, no matter which branch handles the `<` below.
        out.push_str(&input[cursor..open_at]);

        if let Some((open, close)) = THINK_TAG_PAIRS
            .iter()
            .find(|(open, _)| tail.starts_with(open))
        {
            state.in_think = true;
            state.close_tag = Some(close);
            cursor = open_at + open.len();
            continue;
        }

        if THINK_TAG_PAIRS
            .iter()
            .any(|(open, _)| tail.len() < open.len() && open.starts_with(tail))
        {
            // The chunk ends inside a possible tag: wait for more text.
            state.pending.push_str(tail);
            break;
        }

        // A literal `<` that cannot start a tag.
        out.push('<');
        cursor = open_at + 1;
    }

    out
}

/// Strip complete thinking/reasoning tag blocks. `trim` keeps the historical
/// behavior for whole-document text; streaming deltas never trim so chunk
/// boundary whitespace survives.
fn strip_think_tags(text: &str, trim: bool) -> String {
    lazy_static::lazy_static! {
        // Regex crate doesn't support backreferences, so use alternation
        static ref THINK_TAG_RE: Regex = Regex::new(
            r"(?s)<think>.*?</think>|<thinking>.*?</thinking>|<reasoning>.*?</reasoning>"
        ).unwrap();
    }
    let stripped = THINK_TAG_RE.replace_all(text, "");
    if trim {
        stripped.trim().to_string()
    } else {
        stripped.into_owned()
    }
}

/// Strip tags from one OpenAI `message`/`delta` `content` value, which is
/// either a string or an array of text blocks.
fn strip_think_tags_openai(parent: Option<&mut Value>, trim: bool) {
    let Some(parent) = parent else {
        return;
    };
    let Some(obj) = parent.as_object_mut() else {
        return;
    };
    if let Some(Value::String(s)) = obj.get_mut("content") {
        *s = strip_think_tags(s, trim);
    }
    if let Some(blocks) = obj.get_mut("content").and_then(Value::as_array_mut) {
        for block in blocks {
            if let Some(text) = block.get_mut("text") {
                if let Some(s) = text.as_str() {
                    *text = Value::String(strip_think_tags(s, trim));
                }
            }
        }
    }
}

/// How a frame is classified for the Anthropic event stream.
///
/// The same classification decides whether a frame mutates the parse
/// position and which state the frame snapshots, so a frame can never
/// change a state that its snapshot does not cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnthropicFrameKind {
    /// A text delta, with or without an outer event type.
    TextDelta,
    /// The start of a content block.
    BlockStart,
    /// The end of a content block.
    BlockStop,
    /// The end of the message.
    MessageStop,
    /// Every other frame.
    Other,
}

/// Classify one frame of an Anthropic event stream, using payload `type` first
/// and falling back to the SSE `event:` header when absent.
fn anthropic_frame_kind(frame: &Value, event_hint: Option<&str>) -> AnthropicFrameKind {
    let delta_type = frame
        .get("delta")
        .and_then(|delta| delta.get("type"))
        .and_then(Value::as_str);
    if delta_type == Some("text_delta") {
        return AnthropicFrameKind::TextDelta;
    }
    match frame.get("type").and_then(Value::as_str).or(event_hint) {
        Some("content_block_start") => AnthropicFrameKind::BlockStart,
        Some("content_block_stop") => AnthropicFrameKind::BlockStop,
        Some("message_stop") => AnthropicFrameKind::MessageStop,
        _ => AnthropicFrameKind::Other,
    }
}

/// Snapshot of the think-tag parse position.
#[derive(Debug)]
struct ThinkTagSnapshot {
    /// State of every stream the frame touched.
    entries: Vec<(String, Option<ThinkTagState>)>,
    /// Monotonic recency sequence of every stream the frame touched.
    order: Vec<(String, Option<u64>)>,
    /// Id of the Anthropic message the events belong to.
    anthropic_stream_id: Option<String>,
}

impl Transformer for ThinkTagTransformer {
    fn name(&self) -> &str {
        "thinktag"
    }

    fn fresh_for_stream(&self) -> Option<Arc<dyn Transformer>> {
        Some(Arc::new(Self {
            states: Arc::new(Mutex::new(ThinkTagStates::new())),
            anthropic_stream_id: Arc::new(Mutex::new(None)),
            keyed_by_id: false,
        }))
    }

    fn snapshot_state(&self, frame: &Value) -> Option<Box<dyn std::any::Any + Send>> {
        self.snapshot_state_with_hint(frame, None)
    }

    fn snapshot_state_with_hint(
        &self,
        frame: &Value,
        event_hint: Option<&str>,
    ) -> Option<Box<dyn std::any::Any + Send>> {
        let keys = self.frame_keys(frame, event_hint);
        let mut states = self
            .states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        states.map.begin_tracked();
        let anthropic_stream_id = self
            .anthropic_stream_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Some(Box::new(ThinkTagSnapshot {
            entries: states.map.snapshot_entries(&keys),
            order: states.map.snapshot_order(&keys),
            anthropic_stream_id,
        }))
    }

    fn restore_state(&self, snapshot: Box<dyn std::any::Any + Send>) {
        let Ok(snapshot) = snapshot.downcast::<ThinkTagSnapshot>() else {
            return;
        };
        let mut guard = self
            .states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .map
            .restore(snapshot.entries.clone(), snapshot.order.clone());
        guard.map.end_tracked(false);
        drop(guard);
        let mut id_guard = self
            .anthropic_stream_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *id_guard = snapshot.anthropic_stream_id.clone();
    }

    fn commit_state(&self, _snapshot: Box<dyn std::any::Any + Send>) {
        // The eviction of the least recently used stream is deferred to the
        // commit of the frame: a rolled-back frame must not remove the state
        // of another stream.
        let mut guard = self
            .states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.map.end_tracked(true);
    }

    fn transform_response(&self, response: Value) -> Result<Value> {
        self.transform_streaming_frame_with_hint(response, None)
            .map(|(value, _)| value)
    }

    fn transform_streaming_frame_with_hint(
        &self,
        mut response: Value,
        event_hint: Option<&str>,
    ) -> Result<(Value, FrameFlush)> {
        let frame_type = response
            .get("type")
            .and_then(Value::as_str)
            .or(event_hint)
            .unwrap_or_default()
            .to_string();

        // A `message_start` event carries the id of the message the
        // following events belong to; it keys the parse position of the
        // Anthropic event stream.
        if frame_type == "message_start" {
            let id = response
                .get("message")
                .and_then(|message| message.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let mut guard = self
                .anthropic_stream_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = id;
        }

        let kind = anthropic_frame_kind(&response, event_hint);
        match kind {
            AnthropicFrameKind::TextDelta | AnthropicFrameKind::BlockStart => {
                let key = self.anthropic_key(response.get("index").and_then(Value::as_u64));
                let mut states = self
                    .states
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if kind == AnthropicFrameKind::TextDelta {
                    strip_anthropic_delta_streaming(&mut response, &key, &mut states);
                } else {
                    strip_anthropic_block_start(&mut response, &key, &mut states);
                }
                states.map.evict_if_untracked();
                return Ok((response, FrameFlush::default()));
            }
            AnthropicFrameKind::BlockStop => {
                // The block ends: the held-back text is returned out-of-band
                // (unless it is inside a thinking block, which stays dropped)
                // and the parse position is released.
                let flushed = {
                    let mut states = self
                        .states
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let key = self.anthropic_key(response.get("index").and_then(Value::as_u64));
                    states.take_pending(&key).into_iter().collect::<Vec<_>>()
                };
                let text = flushed.concat();
                let flush = FrameFlush {
                    block_text: (!text.is_empty()).then_some(text),
                    pending_blocks: Vec::new(),
                };
                return Ok((response, flush));
            }
            AnthropicFrameKind::MessageStop => {
                // The message ended before every content block was closed:
                // the held-back text of each block is returned out-of-band so
                // the router can deliver it before closing the block.
                let flushed = {
                    let mut states = self
                        .states
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let prefix = self.anthropic_prefix();
                    states.take_pending_with_prefix(&prefix)
                };
                let mut pending_blocks: Vec<FlushedTextBlock> = flushed
                    .into_iter()
                    .filter(|(_, text)| !text.is_empty())
                    .map(|(index, text)| FlushedTextBlock {
                        index: index.unwrap_or(0),
                        text,
                    })
                    .collect();
                // The blocks are flushed in index order, so every block
                // receives its delta before its own `content_block_stop`.
                pending_blocks.sort_by_key(|block| block.index);
                return Ok((
                    response,
                    FrameFlush {
                        block_text: None,
                        pending_blocks,
                    },
                ));
            }
            AnthropicFrameKind::Other => {}
        }

        if response.get("choices").is_some() {
            let id = self.openai_stream_id(&response);
            let mut states = self
                .states
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(choices) = response.get_mut("choices").and_then(Value::as_array_mut) {
                for (position, choice) in choices.iter_mut().enumerate() {
                    // The choice index identifies the stream of that choice;
                    // the array position is only the fallback for a chunk
                    // that carries no index.
                    let index = choice
                        .get("index")
                        .and_then(Value::as_u64)
                        .unwrap_or(position as u64);
                    strip_think_tags_openai(choice.get_mut("message"), true);
                    let key = format!("openai:{id}:{index}");
                    strip_openai_delta_streaming(choice.get_mut("delta"), &key, &mut states);
                    // A finished choice ends its stream: the held-back text
                    // is flushed into the terminal frame unless it is inside
                    // a thinking block, which stays dropped.
                    if choice
                        .get("finish_reason")
                        .is_some_and(|reason| !reason.is_null())
                    {
                        if let Some(text) = states.take_pending(&key) {
                            append_choice_content(choice, &text);
                        }
                    }
                }
            }
            states.map.evict_if_untracked();
            return Ok((response, FrameFlush::default()));
        }

        // Whole-document responses: the tags are complete in the document,
        // so no cross-frame state is needed.
        if let Some(content) = response.get_mut("content") {
            if let Some(arr) = content.as_array_mut() {
                for block in arr {
                    if let Some(text) = block.get_mut("text") {
                        if let Some(s) = text.as_str() {
                            *text = Value::String(strip_think_tags(s, true));
                        }
                    }
                }
            }
        }
        Ok((response, FrameFlush::default()))
    }
}

impl ThinkTagTransformer {
    /// Prefix of the Anthropic event stream currently being processed.
    fn anthropic_prefix(&self) -> String {
        let guard = self
            .anthropic_stream_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_deref() {
            Some(id) => format!("anthropic:{id}"),
            None => "anthropic:default".to_string(),
        }
    }

    /// Key of the Anthropic event stream and content block.
    ///
    /// Every content block of a message has its own parse position, so two
    /// blocks of one message never share the held-back text or the thinking
    /// state.
    fn anthropic_key(&self, index: Option<u64>) -> String {
        let prefix = self.anthropic_prefix();
        match index {
            Some(index) => format!("{prefix}:{index}"),
            None => prefix,
        }
    }

    /// Namespace of the OpenAI parse position of a frame.
    ///
    /// A shared instance keys the parse position by the chunk `id`, so
    /// concurrent streams stay isolated. A per-stream instance uses one
    /// constant namespace, so a proxy that varies or omits the `id` between
    /// the chunks of one stream keeps the same parse position.
    fn openai_stream_id(&self, frame: &Value) -> String {
        if !self.keyed_by_id {
            return OPENAI_STREAM_NAMESPACE.to_string();
        }
        frame
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    /// Keys of the streams a frame touches.
    ///
    /// Only these keys are snapshotted for a frame, so a rollback never
    /// clones or replaces the state of unrelated streams.
    fn frame_keys(&self, frame: &Value, event_hint: Option<&str>) -> Vec<String> {
        match anthropic_frame_kind(frame, event_hint) {
            AnthropicFrameKind::TextDelta
            | AnthropicFrameKind::BlockStart
            | AnthropicFrameKind::BlockStop => {
                return vec![self.anthropic_key(frame.get("index").and_then(Value::as_u64))];
            }
            AnthropicFrameKind::MessageStop => {
                let prefix = self.anthropic_prefix();
                let states = self
                    .states
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                return states
                    .map
                    .keys()
                    .filter(|key| is_prefix_match(key, &prefix))
                    .cloned()
                    .collect();
            }
            AnthropicFrameKind::Other => {}
        }
        let id = self.openai_stream_id(frame);
        let Some(choices) = frame.get("choices").and_then(Value::as_array) else {
            return Vec::new();
        };
        choices
            .iter()
            .enumerate()
            .map(|(position, choice)| {
                let index = choice
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(position as u64);
                format!("openai:{id}:{index}")
            })
            .collect()
    }
}

/// Append flushed text to the delta content of one OpenAI choice, preserving
/// array content when present.
fn append_choice_content(choice: &mut Value, text: &str) {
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

/// Strip tags from an Anthropic `content_block_delta` text delta.
fn strip_anthropic_delta_streaming(response: &mut Value, key: &str, states: &mut ThinkTagStates) {
    let Some(delta) = response.get_mut("delta").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(Value::String(text)) = delta.get("text").cloned() else {
        return;
    };
    let stripped = {
        let state = states.entry(key);
        strip_think_tags_streaming(state, &text)
    };
    delta.insert("text".to_string(), Value::String(stripped));
}

/// Strip tags from the initial text of an Anthropic `content_block_start`.
fn strip_anthropic_block_start(response: &mut Value, key: &str, states: &mut ThinkTagStates) {
    let Some(block) = response
        .get_mut("content_block")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let Some(Value::String(text)) = block.get("text").cloned() else {
        return;
    };
    let stripped = {
        let state = states.entry(key);
        strip_think_tags_streaming(state, &text)
    };
    block.insert("text".to_string(), Value::String(stripped));
}

/// Strip tags from one OpenAI streaming `delta` content value.
fn strip_openai_delta_streaming(
    parent: Option<&mut Value>,
    key: &str,
    states: &mut ThinkTagStates,
) {
    let Some(parent) = parent else {
        return;
    };
    let Some(obj) = parent.as_object_mut() else {
        return;
    };
    if let Some(blocks) = obj.get_mut("content").and_then(Value::as_array_mut) {
        // Content arrays are not expected in a streaming delta; strip the
        // complete blocks and prepend any earlier non-thinking carry before
        // the array content so it is neither dropped nor reordered.
        for block in blocks.iter_mut() {
            if let Some(text) = block.get_mut("text") {
                if let Some(s) = text.as_str() {
                    *text = Value::String(strip_think_tags(s, false));
                }
            }
        }
        if let Some(carry) = states.map.get_mut(&key.to_string()).and_then(|state| {
            let pending = std::mem::take(&mut state.pending);
            if state.in_think || pending.is_empty() {
                None
            } else {
                Some(pending)
            }
        }) {
            if let Some(first_block) = blocks
                .iter_mut()
                .find(|block| block.get("text").and_then(Value::as_str).is_some())
            {
                if let Some(existing) = first_block
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                {
                    if let Some(block_obj) = first_block.as_object_mut() {
                        block_obj.insert(
                            "text".to_string(),
                            Value::String(format!("{carry}{existing}")),
                        );
                    }
                }
            } else {
                blocks.insert(0, serde_json::json!({"type": "text", "text": carry}));
            }
        }
        return;
    }
    let Some(Value::String(text)) = obj.get("content").cloned() else {
        return;
    };
    let stripped = {
        let state = states.entry(key);
        strip_think_tags_streaming(state, &text)
    };
    obj.insert("content".to_string(), Value::String(stripped));
}

/// LongCat thinking response normalizer.
///
/// LongCat's thinking model returns Anthropic-style `thinking` content blocks
/// without Anthropic's signed `signature` field. CCR-Rust cannot forward those
/// as real thinking blocks to Anthropic clients, and the OpenAI compatibility
/// layer cannot deserialize them before converting to `choices[]`. Preserve
/// normal text/tool output and only turn thinking into text when it is the only
/// useful content returned by the model.
#[derive(Debug, Clone)]
pub struct LongCatThinkingTransformer;

impl Transformer for LongCatThinkingTransformer {
    fn name(&self) -> &str {
        "longcat-thinking"
    }

    fn transform_response(&self, mut response: Value) -> Result<Value> {
        let Some(content_array) = response.get_mut("content").and_then(|c| c.as_array_mut()) else {
            return Ok(response);
        };

        let has_non_thinking = content_array.iter().any(|block| {
            block.get("type").and_then(|block_type| block_type.as_str()) != Some("thinking")
        });
        let original_blocks = std::mem::take(content_array);
        let mut normalized_blocks = Vec::with_capacity(original_blocks.len());

        for block in original_blocks {
            let is_unsigned_thinking = block.get("type").and_then(|block_type| block_type.as_str())
                == Some("thinking")
                && block.get("signature").is_none();

            if !is_unsigned_thinking {
                normalized_blocks.push(block);
                continue;
            }

            if has_non_thinking {
                continue;
            }

            if let Some(thinking) = block.get("thinking").and_then(|value| value.as_str()) {
                let text = thinking.trim();
                if !text.is_empty() {
                    normalized_blocks.push(serde_json::json!({
                        "type": "text",
                        "text": text
                    }));
                }
            }
        }

        *content_array = normalized_blocks;
        Ok(response)
    }
}
