// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{map_openai_usage_to_responses_usage, ResponseOutputItemIdentity};

fn append_event(output: &mut String, event_type: &str, event: serde_json::Value) {
    output.push_str("event: ");
    output.push_str(event_type);
    output.push_str("\ndata: ");
    output.push_str(&event.to_string());
    output.push_str("\n\n");
}

fn event_with_identity(
    event_type: &str,
    identity: &ResponseOutputItemIdentity,
) -> Option<serde_json::Value> {
    let content_index = identity.content_index?;
    let mut event = serde_json::json!({
        "type": event_type,
        "output_index": identity.output_index,
        "content_index": content_index
    });
    if let Some(item_id) = &identity.item_id {
        event["item_id"] = serde_json::Value::String(item_id.clone());
    }
    Some(event)
}

fn content_part(content_type: &str, content: &str) -> serde_json::Value {
    match content_type {
        "refusal" => serde_json::json!({"type": "refusal", "refusal": content}),
        _ => serde_json::json!({
            "type": "output_text",
            "text": content,
            "annotations": []
        }),
    }
}

pub(super) fn append_content_part_added(
    output: &mut String,
    identity: &ResponseOutputItemIdentity,
    content_type: &str,
) {
    let Some(mut event) = event_with_identity("response.content_part.added", identity) else {
        return;
    };
    event["part"] = content_part(content_type, "");
    append_event(output, "response.content_part.added", event);
}

pub(super) fn append_content_part_done(
    output: &mut String,
    identity: &ResponseOutputItemIdentity,
    content_type: &str,
    content: &str,
    preserved_part: Option<&serde_json::Value>,
) {
    let (delta_done_type, value_key) = match content_type {
        "refusal" => ("response.refusal.done", "refusal"),
        _ => ("response.output_text.done", "text"),
    };
    let completed_content = preserved_part
        .and_then(|part| part.get(value_key))
        .and_then(|value| value.as_str())
        .unwrap_or(content);
    if let Some(mut event) = event_with_identity(delta_done_type, identity) {
        event[value_key] = serde_json::Value::String(completed_content.to_string());
        append_event(output, delta_done_type, event);
    }

    if let Some(mut event) = event_with_identity("response.content_part.done", identity) {
        event["part"] = preserved_part
            .cloned()
            .unwrap_or_else(|| content_part(content_type, completed_content));
        append_event(output, "response.content_part.done", event);
    }
}

pub(super) fn append_output_item_done(
    output: &mut String,
    output_index: usize,
    item: &serde_json::Value,
) {
    append_event(
        output,
        "response.output_item.done",
        serde_json::json!({
            "type": "response.output_item.done",
            "output_index": output_index,
            "item": item
        }),
    );
}

