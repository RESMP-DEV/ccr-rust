// SPDX-License-Identifier: AGPL-3.0-or-later
//! MiniMax API transformer for modern MiniMax API.
//!
//! Handles MiniMax-specific request/response transformations:
//! - Request: model-specific handling (M3 / M4 vs M2.x)
//! - Request M3/M4 (Anthropic): inject `thinking: {type: "adaptive"}`
//! - Request M2.x/M3 (OpenAI): inject `reasoning_split: true`
//! - Request: strip Anthropic-specific passthrough fields
//! - Response M2.x: map `reasoning_details` -> `reasoning_content`
//! - Response M3: preserve native `thinking` blocks, handle structured reasoning
//! - Response: convert thinking-only Anthropic responses to text content
//! - Response: pass cache token fields through unmodified (usage recording
//!   sums input and cache activity itself)
//!
//! Model capabilities:
//! - MiniMax-M3: 1M context, multimodal, native Anthropic-style thinking blocks
//! - MiniMax-M4: native Anthropic-style adaptive thinking, model name unchanged
//! - MiniMax-M2.7, M2.5, M2.1: 204K context, reasoning_split format
//! - MiniMax-M2.7-highspeed, M2.5-highspeed: Faster versions of above

use crate::transformer::Transformer;
use anyhow::Result;
use serde_json::Value;
use tracing::trace;

pub(crate) const MINIMAX_M3_1_FLASH: &str = "MiniMax-M3.1-Flash";
const MALFORMED_MINIMAX_PLACEHOLDER: &str = "[MALFORMED_MINIMAX_OUTPUT_REMOVED]";

/// Models that support native Anthropic-style thinking blocks (M3).
/// Entries are stored lowercase because `is_m3_model` lowercases its input first.
const M3_MODELS: &[&str] = &["minimax-m3"];

/// Models that use the reasoning_split format (M2.x)
const M2_MODELS: &[&str] = &[
    "MiniMax-M2.7",
    "MiniMax-M2.7-highspeed",
    "MiniMax-M2.5",
    "MiniMax-M2.5-highspeed",
    "MiniMax-M2.1",
    "MiniMax-M2.1-highspeed",
    "MiniMax-M2",
    "M2-her",
];

/// Check if a model is an M3 model (native Anthropic-style thinking)
pub(crate) fn is_m3_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    M3_MODELS.iter().any(|m| model == *m) || model.starts_with("minimax-m3.")
}

/// True when this provider talks to MiniMax, regardless of how the operator
/// named it. Multi-credential setups use names such as `minimax-anthropic`,
/// `minimax-primary`, or `minimax-work`, and `config.example.json` ships
/// `minimax-anthropic`, so an exact-name match would silently skip MiniMax
/// handling. Callers that resolve configuration or dispatch by provider must
/// share this predicate so they cannot disagree about which providers are
/// MiniMax.
pub(crate) fn is_minimax_provider_name(provider_name: &str, api_base_url: &str) -> bool {
    provider_name.to_ascii_lowercase().contains("minimax")
        || api_base_url.to_ascii_lowercase().contains("minimax")
}

/// Check if a model is an M4 model (native Anthropic-style adaptive thinking).
///
/// Matches `MiniMax-M4` exactly or any `MiniMax-M4.*` revision, case-insensitive
/// and trimmed. Unlike M3, the model name is passed through unchanged.
pub(crate) fn is_m4_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model == "minimax-m4" || model.starts_with("minimax-m4.")
}

/// Normalize Anthropic-style `thinking` for models with native adaptive thinking.
///
/// A missing `thinking` becomes `{type: "adaptive"}`; an `enabled` request
/// (optionally with `budget_tokens`/`display`) is rewritten to adaptive with
/// those fields removed. Any other explicit `type` is left for the provider.
fn normalize_adaptive_thinking(obj: &mut serde_json::Map<String, Value>, model: &str) {
    match obj.get_mut("thinking") {
        None => {
            obj.insert(
                "thinking".to_string(),
                serde_json::json!({"type": "adaptive"}),
            );
            trace!("Injected thinking={{type=adaptive}} for model {}", model);
        }
        Some(thinking) => {
            let should_normalize =
                thinking
                    .get("type")
                    .and_then(Value::as_str)
                    .is_none_or(|kind| {
                        kind == "enabled"
                            || (is_m3_model(model) && kind.eq_ignore_ascii_case("disabled"))
                    });
            if should_normalize {
                if let Some(thinking_obj) = thinking.as_object_mut() {
                    thinking_obj.remove("budget_tokens");
                    thinking_obj.remove("display");
                    thinking_obj.insert("type".to_string(), Value::String("adaptive".to_string()));
                }
            }
        }
    }
}

