// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use axum::http::HeaderValue;
use serde_json::json;

fn anthropic_request(last_message: Value) -> AnthropicRequest {
    AnthropicRequest {
        model: "claude-sonnet-4-6".to_string(),
        messages: vec![serde_json::from_value(last_message).expect("valid message")],
        system: None,
        max_tokens: None,
        temperature: None,
        stream: None,
        tools: None,
        thinking: None,
        output_config: None,
        extra: Default::default(),
    }
}

#[test]
fn codex_turn_metadata_header_marks_compaction() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_str(&json!({"request_kind": "compaction"}).to_string()).unwrap(),
    );

    assert_eq!(
        detect_compaction(
            &headers,
            &anthropic_request(json!({"role": "user", "content": "ordinary"})),
            &InboundPassthrough::default(),
        ),
        CompactionKind::Codex
    );
}

#[test]
fn codex_native_body_metadata_marks_compaction_without_header() {
    let passthrough = InboundPassthrough {
        openai_chat: None,
        native_responses: Some(json!({
            "model": "gpt-5",
            "input": [],
            "client_metadata": {
                "x-codex-turn-metadata": json!({
                    "request_kind": "compaction",
                    "compaction": {"trigger": "auto"}
                })
                .to_string()
            }
        })),
    };

    assert_eq!(
        detect_compaction(
            &HeaderMap::new(),
            &anthropic_request(json!({"role": "user", "content": "ordinary"})),
            &passthrough,
        ),
        CompactionKind::Codex
    );
}

#[test]
fn ordinary_or_malformed_codex_metadata_does_not_mark_compaction() {
    let ordinary = detect_compaction(
        &HeaderMap::new(),
        &anthropic_request(json!({"role": "user", "content": "ordinary"})),
        &InboundPassthrough {
            openai_chat: None,
            native_responses: Some(json!({
                "model": "gpt-5",
                "input": [],
                "client_metadata": {
                    "x-codex-turn-metadata": json!({"request_kind": "turn"}).to_string()
                }
            })),
        },
    );
    assert_eq!(ordinary, CompactionKind::None);

    let mut malformed = HeaderMap::new();
    malformed.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_static("{not json"),
    );
    assert_eq!(
        detect_compaction(
            &malformed,
            &anthropic_request(json!({"role": "user", "content": "ordinary"})),
            &InboundPassthrough::default(),
        ),
        CompactionKind::None
    );
}

#[test]
fn claude_compaction_prompt_in_final_user_message_marks_compaction() {
    for (label, content) in [
        (
            "string",
            json!("Your task is to create a detailed summary of the conversation so far, including all requests."),
        ),
        (
            "text-block-lean",
            json!([{"type": "text", "text": "This conversation is being compacted. Your reply replaces everything above: the next context window opens with what you write."}]),
        ),
        (
            "text-block-short",
            json!([{"type": "text", "text": "Summarize the transcript inside <summary></summary> tags."}]),
        ),
    ] {
        let kind = detect_compaction(
            &HeaderMap::new(),
            &anthropic_request(json!({"role": "user", "content": content})),
            &InboundPassthrough::default(),
        );
        assert_eq!(kind, CompactionKind::ClaudeCode, "{label}: {content}");
    }
}

#[test]
fn array_text_block_content_is_inspected_directly() {
    let content = json!([{
        "type": "text",
        "text": "This conversation is being compacted. Your reply replaces everything above: the next context window opens with what you write."
    }]);
    assert!(content_starts_with_compaction_prompt(&content));

    let request = anthropic_request(json!({"role": "user", "content": content.clone()}));
    assert_eq!(request.messages[0].content, content);
    assert!(content_starts_with_compaction_prompt(
        &request.messages[0].content
    ));
}

#[test]
fn claude_prompt_must_be_in_final_user_message() {
    let mut request = anthropic_request(json!({
        "role": "assistant",
        "content": "Your task is to create a detailed summary of the conversation so far,"
    }));
    assert_eq!(
        detect_compaction(&HeaderMap::new(), &request, &InboundPassthrough::default(),),
        CompactionKind::None
    );

    request.messages[0].role = "user".to_string();
    request.messages.push(
        serde_json::from_value(json!({"role": "user", "content": "ordinary follow-up"})).unwrap(),
    );
    assert_eq!(
        detect_compaction(&HeaderMap::new(), &request, &InboundPassthrough::default(),),
        CompactionKind::None
    );
}

#[test]
fn ordinary_user_turn_is_not_compaction() {
    assert_eq!(
        detect_compaction(
            &HeaderMap::new(),
            &anthropic_request(json!({"role": "user", "content": "Analyze this architecture"})),
            &InboundPassthrough::default(),
        ),
        CompactionKind::None
    );
}
