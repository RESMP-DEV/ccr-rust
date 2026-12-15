// SPDX-License-Identifier: AGPL-3.0-or-later
//! Request/response transformer module for CCR-Rust.
//!
//! Transformers modify requests before sending to providers and responses
//! before returning to clients. This mirrors the Node.js transformer system.

mod builtin;
pub use builtin::*;

mod external;
pub use external::{ExternalTransformer, PluginStageError};

mod lru_state;
pub(crate) use lru_state::LruStateMap;

/// Text a streaming transformer flushed for one content block when the message
/// ended before that block closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlushedTextBlock {
    pub index: u64,
    pub text: String,
}

/// Out-of-band flushed text returned alongside a transformed streaming frame.
///
/// Kept separate from the JSON frame itself so upstream fields (such as a raw
/// `text` or reserved extension key) can never be confused with transformer-
/// emitted flush text, and identity reserialization never activates a spoofed
/// upstream field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameFlush {
    /// Held-back visible text flushed for the current `content_block_stop`.
    pub block_text: Option<String>,
    /// Held-back visible text per content block flushed on `message_stop`.
    pub pending_blocks: Vec<FlushedTextBlock>,
}

impl FrameFlush {
    /// Merge flush metadata emitted by consecutive transformers in a chain.
    pub fn merge(&mut self, other: Self) {
        if let Some(text) = other.block_text {
            if !text.is_empty() {
                match &mut self.block_text {
                    Some(existing) => existing.push_str(&text),
                    None => self.block_text = Some(text),
                }
            }
        }
        self.pending_blocks.extend(other.pending_blocks);
    }

    pub fn is_empty(&self) -> bool {
        self.block_text.as_deref().is_none_or(str::is_empty) && self.pending_blocks.is_empty()
    }
}

mod plugin_catalog;
pub use plugin_catalog::{resolve_plugins, PluginSource, ResolvedPlugin};

#[cfg(test)]
mod tests;

use crate::config::{PluginsConfig, TransformerEntry};
use crate::transform::glm::GlmTransformer;
use crate::transform::kimi::KimiTransformer;
use crate::transform::minimax::MinimaxTransformer;
use crate::transform::openai_to_anthropic::OpenAiToAnthropicTransformer;
use crate::transform::output_compress::OutputCompressTransformer;
use crate::transform::toolcompress::ToolCompressTransformer;
use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{debug, info, trace};

// ============================================================================
// Transformer Trait
// ============================================================================

/// Core trait for request/response transformers.
///
/// Transformers can:
/// - Modify requests before sending to upstream providers
/// - Modify responses before returning to clients
/// - Handle streaming transformations
pub trait Transformer: Send + Sync {
    /// Apply transformation to an incoming Anthropic request.
    ///
    /// Returns a modified request or an error if transformation fails.
    fn transform_request(&self, request: Value) -> Result<Value> {
        Ok(request)
    }

    /// Apply transformation to an outgoing Anthropic response.
    ///
    /// Returns a modified response or an error if transformation fails.
    fn transform_response(&self, response: Value) -> Result<Value> {
        Ok(response)
    }

    /// Check if this transformer should be applied as a passthrough (no-op).
    ///
    /// Some transformers are identity passthroughs when specific conditions
    /// are met (e.g., Anthropic transformer with Anthropic API).
    #[allow(dead_code)]
    fn is_passthrough(&self, request: &Value) -> bool {
        let _ = request;
        false
    }

    /// Whether this transformer runs an external process.
    ///
    /// Streaming frame paths skip external transformers: a frame is an
    /// individual event rather than the aggregated response document, and
    /// spawning a process per frame would multiply latency by the frame count.
    fn is_external(&self) -> bool {
        false
    }

    /// Return a copy with empty per-stream state, or `None` when this
    /// transformer is stateless and safe to share between concurrent streams.
    fn fresh_for_stream(&self) -> Option<Arc<dyn Transformer>> {
        None
    }

    /// Whether this transformer understands a streaming frame of this shape.
    ///
    /// A frame whose shape the transformer does not recognize is skipped for
    /// that frame instead of failing the whole chain, so one incompatible
    /// transformer cannot disable the rest of the chain.
    fn supports_frame_shape(&self, _frame: &Value) -> bool {
        true
    }