/// Remove effort spellings MiniMax M3 rejects with error 2013. A client may
/// still send `none`; preserve the request by clamping it to `low`.
fn strip_m3_none_effort(obj: &mut serde_json::Map<String, Value>) {
    if obj
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .is_some_and(|effort| effort.eq_ignore_ascii_case("none"))
    {
        obj.insert(
            "reasoning_effort".to_string(),
            Value::String("low".to_string()),
        );
    }
    if let Some(reasoning) = obj.get_mut("reasoning").and_then(Value::as_object_mut) {
        if reasoning
            .get("effort")
            .and_then(Value::as_str)
            .is_some_and(|effort| effort.eq_ignore_ascii_case("none"))
        {
            reasoning.insert("effort".to_string(), Value::String("low".to_string()));
        }
    }
    if let Some(output_config) = obj.get_mut("output_config").and_then(Value::as_object_mut) {
        if output_config
            .get("effort")
            .and_then(Value::as_str)
            .is_some_and(|effort| effort.eq_ignore_ascii_case("none"))
        {
            output_config.remove("effort");
            if output_config.is_empty() {
                obj.remove("output_config");
            }
        }
    }
}

/// Check if a model is an M2.x model (reasoning_split format)
fn is_m2_model(model: &str) -> bool {
    M2_MODELS.iter().any(|m| model.eq_ignore_ascii_case(m))
}

/// The four observed spellings of the MiniMax provider delimiter.
///
/// The provider emits the delimiter with its zero-width marker (`U+200B`) or
/// without it, and either in the full `]<]...minimax[>[` form or truncated
/// to the `<]...minimax[>[` head. The two marker-less spellings are
/// legitimate text an assistant can write in prose, so presence alone must
/// not decide corruption; see `has_minimax_control_marker`.
const MINIMAX_DELIMITERS: [&str; 4] = [
    "]<]\u{200b}minimax[>[",
    "]<]minimax[>[",
    "<]\u{200b}minimax[>[",
    "<]minimax[>[",
];

/// Tool tags that only count when they carry the zero-width transport marker.
const MINIMAX_TOOL_TAGS: [&str; 2] = ["<\u{200b}tool_call", "<\u{200b}invoke"];

/// Characters that surround a transport artifact rather than prose.
fn is_transport_artifact_char(ch: char) -> bool {
    matches!(
        ch,
        '"' | '\''
            | '\u{201c}'
            | '\u{201d}'
            | '\u{2018}'
            | '\u{2019}'
            | '['
            | ']'
            | '<'
            | '>'
            | '{'
            | '}'
            | '('
            | ')'
            | '\u{0}'
    )
}

/// True when a marker occurrence at `start..end` is transport-shaped rather
/// than prose that merely mentions the marker.
///
/// The marker-less spellings of the provider delimiter are ordinary text an
/// assistant can write ("the delimiter `<]minimax[>[` marks the end of a
/// turn"), so a bare substring match would discard legitimate prose. An
/// occurrence counts as corruption only when the transport shape gives it
/// away: the whole frame is the artifact, the marker carries its zero-width
/// marker, or the occurrence is glued to transport-artifact characters
/// (quotes, brackets, NUL) instead of sitting in prose context. An
/// occurrence inside a backtick code span is documentation, never
/// corruption.
fn occurrence_is_transport_shaped(
    text: &str,
    start: usize,
    end: usize,
    marker: &str,
    all_spans: &[(usize, usize, &str)],
) -> bool {
    // Inside a backtick code span the marker is documentation, not transport.
    if text[..start].matches('`').count() % 2 == 1 {
        return false;
    }
    // The zero-width marker is never produced by ordinary prose.
    if marker.contains('\u{200b}') {
        return true;
    }
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    // The whole frame is the artifact.
    if before.is_none() && after.is_none() {
        return true;
    }
    // Glued to transport-artifact characters (quotes, brackets, NUL) when no
    // alphanumeric prose appears outside any kept marker span (so `"The
    // delimiter is '<]minimax[>['."` survives as prose, whereas two glued
    // artifacts `"\"]<]minimax[>[\" \"]<]minimax[>[\""` still count as
    // transport corruption).
    let glued = before.is_some_and(is_transport_artifact_char)
        || after.is_some_and(is_transport_artifact_char);
    if !glued {
        return false;
    }
    let outside_has_prose = text.char_indices().any(|(idx, ch)| {
        ch.is_alphanumeric() && !all_spans.iter().any(|(s, e, _)| idx >= *s && idx < *e)
    });
    !outside_has_prose
}

