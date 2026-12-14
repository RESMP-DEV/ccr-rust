// SPDX-License-Identifier: AGPL-3.0-or-later

//! Best-effort detection of client context-compaction requests.
//!
//! Compaction is a lossy handoff, not an ordinary user turn.  Codex tags the
//! request explicitly in its turn metadata; Claude Code instead sends a
//! summarisation prompt as the final user message.  The classifier is
//! deliberately narrow: a false positive only lowers reasoning effort, while
//! a false negative preserves the client's requested effort.

use axum::http::HeaderMap;
use serde_json::Value;

use super::types::{AnthropicRequest, InboundPassthrough};

const CODEX_TURN_METADATA_HEADER: &str = "x-codex-turn-metadata";
const CODEX_TURN_METADATA_KEY: &str = "x-codex-turn-metadata";

const CLAUDE_COMPACTION_PREFIXES: [&str; 4] = [
    "Your task is to create a detailed summary of the conversation so far,",
    "This conversation is being compacted. Your reply replaces everything above:",
    "Summarize the transcript inside <summary></summary> tags.",
    "Your task is to create a detailed summary of the RECENT portion of the conversation",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompactionKind {
    None,
    Codex,
    ClaudeCode,
}

impl CompactionKind {
    pub(super) fn is_compaction(self) -> bool {
        !matches!(self, Self::None)
    }

    pub(super) fn as_label(self) -> &'static str {
        match self {
            Self::None => "normal",
            Self::Codex => "codex_compaction",
            Self::ClaudeCode => "claude_compaction",
        }
    }
}

/// Classify one inbound request.  Header metadata is checked before body
/// `client_metadata` because the direct compatibility header is the bounded
/// form Codex emits for HTTP callers.
pub(super) fn detect_compaction(
    headers: &HeaderMap,
    request: &AnthropicRequest,
    passthrough: &InboundPassthrough,
) -> CompactionKind {
    let header_compaction = headers
        .get(CODEX_TURN_METADATA_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(metadata_marks_compaction);

    let body_compaction = passthrough
        .native_responses
        .as_ref()
        .and_then(|body| body.get("client_metadata"))
        .and_then(|metadata| metadata.get(CODEX_TURN_METADATA_KEY))
        .is_some_and(metadata_value_marks_compaction);

    if header_compaction || body_compaction {
        CompactionKind::Codex
    } else if has_claude_compaction_prompt(request) {
        CompactionKind::ClaudeCode
    } else {
        CompactionKind::None
    }
}

fn metadata_value_marks_compaction(value: &Value) -> bool {
    match value {
        Value::String(raw) => metadata_marks_compaction(raw),
        Value::Object(_) => metadata_object_marks_compaction(value),
        _ => false,
    }
}

fn metadata_marks_compaction(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw)
        .ok()
        .is_some_and(|metadata| metadata_object_marks_compaction(&metadata))
}

fn metadata_object_marks_compaction(metadata: &Value) -> bool {
    metadata
        .get("request_kind")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("compaction"))
}

fn has_claude_compaction_prompt(request: &AnthropicRequest) -> bool {
    let Some(last) = request.messages.last() else {
        return false;
    };
    if !matches!(last.role.as_str(), "user" | "human") {
        return false;
    }
    content_starts_with_compaction_prompt(&last.content)
}

fn content_starts_with_compaction_prompt(content: &Value) -> bool {
    match content {
        Value::String(text) => text_starts_with_compaction_prompt(text),
        Value::Array(blocks) => blocks.iter().any(|block| {
            block
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("text"))
                && block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(text_starts_with_compaction_prompt)
        }),
        _ => false,
    }
}

fn text_starts_with_compaction_prompt(text: &str) -> bool {
    let trimmed = text.trim_start();
    CLAUDE_COMPACTION_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

#[cfg(test)]
#[path = "compaction_tests.rs"]
mod tests;