    /// Snapshot the mutable per-stream state of this transformer.
    ///
    /// The chain snapshots every stateful transformer it applies to a
    /// streaming frame. The snapshot is discarded when the frame is accepted
    /// and restored when the frame fails or is rejected, so a stateful
    /// transformer never commits a frame the client did not receive.
    /// Transformers without mutable state return `None`.
    ///
    /// The frame is passed in so a transformer can snapshot only the state
    /// that this frame touches instead of its whole per-stream state.
    fn snapshot_state(&self, _frame: &Value) -> Option<Box<dyn std::any::Any + Send>> {
        None
    }

    /// Snapshot per-stream state using an optional SSE event-name fallback when
    /// the JSON frame omits an explicit `type`.
    fn snapshot_state_with_hint(
        &self,
        frame: &Value,
        _event_hint: Option<&str>,
    ) -> Option<Box<dyn std::any::Any + Send>> {
        self.snapshot_state(frame)
    }

    /// Transform a streaming frame using an optional SSE event-name fallback
    /// and return any out-of-band flushed text alongside the JSON frame.
    fn transform_streaming_frame_with_hint(
        &self,
        frame: Value,
        _event_hint: Option<&str>,
    ) -> Result<(Value, FrameFlush)> {
        Ok((self.transform_response(frame)?, FrameFlush::default()))
    }

    /// Restore a snapshot previously taken by [`Transformer::snapshot_state`].
    fn restore_state(&self, _snapshot: Box<dyn std::any::Any + Send>) {}

    /// Commit a snapshot taken by [`Transformer::snapshot_state`].
    ///
    /// Called when the frame the snapshot belongs to is accepted and the
    /// mutated state is kept. A transformer that defers work to the commit
    /// (for example the eviction of the least recently used stream) applies
    /// it here.
    fn commit_state(&self, _snapshot: Box<dyn std::any::Any + Send>) {}

    /// Whether a failure rejects the whole request (`on_error: "fail"`).
    fn fail_mode(&self) -> bool {
        false
    }

    /// Get the transformer's name for logging and debugging.
    fn name(&self) -> &str {
        "unknown"
    }
}

// ============================================================================
// Concrete Transformer Implementations
// ============================================================================

/// Identity passthrough transformer - makes no modifications.
///
/// Used when no transformation is needed or as a fallback.
#[derive(Debug, Clone)]
pub struct IdentityTransformer;

impl Transformer for IdentityTransformer {
    fn name(&self) -> &str {
        "identity"
    }

    fn is_passthrough(&self, _request: &Value) -> bool {
        true
    }
}

/// Anthropic API transformer.
///
/// Handles transformations specific to the Anthropic API format.
/// In most cases, this is a passthrough since we already use
/// Anthropic format internally.
#[derive(Debug, Clone)]
pub struct AnthropicTransformer;

impl Transformer for AnthropicTransformer {
    fn name(&self) -> &str {
        "anthropic"
    }

    fn is_passthrough(&self, request: &Value) -> bool {
        // Anthropic format requests passthrough by default
        request.get("model").is_some()
    }
}

/// DeepSeek API transformer.
///
/// Handles DeepSeek-specific transformations including:
/// - Tool use format conversions
/// - Response parsing for DeepSeek models
#[derive(Debug, Clone)]
pub struct DeepSeekTransformer;