/// True when any occurrence of one of `needles` in `text` is
/// transport-shaped.
///
/// Occurrences nested inside a longer occurrence of the same marker (the
/// truncated head inside the full delimiter) are not counted separately: the
/// outer occurrence decides the shape of the artifact.
fn has_transport_shaped_marker(text: &str, needles: &[&str]) -> bool {
    let mut spans: Vec<(usize, usize, &str)> = Vec::new();
    for needle in needles {
        let mut offset = 0usize;
        while let Some(found) = text[offset..].find(needle) {
            let start = offset + found;
            let end = start + needle.len();
            spans.push((start, end, needle));
            offset = end;
        }
    }
    // Longest occurrence first, so nested spans can be dropped.
    spans.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut kept: Vec<(usize, usize, &str)> = Vec::new();
    for span in spans {
        let nested = kept
            .iter()
            .any(|(start, end, _)| span.0 >= *start && span.1 <= *end);
        if !nested {
            kept.push(span);
        }
    }
    kept.iter().any(|(start, end, needle)| {
        occurrence_is_transport_shaped(text, *start, *end, needle, &kept)
    })
}

/// Detect MiniMax transport corruption in visible text.
///
/// The observed corruption is a *transport* signature, not ordinary prose: a
/// quote-only fragment, an embedded NUL, the provider delimiter
/// `]<]minimax[>[` with or without its zero-width marker, and tool tags
/// that MiniMax leaks into visible text with its zero-width marker
/// (`<\u{200b}tool_call>`) or with injected attributes
/// (`<invoke name="write">`). Detection deliberately requires one of
/// those exact shapes so a legitimate answer that merely documents
/// `<invoke name="write">` or shows a plain `<tool_call>` example is not
/// discarded; an exact-string match alone cannot express that, so the tool-tag
/// patterns below are matched with the zero-width marker or the attribute
/// form, while the provider delimiter is matched in all four observed
/// spellings (with and without the zero-width marker, in the full and in the
/// truncated head form) and only counts when it is transport-shaped.
fn has_minimax_control_marker(text: &str) -> bool {
    // Binary artifacts are unambiguous.
    if text.contains('\u{0}') {
        return true;
    }
    // Provider delimiter, in every observed spelling. Only transport-shaped
    // occurrences count; prose that mentions the delimiter is preserved.
    if has_transport_shaped_marker(text, &MINIMAX_DELIMITERS) {
        return true;
    }
    // Tool tags only count when they carry the zero-width transport marker.
    // MiniMax inserts U+200B directly after the opening angle bracket.
    if has_transport_shaped_marker(text, &MINIMAX_TOOL_TAGS) {
        return true;
    }
    false
}

fn is_malformed_minimax_text(text: &str) -> bool {
    let trimmed = text.trim();
    // Empty text is not itself corruption. Empty blocks are only removed
    // because they carry nothing; an empty assistant turn never reaches here
    // as a replacement candidate.
    let has_quote = trimmed
        .chars()
        .any(|ch| matches!(ch, '"' | '“' | '”' | '\'' | '‘' | '’'));
    let quote_only = has_quote
        && trimmed
            .chars()
            .all(|ch| ch.is_whitespace() || matches!(ch, '"' | '“' | '”' | '\'' | '‘' | '’'));
    quote_only || has_minimax_control_marker(trimmed)
}

fn strip_trailing_quote_artifact(text: &str) -> String {
    let core = text.trim_end_matches(|ch: char| {
        ch.is_whitespace() || matches!(ch, '"' | '“' | '”' | '\'' | '‘' | '’')
    });
    // `core` is produced by trimming a suffix off `text`, so it is always a
    // prefix of `text` and `core.len()` is a valid char boundary.
    let removed_quotes = text[core.len()..]
        .chars()
        .filter(|ch| matches!(ch, '"' | '“' | '”' | '\'' | '‘' | '’'))
        .count();
    if removed_quotes >= 2 {
        core.to_string()
    } else {
        text.to_string()
    }
}

fn has_text_block(blocks: &[Value]) -> bool {
    blocks
        .iter()
        .any(|block| block.get("type").and_then(Value::as_str) == Some("text"))
}

/// A surviving `tool_use` block already gives the turn a valid shape, so the
/// malformed-text placeholder is only needed when nothing usable remains.
fn needs_placeholder(blocks: &[Value], removed: bool) -> bool {
    removed
        && !has_text_block(blocks)
        && !blocks
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
}

