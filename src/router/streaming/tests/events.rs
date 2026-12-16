// SPDX-License-Identifier: AGPL-3.0-or-later
//! Pseudo-streaming event emission tests.

use super::super::anthropic::emit_anthropic_sse_events;
use super::*;

#[test]
fn test_emit_anthropic_sse_events_tool_use() {
    let resp = AnthropicResponse {
        id: "msg_test".to_string(),
        response_type: "message".to_string(),
        role: "assistant".to_string(),
        content: vec![
            AnthropicContentBlock::Text {
                text: " ".to_string(),
            },
            AnthropicContentBlock::ToolUse {
                id: "toolu_123".to_string(),
                name: "Read".to_string(),
                input: serde_json::json!({"file_path": "/tmp/test.py"}),
            },
        ],
        model: "kimi-k2.5".to_string(),
        stop_reason: Some("tool_use".to_string()),
        usage: AnthropicUsage {
            input_tokens: 100,
            output_tokens: 20,
            ..Default::default()
        },
        reasoning_content: None,
        refusal: None,
        response_status: None,
        incomplete_details: None,
    };

    let events = emit_anthropic_sse_events(&resp, true);
    let joined = events.join("");

    // Must contain message_start
    assert!(joined.contains("message_start"), "missing message_start");
    // Must contain the text block
    assert!(joined.contains("text_delta"), "missing text_delta");
    // Must contain tool_use content_block_start
    assert!(
        joined.contains("\"type\":\"tool_use\""),
        "missing tool_use block"
    );
    assert!(joined.contains("\"name\":\"Read\""), "missing tool name");
    assert!(joined.contains("\"id\":\"toolu_123\""), "missing tool id");
    // Must contain tool input as input_json_delta
    assert!(
        joined.contains("input_json_delta"),
        "missing input_json_delta"
    );
    assert!(joined.contains("file_path"), "missing tool input content");
    // Must contain stop_reason
    assert!(
        joined.contains("\"stop_reason\":\"tool_use\""),
        "missing stop_reason"
    );
    // Must have message_stop
    assert!(joined.contains("message_stop"), "missing message_stop");
}

#[test]
fn test_emit_anthropic_sse_events_cache_usage() {
    let resp = AnthropicResponse {
        id: "msg_test".to_string(),
        response_type: "message".to_string(),
        role: "assistant".to_string(),
        content: vec![AnthropicContentBlock::Text {
            text: "ok".to_string(),
        }],
        model: "test-model".to_string(),
        stop_reason: Some("end_turn".to_string()),
        usage: AnthropicUsage {
            input_tokens: 100,
            output_tokens: 20,
            cache_read_input_tokens: Some(60),
            cache_creation_input_tokens: Some(30),
            ..Default::default()
        },
        reasoning_content: None,
        refusal: None,
        response_status: None,
        incomplete_details: None,
    };

    let events = emit_anthropic_sse_events(&resp, true);
    let start_usage = events
        .iter()
        .filter_map(|event| event.lines().find_map(|line| line.strip_prefix("data: ")))
        .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .find(|event| event["type"] == "message_start")
        .map(|event| event["message"]["usage"].clone())
        .expect("message_start should carry usage");

    assert_eq!(start_usage["input_tokens"], 100);
    assert_eq!(start_usage["cache_read_input_tokens"], 60);
    assert_eq!(start_usage["cache_creation_input_tokens"], 30);
}

#[test]
fn test_emit_anthropic_sse_events_thinking() {
    let resp = AnthropicResponse {
        id: "msg_think".to_string(),
        response_type: "message".to_string(),
        role: "assistant".to_string(),
        content: vec![
            AnthropicContentBlock::Thinking {
                thinking: "Let me analyze this...".to_string(),
                signature: "sig123".to_string(),
            },
            AnthropicContentBlock::Text {
                text: "Here is my answer.".to_string(),
            },
        ],
        model: "kimi-k2.5".to_string(),
        stop_reason: Some("end_turn".to_string()),
        usage: AnthropicUsage {
            input_tokens: 50,
            output_tokens: 30,
            cache_read_input_tokens: Some(7),
            cache_creation_input_tokens: None,
            reasoning_tokens: Some(11),
        },
        reasoning_content: None,
        refusal: None,
        response_status: None,
        incomplete_details: None,
    };

    let events = emit_anthropic_sse_events(&resp, true);
    let joined = events.join("");

    assert!(joined.contains("thinking_delta"), "missing thinking_delta");
    assert!(
        joined.contains("Let me analyze this..."),
        "missing thinking content"
    );
    assert!(
        joined.contains("signature_delta"),
        "missing signature_delta"
    );
    assert!(joined.contains("sig123"), "missing signature content");
    assert!(joined.contains("text_delta"), "missing text_delta");
    assert!(joined.contains("\"cache_read_input_tokens\":7"));
    assert!(joined.contains("\"reasoning_tokens\":11"));
}