/// Insert a placeholder leading `thinking` block where DeepSeek requires one.
///
/// Empirical constraint captured from live traffic on 2026-10-23: with the
/// DeepSeek Anthropic-compatible endpoint (`deepseek-flash`, always-thinking
/// mode), an assistant turn is rejected with a deterministic 400
/// ("The content[].thinking in the thinking mode must be passed back to the
/// API") when it directly follows a `tool_result`-bearing user turn, or when
/// it carries a `tool_use` block, unless that turn already opens with a
/// `thinking` or `redacted_thinking` block.
///
/// The same capture validated the repair: injecting the placeholder below
/// turned the real 231-message failing request into a 200 after 20
/// injections (2026-10-23). Nothing else is mutated: the `thinking`
/// parameter, `output_config`, `tools`, `system`, and string-content
/// messages are left untouched.
///
/// Shared by every DeepSeek-shaped transformer so the construction paths
/// cannot drift apart.
pub(crate) fn inject_leading_thinking_blocks(request: &mut Value) {
    let Some(messages) = request.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let mut prev_has_tool_result = false;
    for message in messages.iter_mut() {
        let (is_assistant, cur_has_tool_result, has_tool_use) = {
            let role = message.get("role").and_then(Value::as_str);
            let blocks = message.get("content").and_then(Value::as_array);
            let has_block = |kind: &str| {
                blocks.is_some_and(|blocks| {
                    blocks
                        .iter()
                        .any(|block| block.get("type").and_then(Value::as_str) == Some(kind))
                })
            };
            (
                role == Some("assistant"),
                role == Some("user") && has_block("tool_result"),
                has_block("tool_use"),
            )
        };

        if is_assistant {
            if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
                let leads_with_thinking = matches!(
                    blocks
                        .first()
                        .and_then(|block| block.get("type"))
                        .and_then(Value::as_str),
                    Some("thinking") | Some("redacted_thinking")
                );
                if !blocks.is_empty()
                    && !leads_with_thinking
                    && (prev_has_tool_result || has_tool_use)
                {
                    // A single space, not an empty string: the OpenAI
                    // round-trip in `try_request_via_anthropic_protocol`
                    // (role="tool" histories) drops empty-text thinking
                    // blocks in both translation directions, which would
                    // silently undo this injection before the request
                    // reaches DeepSeek.
                    blocks.insert(
                        0,
                        serde_json::json!({
                            "type": "thinking",
                            "thinking": " ",
                            "signature": ""
                        }),
                    );
                }
            }
        }

        prev_has_tool_result = cur_has_tool_result;
    }
}

impl Transformer for DeepSeekTransformer {
    fn name(&self) -> &str {
        "deepseek"
    }

    fn transform_request(&self, mut request: Value) -> Result<Value> {
        inject_leading_thinking_blocks(&mut request);
        Ok(request)
    }

    fn transform_response(&self, mut response: Value) -> Result<Value> {
        ensure_tool_use_ids(&mut response);
        Ok(response)
    }
}

/// OpenRouter API transformer.
///
/// Handles OpenRouter-specific transformations.
#[derive(Debug, Clone)]
pub struct OpenRouterTransformer;

impl Transformer for OpenRouterTransformer {
    fn name(&self) -> &str {
        "openrouter"
    }
}

// ============================================================================
// Transformer Chain
// ============================================================================

/// Uncommitted per-stream state of one streaming frame.
///
/// The chain snapshots every stateful transformer it applies to a frame.
/// Dropping the handle commits the mutated state; [`FrameRollback::rollback`]
/// restores the state as it was before the frame was applied, so a frame
/// that failed or was rejected never advances a stateful transformer's
/// parse position.
#[derive(Default)]
pub struct FrameRollback {
    entries: Vec<(Arc<dyn Transformer>, Box<dyn std::any::Any + Send>)>,
    /// Set when the state was restored, so the drop does not commit it.
    restored: bool,
}

impl FrameRollback {
    fn push(&mut self, transformer: Arc<dyn Transformer>, snapshot: Box<dyn std::any::Any + Send>) {
        self.entries.push((transformer, snapshot));
    }

    /// Restore the snapshotted state of every transformer that ran.
    ///
    /// The snapshots are restored in reverse order: a chain can hold the same
    /// stateful transformer twice, and the earliest snapshot is the state
    /// the frame started from.
    pub fn rollback(mut self) {
        self.restored = true;
        for (transformer, snapshot) in self.entries.drain(..).rev() {
            transformer.restore_state(snapshot);
        }
    }
}

impl Drop for FrameRollback {
    /// Commit the mutated state of the frame.
    ///
    /// Dropping the handle keeps the state, so a transformer that defers
    /// work to the commit (for example the eviction of the least recently
    /// used stream) applies it here.
    fn drop(&mut self) {
        if self.restored {
            return;
        }
        for (transformer, snapshot) in self.entries.drain(..).rev() {
            transformer.commit_state(snapshot);
        }
    }
}

/// A chain of transformers applied in sequence.
#[derive(Clone)]
pub struct TransformerChain {
    transformers: Vec<Arc<dyn Transformer>>,
}