fn sanitize_assistant_history(request: &mut Value) {
    let Some(messages) = request.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };

    for message in messages {
        if message
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|role| !role.eq_ignore_ascii_case("assistant"))
        {
            continue;
        }

        match message.get_mut("content") {
            Some(Value::Array(blocks)) => {
                let mut sanitized = Vec::with_capacity(blocks.len());
                let mut removed = false;
                for block in blocks.iter() {
                    let text = block.get("text").and_then(Value::as_str);
                    if block.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(text) = text {
                            if is_malformed_minimax_text(text) {
                                removed = true;
                                continue;
                            }
                            let clean = strip_trailing_quote_artifact(text);
                            if clean != text {
                                let mut clean_block = block.clone();
                                clean_block["text"] = Value::String(clean);
                                sanitized.push(clean_block);
                                continue;
                            }
                        }
                    }
                    sanitized.push(block.clone());
                }
                if needs_placeholder(&sanitized, removed) {
                    sanitized.insert(
                        0,
                        serde_json::json!({
                            "type": "text",
                            "text": MALFORMED_MINIMAX_PLACEHOLDER
                        }),
                    );
                }
                *blocks = sanitized;
            }
            Some(content @ Value::String(_)) => {
                let text = content.as_str().unwrap_or_default();
                if is_malformed_minimax_text(text) {
                    *content = Value::String(MALFORMED_MINIMAX_PLACEHOLDER.to_string());
                } else {
                    let clean = strip_trailing_quote_artifact(text);
                    if clean != text {
                        *content = Value::String(clean);
                    }
                }
            }
            _ => {}
        }
    }
}

fn sanitize_stream_delta(response: &mut Value) {
    if response.get("type").and_then(Value::as_str) != Some("content_block_delta") {
        return;
    }
    let Some(delta) = response.get_mut("delta") else {
        return;
    };
    if delta.get("type").and_then(Value::as_str) != Some("text_delta") {
        return;
    }
    let Some(text) = delta.get("text").and_then(Value::as_str) else {
        return;
    };
    // Individual deltas are fragments of a longer stream, so a whitespace-only
    // or quote-only delta is legitimate. Only strip confirmed transport
    // corruption here; a truncated artifact span such as `"]<]...minimax[>[`
    // still contains its marker and is cleared, while ordinary spaces and
    // quotation marks survive untouched.
    //
    // Per-frame contract: this transformer is stateless. The `Transformer`
    // trait hands over one frame at a time and carries no state between
    // calls, so detection is per frame. A provider delimiter split across
    // two consecutive deltas is therefore not recognised, and both halves
    // reach the client as ordinary text. Recognising that case would need
    // per-stream state that the trait does not offer.
    let clean = if has_minimax_control_marker(text) {
        String::new()
    } else {
        text.to_string()
    };
    if clean != text {
        delta["text"] = Value::String(clean);
    }
}

fn sanitize_response_content(response: &mut Value) {
    let Some(content) = response.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    let mut sanitized = Vec::with_capacity(content.len());
    let mut removed = false;
    for block in content.iter() {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                if is_malformed_minimax_text(text) {
                    removed = true;
                    continue;
                }
                let clean = strip_trailing_quote_artifact(text);
                if clean != text {
                    let mut clean_block = block.clone();
                    clean_block["text"] = Value::String(clean);
                    sanitized.push(clean_block);
                    continue;
                }
            }
        }
        sanitized.push(block.clone());
    }
    if needs_placeholder(&sanitized, removed) {
        sanitized.insert(
            0,
            serde_json::json!({
                "type": "text",
                "text": MALFORMED_MINIMAX_PLACEHOLDER
            }),
        );
    }
    *content = sanitized;
}

fn sanitize_response_text(response: &mut Value) {
    // Anthropic SSE applies the transformer to each frame, so text deltas need
    // the same artifact treatment as complete content arrays. Handle deltas
    // before checking for `content`, which delta frames intentionally do not
    // carry.
    sanitize_stream_delta(response);
    sanitize_response_content(response);
}

#[derive(Debug, Clone)]
pub struct MinimaxTransformer;

impl Transformer for MinimaxTransformer {
    fn name(&self) -> &str {
        "minimax"
    }