#[test]
fn unsigned_reasoning_is_only_emitted_for_openai_adapters() {
    let resp = AnthropicResponse {
        id: "msg_unsigned".to_string(),
        response_type: "message".to_string(),
        role: "assistant".to_string(),
        content: vec![AnthropicContentBlock::Text {
            text: "answer".to_string(),
        }],
        model: "responses-model".to_string(),
        stop_reason: Some("end_turn".to_string()),
        usage: AnthropicUsage {
            input_tokens: 3,
            output_tokens: 2,
            ..Default::default()
        },
        reasoning_content: Some("unsigned summary".to_string()),
        refusal: None,
        response_status: None,
        incomplete_details: None,
    };

    let native_events = emit_anthropic_sse_events(&resp, false).join("");
    assert!(!native_events.contains("thinking_delta"));
    assert!(!native_events.contains("unsigned summary"));

    let adapter_events = emit_anthropic_sse_events(&resp, true).join("");
    assert!(adapter_events.contains("thinking_delta"));
    assert!(adapter_events.contains("unsigned summary"));

    let whitespace_resp = AnthropicResponse {
        reasoning_content: Some("  \n".to_string()),
        ..resp
    };
    let whitespace_events = emit_anthropic_sse_events(&whitespace_resp, true).join("");
    assert!(!whitespace_events.contains("thinking_delta"));
}

#[test]
fn pseudo_stream_omits_absent_responses_metadata() {
    let resp = AnthropicResponse {
        id: "msg_plain".to_string(),
        response_type: "message".to_string(),
        role: "assistant".to_string(),
        content: vec![],
        model: "plain-model".to_string(),
        stop_reason: Some("end_turn".to_string()),
        usage: AnthropicUsage::default(),
        reasoning_content: None,
        refusal: None,
        response_status: None,
        incomplete_details: None,
    };

    let first = emit_anthropic_sse_events(&resp, false)
        .into_iter()
        .next()
        .unwrap();
    let payload = first.split_once("data: ").unwrap().1.trim();
    let event: serde_json::Value = serde_json::from_str(payload).unwrap();
    let message = event["message"].as_object().unwrap();

    assert!(!message.contains_key("refusal"));
    assert!(!message.contains_key("response_status"));
    assert!(!message.contains_key("incomplete_details"));
}

#[test]
fn pseudo_stream_carries_responses_refusal_and_terminal_metadata() {
    let resp = AnthropicResponse {
        id: "msg_refusal".to_string(),
        response_type: "message".to_string(),
        role: "assistant".to_string(),
        content: vec![],
        model: "responses-model".to_string(),
        stop_reason: Some("stop_sequence".to_string()),
        usage: AnthropicUsage::default(),
        reasoning_content: None,
        refusal: Some("I cannot help with that.".to_string()),
        response_status: Some("incomplete".to_string()),
        incomplete_details: Some(serde_json::json!({"reason": "content_filter"})),
    };

    let events = emit_anthropic_sse_events(&resp, true).join("");

    assert!(events.contains("I cannot help with that."));
    assert!(events.contains("\"response_status\":\"incomplete\""));
    assert!(events.contains("\"reason\":\"content_filter\""));
}

#[test]
fn test_emit_anthropic_sse_events_multiple_tools() {
    let resp = AnthropicResponse {
        id: "msg_multi".to_string(),
        response_type: "message".to_string(),
        role: "assistant".to_string(),
        content: vec![
            AnthropicContentBlock::Text {
                text: "I'll read both files.".to_string(),
            },
            AnthropicContentBlock::ToolUse {
                id: "toolu_1".to_string(),
                name: "Read".to_string(),
                input: serde_json::json!({"file_path": "/a.py"}),
            },
            AnthropicContentBlock::ToolUse {
                id: "toolu_2".to_string(),
                name: "Read".to_string(),
                input: serde_json::json!({"file_path": "/b.py"}),
            },
        ],
        model: "kimi-k2.5".to_string(),
        stop_reason: Some("tool_use".to_string()),
        usage: AnthropicUsage {
            input_tokens: 100,
            output_tokens: 40,
            ..Default::default()
        },
        reasoning_content: None,
        refusal: None,
        response_status: None,
        incomplete_details: None,
    };

    let events = emit_anthropic_sse_events(&resp, true);
    let joined = events.join("");

    // Both tool IDs must be present
    assert!(joined.contains("toolu_1"), "missing first tool id");
    assert!(joined.contains("toolu_2"), "missing second tool id");
    // Both file paths must be in the input
    assert!(joined.contains("/a.py"), "missing first tool input");
    assert!(joined.contains("/b.py"), "missing second tool input");
    // Three content_block_stop SSE events (text + 2 tools)
    // Each produces "event: content_block_stop\ndata: {\"type\":\"content_block_stop\"...}"
    // so the event line appears 3 times
    assert_eq!(
        joined.matches("event: content_block_stop").count(),
        3,
        "expected 3 content_block_stop events"
    );
}