impl TransformerChain {
    /// Create a new empty transformer chain.
    pub fn new() -> Self {
        Self {
            transformers: Vec::new(),
        }
    }

    /// Add a transformer to the chain.
    pub fn with_transformer(mut self, transformer: Arc<dyn Transformer>) -> Self {
        self.transformers.push(transformer);
        self
    }

    /// Apply all transformers in the chain to a request.
    pub fn apply_request(&self, mut request: Value) -> Result<Value> {
        for transformer in &self.transformers {
            debug!(name = %transformer.name(), "applying request transformer");
            request = transformer.transform_request(request)?;
            trace!(after = %serde_json::to_string(&request).unwrap_or_default(),
                   "request after transformation");
        }
        Ok(request)
    }

    /// Apply all transformers in the chain to a response.
    pub fn apply_response(&self, mut response: Value) -> Result<Value> {
        // Apply transformers in reverse order for responses
        for transformer in self.transformers.iter().rev() {
            debug!(name = %transformer.name(), "applying response transformer");
            response = transformer.transform_response(response)?;
            trace!(after = %serde_json::to_string(&response).unwrap_or_default(),
                   "response after transformation");
        }
        Ok(response)
    }

    /// Apply only in-process response transformers to one streaming frame.
    ///
    /// External plugins are skipped because a frame is an individual event, not
    /// the aggregated response document the plugin contract promises.
    ///
    /// A transformer whose shape does not match the frame is skipped for that
    /// frame, so the remaining transformers still run. A transformer that
    /// fails aborts the frame: the error is returned and every snapshotted
    /// transformer state is rolled back, so a failed frame cannot leave a
    /// stateful transformer (for example GLM) with corrupted parse state.
    pub fn apply_response_frame(&self, response: Value) -> Result<Value> {
        let (result, rollback) = self.apply_response_frame_tracked(response);
        if result.is_err() {
            rollback.rollback();
        }
        result
    }

    /// Apply in-process response transformers to one streaming frame and
    /// return the uncommitted state snapshots next to the result.
    ///
    /// The caller decides whether the frame is committed: dropping the
    /// returned [`FrameRollback`] keeps the mutated state, calling
    /// [`FrameRollback::rollback`] restores the state as it was before the
    /// frame was applied.
    pub fn apply_response_frame_tracked(&self, response: Value) -> (Result<Value>, FrameRollback) {
        let (result, rollback) = self.apply_response_frame_tracked_with_hint(response, None);
        (result.map(|(frame, _)| frame), rollback)
    }

    /// Apply in-process response transformers to one streaming frame with an
    /// optional SSE event-name fallback, returning the transformed frame,
    /// out-of-band flush metadata, and the uncommitted state snapshots.
    pub fn apply_response_frame_tracked_with_hint(
        &self,
        response: Value,
        event_hint: Option<&str>,
    ) -> (Result<(Value, FrameFlush)>, FrameRollback) {
        let mut frame = response;
        let mut flush = FrameFlush::default();
        let mut rollback = FrameRollback::default();

        for transformer in self.transformers.iter().rev() {
            if transformer.is_external() {
                debug!(name = %transformer.name(), "skipping external plugin on a streaming frame");
                continue;
            }
            if !transformer.supports_frame_shape(&frame) {
                debug!(
                    name = %transformer.name(),
                    "skipping transformer: incompatible streaming frame shape"
                );
                continue;
            }
            debug!(name = %transformer.name(), "applying response transformer to a frame");
            let snapshot = transformer.snapshot_state_with_hint(&frame, event_hint);
            // The transformer receives a copy so a failure cannot leave the
            // chain with a half-transformed frame.
            let candidate = frame.clone();
            match transformer.transform_streaming_frame_with_hint(candidate, event_hint) {
                Ok((transformed, frame_flush)) => {
                    if let Some(snapshot) = snapshot {
                        rollback.push(transformer.clone(), snapshot);
                    }
                    frame = transformed;
                    flush.merge(frame_flush);
                }
                Err(error) => {
                    if let Some(snapshot) = snapshot {
                        rollback.push(transformer.clone(), snapshot);
                    }
                    // The frame failed, so the mutated state of the
                    // transformers that already ran must not survive. The
                    // rollback is performed here, so a caller that drops
                    // the returned handle cannot commit failed-frame
                    // state.
                    rollback.rollback();
                    debug!(
                        name = %transformer.name(),
                        error = %error,
                        "transformer failed on a streaming frame"
                    );
                    return (Err(error), FrameRollback::default());
                }
            }
        }
        (Ok((frame, flush)), rollback)
    }