    fn transform_request(&self, mut request: Value) -> Result<Value> {
        let Some(obj) = request.as_object_mut() else {
            return Ok(request);
        };

        // Clone model name to avoid borrow issues during mutation
        let model = obj
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string();
        if is_m3_model(&model) {
            obj.insert(
                "model".to_string(),
                Value::String(MINIMAX_M3_1_FLASH.to_string()),
            );
        }

        if is_m3_model(&model) {
            // M3 uses native Anthropic-style thinking. M3.1 always thinks and
            // accepts adaptive mode; normalize the common Anthropic `enabled`
            // spelling and clamp rejected `disabled` / effort `none` requests.
            // Every M3-family name above is canonicalized to M3.1 Flash.
            normalize_adaptive_thinking(obj, &model);
            strip_m3_none_effort(obj);
        } else if is_m4_model(&model) {
            // M4 uses the same native Anthropic-style adaptive thinking as M3,
            // without reasoning_split and without rewriting the model name.
            normalize_adaptive_thinking(obj, &model);
        } else if is_m2_model(&model) {
            // M2.x uses reasoning_split for OpenAI format
            // Enable reasoning_split for structured reasoning output
            obj.insert("reasoning_split".to_string(), Value::Bool(true));
            trace!("Injected reasoning_split=true for M2 model {}", model);
        } else {
            // Unknown model - apply both for compatibility
            if !obj.contains_key("thinking") {
                obj.insert(
                    "thinking".to_string(),
                    serde_json::json!({"type": "adaptive"}),
                );
            }
            obj.insert("reasoning_split".to_string(), Value::Bool(true));
            trace!(
                "Applied both thinking and reasoning_split for unknown model {}",
                model
            );
        }

        // Strip Anthropic-specific passthrough fields if present
        obj.remove("anthropic-beta");
        obj.remove("anthropic-version");
        obj.remove("anthropic_version");

        sanitize_assistant_history(&mut request);

        trace!("MiniMax request transformed for model {}", model);
        Ok(request)
    }

    fn transform_response(&self, mut response: Value) -> Result<Value> {
        sanitize_response_text(&mut response);

        // Map reasoning_details -> reasoning_content in choices (OpenAI format for M2.x)
        if let Some(choices) = response.get_mut("choices") {
            if let Some(choices_array) = choices.as_array_mut() {
                for choice in choices_array {
                    // Handle message (non-streaming)
                    if let Some(message) = choice.get_mut("message") {
                        if let Some(obj) = message.as_object_mut() {
                            // M2.x returns reasoning_details
                            if let Some(reasoning) = obj.remove("reasoning_details") {
                                obj.insert("reasoning_content".to_string(), reasoning);
                            }
                            // M3 OpenAI format may return structured reasoning_content array
                            if let Some(reasoning_val) = obj.get("reasoning_content") {
                                if let Some(reasoning_arr) = reasoning_val.as_array() {
                                    // Extract text from structured reasoning array
                                    let reasoning_text: Vec<String> = reasoning_arr
                                        .iter()
                                        .filter_map(|item| {
                                            item.get("text")
                                                .and_then(|t| t.as_str())
                                                .map(|s| s.to_string())
                                        })
                                        .collect();
                                    if !reasoning_text.is_empty() {
                                        obj.insert(
                                            "reasoning_content".to_string(),
                                            Value::String(reasoning_text.join("\n\n")),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    // Handle delta (streaming)
                    if let Some(delta) = choice.get_mut("delta") {
                        if let Some(obj) = delta.as_object_mut() {
                            if let Some(reasoning) = obj.remove("reasoning_details") {
                                obj.insert("reasoning_content".to_string(), reasoning);
                            }
                            // Handle structured reasoning in streaming delta
                            if let Some(reasoning_val) = obj.get("reasoning_content") {
                                if let Some(reasoning_arr) = reasoning_val.as_array() {
                                    let reasoning_text: Vec<String> = reasoning_arr
                                        .iter()
                                        .filter_map(|item| {
                                            item.get("text")
                                                .and_then(|t| t.as_str())
                                                .map(|s| s.to_string())
                                        })
                                        .collect();
                                    if !reasoning_text.is_empty() {
                                        obj.insert(
                                            "reasoning_content".to_string(),
                                            Value::String(reasoning_text.join("\n\n")),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Usage passes through untouched: MiniMax reports cached tokens in
        // canonical Anthropic shape (`input_tokens` excludes cache activity),
        // and usage recording sums input plus cache reads and writes itself.
        // Folding the cache fields into `input_tokens` here would double-count
        // the cached share in /v1/usage and break the wire contract for
        // clients that sum the fields.
        trace!("MiniMax response transformed");
        Ok(response)
    }
}

#[cfg(test)]
#[path = "minimax_tests.rs"]
mod tests;
