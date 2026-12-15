// SPDX-License-Identifier: AGPL-3.0-or-later

use super::types::OpenAIUsage;
use serde_json::Value;

/// Reasoning tokens reported inside an OpenAI-style usage object.
///
/// The value lives under `completion_tokens_details.reasoning_tokens` and is a
/// labeled subset of `completion_tokens`, never an addition to it.
pub fn openai_reasoning_tokens(usage: &OpenAIUsage) -> u64 {
    usage
        .completion_tokens_details
        .as_ref()
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_default()
}

/// Reasoning tokens reported inside an Anthropic usage object.
///
/// Anthropic reports them beside `output_tokens`; like the OpenAI form, they
/// are a labeled subset of output and are never added to it.
pub fn anthropic_reasoning_tokens(usage: &Value) -> u64 {
    usage
        .get("reasoning_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Reasoning tokens arrive under `completion_tokens_details` and are a
    /// labeled subset of the completion tokens.
    #[test]
    fn openai_reasoning_tokens_are_read_from_completion_details() {
        let usage = OpenAIUsage {
            prompt_tokens: 10,
            completion_tokens: 20,
            prompt_tokens_details: None,
            completion_tokens_details: Some(json!({"reasoning_tokens": 7})),
        };
        assert_eq!(openai_reasoning_tokens(&usage), 7);

        let without_details = OpenAIUsage::default();
        assert_eq!(openai_reasoning_tokens(&without_details), 0);
    }
}