    /// Apply in-process response transformers to one serialized streaming
    /// frame without returning out-of-band [`FrameFlush`] metadata.
    ///
    /// Used by OpenAI-chunk callers (where flushed text is appended inline to
    /// `delta.content`) and unit tests; Anthropic SSE routes call
    /// [`Self::apply_frame_str_tracked_with_validator`] so out-of-band flush
    /// metadata is emitted before stop events. External plugins are skipped
    /// (`apply_response_frame`); a failing transformer, or a transformed frame
    /// `valid` rejects, rolls the transformer state back and forwards the
    /// original frame (`on_error` semantics).
    pub fn apply_frame_str(&self, original: &str, valid: impl Fn(&Value) -> bool) -> String {
        let (frame, _flush, rollback) =
            self.apply_frame_str_tracked_with_validator(original, None, valid);
        drop(rollback);
        frame
    }

    /// Apply in-process response transformers to one serialized streaming
    /// frame and return the transformed frame, any out-of-band flush metadata,
    /// and the uncommitted rollback handle.
    pub fn apply_frame_str_tracked_with_validator(
        &self,
        original: &str,
        event_hint: Option<&str>,
        valid: impl Fn(&Value) -> bool,
    ) -> (String, FrameFlush, FrameRollback) {
        if self.is_empty() {
            return (
                original.to_string(),
                FrameFlush::default(),
                FrameRollback::default(),
            );
        }
        let parsed = match serde_json::from_str::<Value>(original) {
            Ok(value) => value,
            Err(error) => {
                debug!(
                    error = %error,
                    "streaming frame is not valid JSON; forwarding original frame"
                );
                return (
                    original.to_string(),
                    FrameFlush::default(),
                    FrameRollback::default(),
                );
            }
        };
        let (result, rollback) = self.apply_response_frame_tracked_with_hint(parsed, event_hint);
        match result {
            Ok((frame, flush)) if valid(&frame) => (
                serde_json::to_string(&frame).unwrap_or_else(|_| original.to_string()),
                flush,
                rollback,
            ),
            Ok(_) => {
                rollback.rollback();
                debug!(
                    "transformed streaming frame was rejected by the stream validator; \
                     forwarding original frame"
                );
                (
                    original.to_string(),
                    FrameFlush::default(),
                    FrameRollback::default(),
                )
            }
            Err(error) => {
                rollback.rollback();
                debug!(
                    error = %error,
                    "transformer chain failed on a streaming frame; forwarding original frame"
                );
                (
                    original.to_string(),
                    FrameFlush::default(),
                    FrameRollback::default(),
                )
            }
        }
    }

    /// Apply in-process response transformers to one serialized streaming
    /// frame and return the transformed frame next to its rollback handle.
    ///
    /// The caller decides whether the frame is committed: dropping the
    /// returned [`FrameRollback`] keeps the mutated state, calling
    /// [`FrameRollback::rollback`] restores the state as it was before the
    /// frame was applied. A frame that is not valid JSON, a transformer that
    /// fails, and a transformed frame that is not a JSON object are rolled
    /// back and the original frame is returned.
    pub fn apply_frame_str_tracked(&self, original: &str) -> (String, FrameRollback) {
        let (frame, _flush, rollback) =
            self.apply_frame_str_tracked_with_validator(original, None, Value::is_object);
        (frame, rollback)
    }

    /// Copy the chain with fresh per-stream state, so streams sharing one
    /// registry never share a transformer's parse position.
    pub fn fresh_for_stream(&self) -> Self {
        Self {
            transformers: self
                .transformers
                .iter()
                .map(|transformer| {
                    transformer
                        .fresh_for_stream()
                        .unwrap_or_else(|| transformer.clone())
                })
                .collect(),
        }
    }