pub(super) fn anthropic_usage_to_responses_usage(usage: &serde_json::Value) -> serde_json::Value {
    // Anthropic reports `input_tokens` as ONLY the uncached prompt tokens;
    // cache reads and cache creations are separate buckets that Responses
    // clients expect to be included in `input_tokens`/`total_tokens`.
    let uncached_input = usage
        .get("input_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let output_tokens = usage
        .get("output_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let cache_read = usage
        .get("cache_read_input_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let cache_creation = usage
        .get("cache_creation_input_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let reasoning_tokens = usage
        .get("reasoning_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let total_input = uncached_input
        .saturating_add(cache_read)
        .saturating_add(cache_creation);
    let mut responses_usage = map_openai_usage_to_responses_usage(&serde_json::json!({
        "prompt_tokens": total_input,
        "completion_tokens": output_tokens,
        "total_tokens": total_input.saturating_add(output_tokens),
        "prompt_tokens_details": {"cached_tokens": cache_read},
        "completion_tokens_details": {"reasoning_tokens": reasoning_tokens}
    }));
    // Responses has no cache-creation bucket; carry it so a later
    // `message_delta` (which only reports output tokens) can preserve it.
    if cache_creation > 0 {
        responses_usage["cache_creation_input_tokens"] = serde_json::json!(cache_creation);
    }
    responses_usage
}

/// Merge an Anthropic-format `update` (e.g. `message_delta` usage) into a
/// Responses-format `current` (from `message_start`).
///
/// `current["input_tokens"]` is the total prompt tokens (uncached + cache
/// read + cache creation), so the Anthropic buckets are recovered from it
/// before merging. Buckets missing from `update` fall back to `current`, so an
/// output-only delta leaves the prompt side untouched (no double counting).
pub(super) fn merge_anthropic_usage(
    current: &serde_json::Value,
    update: &serde_json::Value,
) -> serde_json::Value {
    let current_cache_read = current
        .get("input_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let current_cache_creation = current
        .get("cache_creation_input_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let current_uncached_input = current
        .get("input_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(0)
        .saturating_sub(current_cache_read)
        .saturating_sub(current_cache_creation);
    let uncached_input = update
        .get("input_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(current_uncached_input);
    let cache_creation = update
        .get("cache_creation_input_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(current_cache_creation);
    let output_tokens = update
        .get("output_tokens")
        .and_then(|value| value.as_u64())
        .or_else(|| {
            current
                .get("output_tokens")
                .and_then(|value| value.as_u64())
        })
        .unwrap_or(0);
    let cache_read = update
        .get("cache_read_input_tokens")
        .and_then(|value| value.as_u64())
        .unwrap_or(current_cache_read);
    let reasoning_tokens = update
        .get("reasoning_tokens")
        .and_then(|value| value.as_u64())
        .or_else(|| {
            current
                .get("output_tokens_details")
                .and_then(|details| details.get("reasoning_tokens"))
                .and_then(|value| value.as_u64())
        })
        .unwrap_or(0);
    anthropic_usage_to_responses_usage(&serde_json::json!({
        "input_tokens": uncached_input,
        "output_tokens": output_tokens,
        "cache_read_input_tokens": cache_read,
        "cache_creation_input_tokens": cache_creation,
        "reasoning_tokens": reasoning_tokens
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u64_at(value: &serde_json::Value, pointer: &str) -> u64 {
        value
            .pointer(pointer)
            .and_then(|v| v.as_u64())
            .unwrap_or_else(|| panic!("missing u64 at {pointer} in {value}"))
    }

    #[test]
    fn anthropic_usage_counts_all_input_buckets() {
        let usage = anthropic_usage_to_responses_usage(&serde_json::json!({
            "input_tokens": 1000,
            "cache_read_input_tokens": 140000,
            "cache_creation_input_tokens": 3193,
            "output_tokens": 500,
            "reasoning_tokens": 200
        }));

        // input_tokens == uncached + cache_read + cache_creation
        assert_eq!(u64_at(&usage, "/input_tokens"), 144_193);
        assert_eq!(
            u64_at(&usage, "/input_tokens_details/cached_tokens"),
            140_000
        );
        assert_eq!(u64_at(&usage, "/output_tokens"), 500);
        assert_eq!(
            u64_at(&usage, "/output_tokens_details/reasoning_tokens"),
            200
        );
        // total_tokens == input_tokens + output_tokens
        assert_eq!(u64_at(&usage, "/total_tokens"), 144_693);
        assert_eq!(u64_at(&usage, "/cache_creation_input_tokens"), 3193);
    }

    #[test]
    fn anthropic_usage_without_cache_buckets_is_unchanged() {
        let usage = anthropic_usage_to_responses_usage(&serde_json::json!({"input_tokens": 3}));
        assert_eq!(u64_at(&usage, "/input_tokens"), 3);
        assert_eq!(u64_at(&usage, "/total_tokens"), 3);
        assert_eq!(u64_at(&usage, "/input_tokens_details/cached_tokens"), 0);
        assert!(usage.get("cache_creation_input_tokens").is_none());
    }

    #[test]
    fn anthropic_usage_saturates_on_overflow() {
        let usage = anthropic_usage_to_responses_usage(&serde_json::json!({
            "input_tokens": u64::MAX,
            "cache_read_input_tokens": 10
        }));
        assert_eq!(u64_at(&usage, "/input_tokens"), u64::MAX);
        assert_eq!(u64_at(&usage, "/total_tokens"), u64::MAX);
    }

    #[test]
    fn merge_output_only_delta_preserves_prompt_buckets() {
        let start = anthropic_usage_to_responses_usage(&serde_json::json!({
            "input_tokens": 1000,
            "cache_read_input_tokens": 140000,
            "cache_creation_input_tokens": 3193,
            "output_tokens": 2
        }));
        let merged = merge_anthropic_usage(&start, &serde_json::json!({"output_tokens": 84}));

        // No double counting of cached tokens, cache creation preserved.
        assert_eq!(u64_at(&merged, "/input_tokens"), 144_193);
        assert_eq!(
            u64_at(&merged, "/input_tokens_details/cached_tokens"),
            140_000
        );
        assert_eq!(u64_at(&merged, "/cache_creation_input_tokens"), 3193);
        assert_eq!(u64_at(&merged, "/output_tokens"), 84);
        assert_eq!(u64_at(&merged, "/total_tokens"), 144_277);
    }

    #[test]
    fn merge_is_idempotent_when_delta_has_no_new_fields() {
        let start = anthropic_usage_to_responses_usage(&serde_json::json!({
            "input_tokens": 1000,
            "cache_read_input_tokens": 140000,
            "cache_creation_input_tokens": 3193,
            "output_tokens": 84
        }));
        let merged = merge_anthropic_usage(&start, &serde_json::json!({}));
        assert_eq!(merged, start);
    }

    #[test]
    fn merge_delta_reasoning_tokens_keeps_prompt_side() {
        let start = anthropic_usage_to_responses_usage(&serde_json::json!({
            "input_tokens": 10,
            "cache_read_input_tokens": 20,
            "output_tokens": 1
        }));
        let merged = merge_anthropic_usage(
            &start,
            &serde_json::json!({"output_tokens": 5, "reasoning_tokens": 4}),
        );
        assert_eq!(u64_at(&merged, "/input_tokens"), 30);
        assert_eq!(u64_at(&merged, "/output_tokens"), 5);
        assert_eq!(
            u64_at(&merged, "/output_tokens_details/reasoning_tokens"),
            4
        );
        assert_eq!(u64_at(&merged, "/total_tokens"), 35);
    }

    #[test]
    fn merge_delta_with_input_buckets_recomputes_total() {
        let start = anthropic_usage_to_responses_usage(&serde_json::json!({
            "input_tokens": 1000,
            "cache_read_input_tokens": 140000,
            "cache_creation_input_tokens": 3193,
            "output_tokens": 2
        }));

        // Only cache_read supplied: uncached and creation fall back to current.
        let merged =
            merge_anthropic_usage(&start, &serde_json::json!({"cache_read_input_tokens": 0}));
        assert_eq!(u64_at(&merged, "/input_tokens"), 4_193);
        assert_eq!(u64_at(&merged, "/input_tokens_details/cached_tokens"), 0);
        assert_eq!(u64_at(&merged, "/cache_creation_input_tokens"), 3193);
        assert_eq!(u64_at(&merged, "/total_tokens"), 4_195);

        // Full input-side update replaces every bucket.
        let merged = merge_anthropic_usage(
            &start,
            &serde_json::json!({
                "input_tokens": 7,
                "cache_read_input_tokens": 50,
                "cache_creation_input_tokens": 3,
                "output_tokens": 9
            }),
        );
        assert_eq!(u64_at(&merged, "/input_tokens"), 60);
        assert_eq!(u64_at(&merged, "/total_tokens"), 69);
    }

    #[test]
    fn merge_into_default_responses_usage_does_not_invent_prompt_tokens() {
        let empty = map_openai_usage_to_responses_usage(&serde_json::json!({}));
        let merged = merge_anthropic_usage(&empty, &serde_json::json!({"output_tokens": 84}));
        assert_eq!(u64_at(&merged, "/input_tokens"), 0);
        assert_eq!(u64_at(&merged, "/total_tokens"), 84);
    }
}