    /// Whether any transformer in the chain rejects the whole request on
    /// failure. Callers use this to refuse fallbacks that would return
    /// untransformed content.
    pub fn fail_mode(&self) -> bool {
        self.transformers
            .iter()
            .any(|transformer| transformer.fail_mode())
    }

    /// Name of the first transformer that rejects the whole request on
    /// failure, so a rejected response can name the plugin responsible.
    pub fn fail_mode_plugin(&self) -> Option<String> {
        self.transformers
            .iter()
            .find(|transformer| transformer.fail_mode())
            .map(|transformer| transformer.name().to_string())
    }

    /// Check if the entire chain is a passthrough (all transformers are identity).
    #[allow(dead_code)]
    pub fn is_passthrough(&self, request: &Value) -> bool {
        self.transformers.iter().all(|t| t.is_passthrough(request))
    }

    /// Get the number of transformers in the chain.
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.transformers.len()
    }

    /// Check if the chain is empty.
    pub fn is_empty(&self) -> bool {
        self.transformers.is_empty()
    }
}

impl Default for TransformerChain {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Transformer Registry
// ============================================================================

/// Registry for looking up and creating transformer instances by name.
pub struct TransformerRegistry {
    transformers: HashMap<String, Arc<dyn Transformer>>,
}

/// Built-in transformers that exist only through `create_with_options`, so
/// they are not keys in the registry map but must still be reserved.
const OPTION_ONLY_BUILTINS: &[&str] = &["maxtoken"];

impl TransformerRegistry {
    /// Create a new transformer registry with default transformers registered.
    pub fn new() -> Self {
        let mut registry = Self {
            transformers: HashMap::new(),
        };

        // Register default transformers
        registry.register("anthropic", Arc::new(AnthropicTransformer));
        registry.register(
            "anthropic-to-openai",
            Arc::new(AnthropicToOpenaiTransformer),
        );
        registry.register("deepseek", Arc::new(DeepSeekTransformer));
        registry.register(
            "openai-to-anthropic",
            Arc::new(OpenAiToAnthropicTransformer),
        );
        registry.register("minimax", Arc::new(MinimaxTransformer));
        registry.register("openrouter", Arc::new(OpenRouterTransformer));
        registry.register("tooluse", Arc::new(ToolUseTransformer));
        registry.register("identity", Arc::new(IdentityTransformer));
        registry.register("reasoning", Arc::new(ReasoningTransformer));
        registry.register("enhancetool", Arc::new(EnhanceToolTransformer));
        registry.register("thinktag", Arc::new(ThinkTagTransformer::default()));
        registry.register("longcat-thinking", Arc::new(LongCatThinkingTransformer));
        registry.register("glm", Arc::new(GlmTransformer::default()));
        registry.register("kimi", Arc::new(KimiTransformer));
        registry.register("toolcompress", Arc::new(ToolCompressTransformer::default()));
        registry.register("output_compress", Arc::new(OutputCompressTransformer));

        registry
    }

    /// Create a registry with built-in transformers plus the external
    /// plugins resolved from the `Plugins` config section.
    pub fn new_with_plugins(plugins: &PluginsConfig) -> Self {
        let mut registry = Self::new();
        registry.register_plugins(plugins);
        registry
    }

    /// Register external plugins (config declarations plus drop-in directory
    /// files) into this registry. Built-in transformer names always win over
    /// a plugin of the same name. Returns the registered plugin names.
    pub fn register_plugins(&mut self, plugins: &PluginsConfig) -> Vec<String> {
        let builtins = self.reserved_names();
        let builtin_names: Vec<&str> = builtins.iter().map(String::as_str).collect();
        let resolved = plugin_catalog::resolve_plugins(plugins, &builtin_names);
        let mut registered = Vec::new();
        for plugin in resolved {
            info!(
                name = %plugin.name,
                source = plugin.source.label(),
                command = %plugin.spec.command,
                "registered external transformer plugin"
            );
            self.transformers.insert(
                plugin.name.clone(),
                Arc::new(ExternalTransformer::new(plugin.name.clone(), plugin.spec)),
            );
            registered.push(plugin.name);
        }
        registered
    }

    /// List all registered transformer names (built-ins and plugins).
    pub fn names(&self) -> Vec<String> {
        self.transformers.keys().cloned().collect()
    }

    /// Built-in names that always win over a plugin of the same name.
    ///
    /// Includes the option-only built-ins that `create_with_options` handles
    /// but that are not keys in the transformer map, so the CLI listing and
    /// server registration agree on what is reserved.
    pub fn reserved_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.transformers.keys().cloned().collect();
        names.extend(OPTION_ONLY_BUILTINS.iter().map(|name| name.to_string()));
        names
    }

    /// Register a transformer with a given name.
    pub fn register(&mut self, name: &str, transformer: Arc<dyn Transformer>) {
        self.transformers.insert(name.to_string(), transformer);
    }

    /// Look up a transformer by name. A stateful transformer is returned
    /// with fresh stream state rather than the registry's shared instance.
    pub fn get(&self, name: &str) -> Option<Arc<dyn Transformer>> {
        let transformer = self.transformers.get(name)?;
        Some(
            transformer
                .fresh_for_stream()
                .unwrap_or_else(|| transformer.clone()),
        )
    }

    /// Create a transformer with options.
    ///
    /// Some transformers accept configuration via a JSON options object.
    pub fn create_with_options(&self, name: &str, options: &Value) -> Option<Arc<dyn Transformer>> {
        match self.create_with_options_checked(name, options) {
            Ok(transformer) => transformer,
            Err(message) => {
                tracing::warn!(
                    name = name,
                    error = %message,
                    "invalid transformer options, skipping transformer"
                );
                None
            }
        }
    }

    /// Create a transformer with options, surfacing invalid option values.
    ///
    /// Returns `Err` with a human-readable message when a supplied option is
    /// malformed, out of range, or mutually exclusive with another option.
    pub fn create_with_options_checked(
        &self,
        name: &str,
        options: &Value,
    ) -> Result<Option<Arc<dyn Transformer>>, String> {
        match name {
            "maxtoken" => {
                let transformer = MaxTokenTransformer::from_options(options)?;
                Ok(Some(Arc::new(transformer)))
            }
            "toolcompress" => Ok(Some(Arc::new(ToolCompressTransformer::from_options(
                options,
            )))),
            _ => Ok(self.get(name)),
        }
    }

    /// Build a transformer chain from a list of transformer entries.
    ///
    /// Returns an empty chain if no entries are provided.
    pub fn build_chain(&self, entries: &[TransformerEntry]) -> TransformerChain {
        let mut chain = TransformerChain::new();
        for entry in entries {
            let default_options = || Value::Object(Default::default());
            let transformer = entry
                .options()
                .and_then(|opts| self.create_with_options(entry.name(), opts))
                .or_else(|| self.get(entry.name()))
                .or_else(|| {
                    if entry.options().is_none() && OPTION_ONLY_BUILTINS.contains(&entry.name()) {
                        self.create_with_options(entry.name(), &default_options())
                    } else {
                        None
                    }
                });
            if let Some(transformer) = transformer {
                let transformer = transformer.fresh_for_stream().unwrap_or(transformer);
                chain = chain.with_transformer(transformer);
            } else {
                tracing::warn!(name = entry.name(), "transformer not found, skipping");
            }
        }
        chain
    }

    /// Check if all entries in the list are valid transformers.
    pub fn validate_entries(&self, entries: &[TransformerEntry]) -> Vec<String> {
        let mut errors = Vec::new();
        for entry in entries {
            if self.get(entry.name()).is_none() && !OPTION_ONLY_BUILTINS.contains(&entry.name()) {
                errors.push(format!("Unknown transformer: {}", entry.name()));
            } else if let Some(options) = entry.options() {
                if let Err(message) = self.create_with_options_checked(entry.name(), options) {
                    errors.push(format!(
                        "Invalid options for transformer '{}': {}",
                        entry.name(),
                        message
                    ));
                }
            }
        }
        errors
    }
}

impl Default for TransformerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Helpers
// ============================================================================

/// Simple timestamp-based UUID generation for tool IDs.
/// Uses a simple counter-based approach to avoid external dependencies.
pub(crate) mod uuid_nopanic {
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    pub fn timestamp_ms() -> u64 {
        COUNTER.fetch_add(1, Ordering::Relaxed)
    }
}
