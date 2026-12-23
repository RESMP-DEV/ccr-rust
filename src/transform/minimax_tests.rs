use super::*;
use serde_json::json;

#[test]
fn test_transform_request_m3_injects_thinking() {
    let transformer = MinimaxTransformer;
    let request = json!({
        "model": "MiniMax-M3",
        "messages": [{"role": "user", "content": "Hello"}],
        "max_tokens": 4096
    });

    let transformed = transformer.transform_request(request).unwrap();
    assert_eq!(transformed["thinking"]["type"], "adaptive");
    assert!(transformed.get("reasoning_split").is_none()); // M3 doesn't need reasoning_split
}

#[test]
fn test_transform_request_m31_uses_native_thinking_and_canonical_model() {
    let transformer = MinimaxTransformer;
    let request = json!({
        "model": "MiniMax-M3.1-Flash",
        "messages": [{"role": "user", "content": "Hello"}],
        "max_tokens": 4096
    });

    let transformed = transformer.transform_request(request).unwrap();
    assert_eq!(transformed["model"], MINIMAX_M3_1_FLASH);
    assert_eq!(transformed["thinking"]["type"], "adaptive");
    assert!(transformed.get("reasoning_split").is_none());
}

#[test]
fn test_transform_request_m3_normalizes_disabled_thinking_to_adaptive() {
    let transformer = MinimaxTransformer;
    let request = json!({
        "model": "MiniMax-M3.1-Flash",
        "thinking": {"type": "disabled"},
        "messages": [{"role": "user", "content": "Hello"}]
    });

    let transformed = transformer.transform_request(request).unwrap();
    assert_eq!(transformed["thinking"], json!({"type": "adaptive"}));
    assert_ne!(transformed["thinking"]["type"], "disabled");
}

#[test]
fn test_transform_request_m3_strips_rejected_none_effort_spellings() {
    let transformer = MinimaxTransformer;
    let request = json!({
        "model": "MiniMax-M3.1-Flash",
        "reasoning_effort": "none",
        "output_config": {"effort": "none", "other": true},
        "messages": [{"role": "user", "content": "Hello"}]
    });

    let transformed = transformer.transform_request(request).unwrap();
    assert_eq!(transformed["reasoning_effort"], "low");
    assert!(transformed["output_config"].get("effort").is_none());
}

#[test]
fn test_transform_request_sanitizes_malformed_assistant_history() {
    let transformer = MinimaxTransformer;
    let user_content = r#"Keep this literal <tool_call> example and quotes: ""."#;
    let request = json!({
        "model": "MiniMax-M3.1-Flash-Preview",
        "messages": [
            {"role": "user", "content": user_content},
            {
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "\"\"<\u{200b}tool_call>\n<invoke name=\"write\">"},
                    {
                        "type": "tool_use",
                        "id": "toolu_123",
                        "name": "write",
                        "input": {"path": "test.txt"}
                    }
                ]
            },
            {
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_123", "content": "ok"}
                ]
            }
        ]
    });

    let transformed = transformer.transform_request(request).unwrap();
    let assistant_content = transformed["messages"][1]["content"].as_array().unwrap();

    assert_eq!(assistant_content.len(), 1);
    assert_eq!(assistant_content[0]["type"], "tool_use");
    assert_eq!(assistant_content[0]["id"], "toolu_123");
    assert_eq!(transformed["messages"][0]["content"], json!(user_content));
}

#[test]
fn test_transform_request_replaces_malformed_string_assistant_history() {
    let transformer = MinimaxTransformer;
    let request = json!({
        "model": "MiniMax-M3",
        "messages": [
            {"role": "user", "content": "Use the tool."},
            {"role": "assistant", "content": "\"\""},
            {"role": "user", "content": "Try again."}
        ]
    });

    let transformed = transformer.transform_request(request).unwrap();

    assert_eq!(
        transformed["messages"][1]["content"],
        json!(MALFORMED_MINIMAX_PLACEHOLDER)
    );
    assert_eq!(
        transformed["messages"][0]["content"],
        json!("Use the tool.")
    );
}

#[test]
fn test_valid_text_mentioning_markers_is_preserved() {
    let transformer = MinimaxTransformer;
    // An answer that legitimately discusses provider markup must survive.
    let answer = "The <invoke> tag is documented; see the <tool_call> example.";
    let response = json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": answer}]
    });

    let transformed = transformer.transform_response(response).unwrap();
    let content = transformed["content"].as_array().unwrap();

    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["text"], json!(answer));
}

#[test]
fn test_transport_marker_attributes_are_still_detected() {
    let transformer = MinimaxTransformer;
    let response = json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "\"\"<\u{200b}invoke name=\"write\">"}]
    });

    let transformed = transformer.transform_response(response).unwrap();
    let content = transformed["content"].as_array().unwrap();

    assert_eq!(content[0]["text"], json!(MALFORMED_MINIMAX_PLACEHOLDER));
}

#[test]
fn test_stream_delta_preserves_ordinary_whitespace_and_quotes() {
    let transformer = MinimaxTransformer;
    for fragment in [" ", "\"", "\"\"", "\n", "  \" "] {
        let frame = json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": fragment}
        });
        let transformed = transformer.transform_response(frame).unwrap();
        assert_eq!(
            transformed["delta"]["text"],
            json!(fragment),
            "delta {fragment:?} must pass through unchanged"
        );
    }
}

#[test]
fn test_stream_delta_still_clears_transport_corruption() {
    let transformer = MinimaxTransformer;
    let frame = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": "\"]<]\u{200b}minimax[>["}
    });

    let transformed = transformer.transform_response(frame).unwrap();
    assert_eq!(transformed["delta"]["text"], json!(""));
}

#[test]
fn test_empty_text_block_is_not_replaced_with_placeholder() {
    let transformer = MinimaxTransformer;
    let request = json!({
        "model": "MiniMax-M3.1-Flash-Preview",
        "messages": [{"role": "assistant", "content": [{"type": "text", "text": ""}]}]
    });

    let transformed = transformer.transform_request(request).unwrap();
    let content = transformed["messages"][0]["content"].as_array().unwrap();

    assert_eq!(content[0]["text"], json!(""));
    assert_ne!(content[0]["text"], json!(MALFORMED_MINIMAX_PLACEHOLDER));
}

#[test]
fn test_placeholder_inserted_when_only_thinking_block_remains() {
    let transformer = MinimaxTransformer;
    // Malformed text removed, thinking block kept: the placeholder must
    // still be present so thinking is never rendered as visible text.
    let response = json!({
        "type": "message",
        "role": "assistant",
        "content": [
            {"type": "text", "text": "\"\""},
            {"type": "thinking", "thinking": "internal", "signature": "sig"}
        ]
    });

    let transformed = transformer.transform_response(response).unwrap();
    let content = transformed["content"].as_array().unwrap();

    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], json!(MALFORMED_MINIMAX_PLACEHOLDER));
    assert!(content.iter().any(|b| b["type"] == json!("thinking")));
}

#[test]
fn test_transform_request_m4_injects_adaptive_thinking_and_keeps_model() {
    let transformer = MinimaxTransformer;
    for model in ["MiniMax-M4", "minimax-m4", "MINIMAX-M4", " MiniMax-M4.5 "] {
        let request = json!({
            "model": model,
            "messages": [{"role": "user", "content": "Hello"}],
            "max_tokens": 4096
        });

        let transformed = transformer.transform_request(request).unwrap();
        // M4: native Anthropic-style thinking, model name passed through,
        // and never the unknown-model reasoning_split fallback.
        assert_eq!(transformed["model"], model);
        assert_eq!(transformed["thinking"], json!({"type": "adaptive"}));
        assert!(transformed.get("reasoning_split").is_none(), "{model}");
    }
}

#[test]
fn test_transform_request_m4_normalizes_enabled_thinking_and_keeps_explicit_types() {
    let transformer = MinimaxTransformer;
    let request = json!({
        "model": "MiniMax-M4",
        "messages": [{"role": "user", "content": "Hello"}],
        "thinking": {"type": "enabled", "budget_tokens": 4096, "display": "summarized"}
    });
    let transformed = transformer.transform_request(request).unwrap();
    assert_eq!(transformed["model"], "MiniMax-M4");
    assert_eq!(transformed["thinking"], json!({"type": "adaptive"}));

    // An explicit non-`enabled` type is left for provider validation, as with M3.
    let request = json!({
        "model": "MiniMax-M4",
        "messages": [{"role": "user", "content": "Hello"}],
        "thinking": {"type": "disabled"}
    });
    let transformed = transformer.transform_request(request).unwrap();
    assert_eq!(transformed["thinking"], json!({"type": "disabled"}));
    assert!(transformed.get("reasoning_split").is_none());
}

#[test]
fn test_transform_request_m4_strips_anthropic_fields() {
    let transformer = MinimaxTransformer;
    let request = json!({
        "model": "MiniMax-M4",
        "messages": [{"role": "user", "content": "Hello"}],
        "anthropic-beta": "interleaved-thinking-2025-05-14",
        "anthropic-version": "2023-06-01",
        "anthropic_version": "2023-06-01"
    });
    let transformed = transformer.transform_request(request).unwrap();
    assert_eq!(transformed["thinking"]["type"], "adaptive");
    assert!(transformed.get("anthropic-beta").is_none());
    assert!(transformed.get("anthropic-version").is_none());
    assert!(transformed.get("anthropic_version").is_none());
}

#[test]
fn test_transform_request_m2_injects_reasoning_split() {
    let transformer = MinimaxTransformer;
    let request = json!({
        "model": "MiniMax-M2.7",
        "messages": [{"role": "user", "content": "Hello"}],
        "max_tokens": 4096
    });

    let transformed = transformer.transform_request(request).unwrap();
    assert_eq!(transformed["reasoning_split"], true);
    assert!(transformed.get("thinking").is_none()); // M2.x doesn't use thinking parameter
}

#[test]
fn test_transform_request_strips_anthropic_fields() {
    let transformer = MinimaxTransformer;
    let request = json!({
        "model": "MiniMax-M3",
        "messages": [{"role": "user", "content": "Hello"}],
        "metadata": {"user_id": "abc"},
        "anthropic-beta": "tools-2024-04-04",
        "anthropic-version": "2023-06-01",
        "anthropic_version": "2023-06-01"
    });

    let transformed = transformer.transform_request(request).unwrap();
    assert_eq!(transformed["thinking"]["type"], "adaptive");
    assert_eq!(transformed["metadata"], json!({"user_id": "abc"}));
    assert!(transformed.get("anthropic-beta").is_none());
    assert!(transformed.get("anthropic-version").is_none());
    assert!(transformed.get("anthropic_version").is_none());
}

#[test]
fn test_transform_request_normalizes_legacy_thinking_for_m3_aliases() {
    let transformer = MinimaxTransformer;
    let request = json!({
        "model": "MiniMax-M3",
        "messages": [{"role": "user", "content": "Hello"}],
        "thinking": {"type": "enabled", "budget_tokens": 4096}
    });

    let transformed = transformer.transform_request(request).unwrap();
    // Every M3 alias is rewritten to M3.1 Flash, which requires adaptive.
    assert_eq!(transformed["model"], MINIMAX_M3_1_FLASH);
    assert_eq!(transformed["thinking"], json!({"type": "adaptive"}));
}

#[test]
fn test_m31_normalizes_anthropic_enabled_thinking_controls() {
    let transformer = MinimaxTransformer;
    let request = json!({
        "model": "MiniMax-M3.1-Flash",
        "messages": [{"role": "user", "content": "Hello"}],
        "thinking": {
            "type": "enabled",
            "budget_tokens": 4096,
            "display": "summarized"
        }
    });

    let transformed = transformer.transform_request(request).unwrap();
    assert_eq!(transformed["thinking"], json!({"type": "adaptive"}));
}

#[test]
fn test_transform_response_maps_reasoning_details() {
    let transformer = MinimaxTransformer;
    let response = json!({
        "choices": [{
            "message": {
                "reasoning_details": "Thinking..."
            }
        }]
    });

    let transformed = transformer.transform_response(response).unwrap();
    let message = &transformed["choices"][0]["message"];
    assert!(message.get("reasoning_details").is_none());
    assert_eq!(message["reasoning_content"], json!("Thinking..."));
}

#[test]
fn test_transform_streaming_response_maps_reasoning_details() {
    let transformer = MinimaxTransformer;
    let response = json!({
        "choices": [{
            "delta": {
                "reasoning_details": "Still thinking..."
            }
        }]
    });

    let transformed = transformer.transform_response(response).unwrap();
    let delta = &transformed["choices"][0]["delta"];
    assert!(delta.get("reasoning_details").is_none());
    assert_eq!(delta["reasoning_content"], json!("Still thinking..."));
}

#[test]
fn test_transform_response_no_op_if_no_reasoning() {
    let transformer = MinimaxTransformer;
    let response = json!({
        "choices": [{
            "message": {
                "content": "Hello there"
            }
        }]
    });
    let original_response = response.clone();

    let transformed = transformer.transform_response(response).unwrap();
    assert_eq!(transformed, original_response);
}

#[test]
fn test_transform_anthropic_thinking_only_response() {
    let transformer = MinimaxTransformer;
    // MiniMax M3 Anthropic endpoint returning only thinking blocks
    let response = json!({
        "id": "msg_123",
        "type": "message",
        "role": "assistant",
        "content": [{
            "type": "thinking",
            "thinking": "The user wants me to say hello. I should respond warmly.",
            "signature": "abc123"
        }],
        "stop_reason": "max_tokens"
    });

    let transformed = transformer.transform_response(response).unwrap();
    let content = transformed["content"].as_array().unwrap();

    // Thinking remains hidden and structurally replayable; it is never
    // rewritten into visible assistant text.
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[0]["signature"], "abc123");
}

#[test]
fn test_signed_thinking_and_tool_use_remain_ordered() {
    let transformer = MinimaxTransformer;
    let response = json!({
        "id": "msg_tool",
        "type": "message",
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "select the tool", "signature": "sig"},
            {"type": "tool_use", "id": "call", "name": "get_weather", "input": {}}
        ],
        "stop_reason": "tool_use"
    });
    let transformed = transformer.transform_response(response).unwrap();
    let content = transformed["content"].as_array().unwrap();

    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[0]["signature"], "sig");
    assert_eq!(content[1]["type"], "tool_use");
}

#[test]
fn test_transform_anthropic_response_with_text_unchanged() {
    let transformer = MinimaxTransformer;
    // Response that already has text content should not be modified
    let response = json!({
        "id": "msg_123",
        "type": "message",
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "Let me think..."},
            {"type": "text", "text": "Hello!"}
        ],
        "stop_reason": "end_turn"
    });
    let original_content_len = response["content"].as_array().unwrap().len();

    let transformed = transformer.transform_response(response).unwrap();
    let content = transformed["content"].as_array().unwrap();

    // Should not insert additional text block
    assert_eq!(content.len(), original_content_len);
}

#[test]
fn test_transform_response_removes_malformed_text_and_preserves_tool_use() {
    let transformer = MinimaxTransformer;
    let response = json!({
        "type": "message",
        "role": "assistant",
        "content": [
            {"type": "text", "text": "\"\"<\u{200b}tool_call>"},
            {
                "type": "tool_use",
                "id": "toolu_123",
                "name": "write",
                "input": {"path": "test.txt"}
            }
        ]
    });

    let transformed = transformer.transform_response(response).unwrap();
    let content = transformed["content"].as_array().unwrap();

    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "tool_use");
    assert_eq!(content[0]["id"], "toolu_123");
}

#[test]
fn test_transform_response_replaces_text_only_malformed_output() {
    let transformer = MinimaxTransformer;
    let response = json!({
        "type": "message",
        "role": "assistant",
        "content": [
            {"type": "text", "text": "\"\""}  ]
    });

    let transformed = transformer.transform_response(response).unwrap();
    let content = transformed["content"].as_array().unwrap();

    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], json!(MALFORMED_MINIMAX_PLACEHOLDER));
}

#[test]
fn test_transform_stream_delta_sanitizes_minimax_artifacts() {
    let transformer = MinimaxTransformer;
    let quote_only = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": "\"\""}
    });
    let control_marker = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": "<\u{200b}tool_call>"}
    });

    let transformed_quote = transformer.transform_response(quote_only).unwrap();
    let transformed_marker = transformer.transform_response(control_marker).unwrap();

    // A quote-only fragment is legitimate stream content mid-answer.
    assert_eq!(transformed_quote["delta"]["text"], json!("\"\""));
    // The transport marker is corruption and is cleared.
    assert_eq!(transformed_marker["delta"]["text"], json!(""));
}

#[test]
fn test_trailing_quote_artifact_ignores_interleaved_whitespace() {
    assert_eq!(strip_trailing_quote_artifact("answer \" \""), "answer");
    assert_eq!(strip_trailing_quote_artifact("answer \""), "answer \"");
    assert_eq!(strip_trailing_quote_artifact("answer"), "answer");
}

#[test]
fn test_transform_usage_preserves_cache_fields_unfolded() {
    let transformer = MinimaxTransformer;
    // MiniMax reports cache tokens separately in canonical Anthropic
    // shape. The transformer must not fold them into input_tokens:
    // usage recording sums the fields itself, and folding here would
    // double-count the cached share.
    let response = json!({
        "id": "msg_123",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "Hello"}],
        "usage": {
            "input_tokens": 1,
            "output_tokens": 242,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 40161
        }
    });

    let transformed = transformer.transform_response(response).unwrap();
    let usage = &transformed["usage"];

    assert_eq!(usage["input_tokens"], 1);
    assert_eq!(usage["output_tokens"], 242);
    assert_eq!(usage["cache_read_input_tokens"], 40161);
    assert_eq!(usage["cache_creation_input_tokens"], 0);
}

#[test]
fn test_transform_usage_no_cache_unchanged() {
    let transformer = MinimaxTransformer;
    // Without cache tokens, input_tokens should stay the same
    let response = json!({
        "usage": {
            "input_tokens": 1000,
            "output_tokens": 500
        }
    });

    let transformed = transformer.transform_response(response).unwrap();
    assert_eq!(transformed["usage"]["input_tokens"], 1000);
}

#[test]
fn test_transform_m3_structured_reasoning_content() {
    let transformer = MinimaxTransformer;
    // M3 OpenAI format returns structured reasoning_content array
    let response = json!({
        "choices": [{
            "message": {
                "content": "Here is the answer.",
                "reasoning_content": [
                    {
                        "type": "reasoning.text",
                        "id": "reasoning-text-1",
                        "text": "First, I need to understand the question."
                    },
                    {
                        "type": "reasoning.text",
                        "id": "reasoning-text-2",
                        "text": "Then, I'll solve it step by step."
                    }
                ]
            }
        }]
    });

    let transformed = transformer.transform_response(response).unwrap();
    let message = &transformed["choices"][0]["message"];

    // Should extract and join reasoning text
    let reasoning = message["reasoning_content"].as_str().unwrap();
    assert!(reasoning.contains("First, I need to understand"));
    assert!(reasoning.contains("Then, I'll solve"));
}

#[test]
fn test_is_m3_model() {
    assert!(is_m3_model("MiniMax-M3"));
    assert!(is_m3_model("minimax-m3"));
    assert!(is_m3_model("MINIMAX-M3"));
    // Every entry in M3_MODELS must be lowercase, because is_m3_model
    // lowercases its input before comparing.
    for entry in M3_MODELS {
        assert_eq!(*entry, entry.to_ascii_lowercase());
    }
    assert!(is_m3_model("MiniMax-M3.1-Flash"));
    assert!(is_m3_model("minimax-m3.1-flash-preview"));
    assert!(is_m3_model(" MiniMax-M3.1-Flash-Preview "));
    assert!(!is_m3_model("MiniMax-M2.7"));
    assert!(!is_m3_model("MiniMax-M2.5"));
}

#[test]
fn test_is_m4_model() {
    assert!(is_m4_model("MiniMax-M4"));
    assert!(is_m4_model("minimax-m4"));
    assert!(is_m4_model("MINIMAX-M4"));
    assert!(is_m4_model("  MiniMax-M4  "));
    assert!(is_m4_model("MiniMax-M4.1"));
    // Only M4 and M4 revisions match; near-misses stay out.
    assert!(!is_m4_model("MiniMax-M40"));
    assert!(!is_m4_model("MiniMax-M4x"));
    assert!(!is_m4_model("M4"));
    assert!(!is_m4_model("MiniMax-M3"));
    assert!(!is_m4_model("MiniMax-M3.1-Flash"));
    assert!(!is_m4_model("MiniMax-M2.7"));
    assert!(!is_m4_model(""));
    assert!(!is_m3_model("MiniMax-M4"));
}

#[test]
fn test_is_m2_model() {
    assert!(is_m2_model("MiniMax-M2.7"));
    assert!(is_m2_model("MiniMax-M2.7-highspeed"));
    assert!(is_m2_model("MiniMax-M2.5"));
    assert!(is_m2_model("MiniMax-M2.1"));
    assert!(is_m2_model("MiniMax-M2"));
    assert!(!is_m2_model("MiniMax-M3"));
}

#[test]
fn test_transform_request_unknown_model_applies_both() {
    let transformer = MinimaxTransformer;
    let request = json!({
        "model": "MiniMax-Unknown",
        "messages": [{"role": "user", "content": "Hello"}]
    });

    let transformed = transformer.transform_request(request).unwrap();
    // Should apply both for unknown models
    assert_eq!(transformed["thinking"]["type"], "adaptive");
    assert_eq!(transformed["reasoning_split"], true);
}

#[test]
fn test_minimax_control_markers_are_malformed() {
    // All four observed spellings: with and without the zero-width marker,
    // in the full and in the truncated head form.
    let marker_less_head = "<]minimax[>[";
    let marker_less_full = format!("]{marker_less_head}");
    let markers = [
        "]<]\u{200b}minimax[>[",
        marker_less_full.as_str(),
        "<]\u{200b}minimax[>[",
        marker_less_head,
    ];

    for marker in markers {
        assert!(
            has_minimax_control_marker(marker),
            "standalone delimiter {marker:?} is transport corruption"
        );
        assert!(
            is_malformed_minimax_text(marker),
            "standalone delimiter {marker:?} is malformed text"
        );
    }

    assert!(!has_minimax_control_marker(
        "The <tool_call> and <invoke> examples are ordinary prose."
    ));
    assert!(!is_malformed_minimax_text(
        "The <tool_call> and <invoke> examples are ordinary prose."
    ));
}

#[test]
fn test_prose_mentioning_minimax_delimiter_is_preserved() {
    let transformer = MinimaxTransformer;
    // Technical prose that documents the provider delimiter must survive:
    // the marker-less spellings are ordinary text an assistant can write.
    let marker_less_head = "<]minimax[>[";
    let marker_less_full = format!("]{marker_less_head}");
    let answer = format!(
        "The provider delimiter `{marker_less_head}` (or `{marker_less_full}`) \
         marks the end of a provider turn; the zero-width variant \
         `<]\u{200b}minimax[>[` is the same marker with a hidden character."
    );

    let response = json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": answer}]
    });

    let transformed = transformer.transform_response(response).unwrap();
    let content = transformed["content"].as_array().unwrap();

    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["text"], json!(answer));
    assert!(!has_minimax_control_marker(&answer));
    assert!(!is_malformed_minimax_text(&answer));

    // Quoted or parenthesised prose mentions without backticks must survive too.
    let quoted_answer =
        format!("The delimiter is '{marker_less_head}' (or \"{marker_less_full}\").");
    let quoted_resp = json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": quoted_answer}]
    });
    let quoted_transformed = transformer.transform_response(quoted_resp).unwrap();
    assert_eq!(
        quoted_transformed["content"][0]["text"],
        json!(quoted_answer)
    );
    assert!(!has_minimax_control_marker(&quoted_answer));
    assert!(!is_malformed_minimax_text(&quoted_answer));
}

#[test]
fn test_transform_request_preserves_prose_mentioning_minimax_delimiter() {
    let transformer = MinimaxTransformer;
    let marker_less_head = "<]minimax[>[";
    let answer = format!("The provider delimiter `{marker_less_head}` ends a turn.");

    let request = json!({
        "model": "MiniMax-M3.1-Flash",
        "messages": [
            {"role": "user", "content": "Explain the marker."},
            {"role": "assistant", "content": [{"type": "text", "text": answer}]}
        ]
    });

    let transformed = transformer.transform_request(request).unwrap();
    let content = transformed["messages"][1]["content"].as_array().unwrap();

    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["text"], json!(answer));
}

#[test]
fn test_stream_delta_preserves_prose_mentioning_minimax_delimiter() {
    let transformer = MinimaxTransformer;
    let marker_less_head = "<]minimax[>[";
    let fragment = format!("the marker `{marker_less_head}` ends a turn");

    let frame = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": fragment}
    });

    let transformed = transformer.transform_response(frame).unwrap();
    assert_eq!(transformed["delta"]["text"], json!(fragment));
}

#[test]
fn test_marker_less_delimiter_in_transport_shape_is_corruption() {
    let transformer = MinimaxTransformer;
    // Marker-less spellings still count when the transport shape gives them
    // away: the whole frame is the artifact, or the marker is glued to a
    // transport-artifact character.
    let marker_less_head = "<]minimax[>[";
    let marker_less_full = format!("]{marker_less_head}");

    for marker in [marker_less_full.as_str(), marker_less_head] {
        let glued = format!("\"{marker}\"");
        assert!(
            has_minimax_control_marker(&glued),
            "quote-glued delimiter {glued:?} is transport corruption"
        );
        assert!(is_malformed_minimax_text(&glued));

        let double_glued = format!("\"{marker}\" \"{marker}\"");
        assert!(
            has_minimax_control_marker(&double_glued),
            "repeated quote-glued delimiter {double_glued:?} is transport corruption"
        );
    }

    let response = json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": format!("\"{marker_less_full}\"")}]
    });

    let transformed = transformer.transform_response(response).unwrap();
    let content = transformed["content"].as_array().unwrap();
    assert_eq!(content[0]["text"], json!(MALFORMED_MINIMAX_PLACEHOLDER));
}

#[test]
fn test_stream_delta_clears_marker_less_delimiter() {
    let transformer = MinimaxTransformer;
    let marker_less_head = "<]minimax[>[";
    let marker_less_full = format!("]{marker_less_head}");

    for marker in [marker_less_full.as_str(), marker_less_head] {
        let frame = json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": format!("\"{marker}\"")}
        });

        let transformed = transformer.transform_response(frame).unwrap();
        assert_eq!(transformed["delta"]["text"], json!(""));
    }
}

#[test]
fn test_stream_delta_marker_split_across_frames_is_not_detected() {
    // Documented limitation of the stateless transformer: detection is per
    // frame, so a provider delimiter split across two consecutive deltas is
    // not recognised. The halves reach the client as ordinary text.
    let transformer = MinimaxTransformer;
    let halves = ["<]mini", "max[>["];
    let mut joined = String::new();
    for half in halves {
        let frame = json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": half}
        });
        let transformed = transformer.transform_response(frame).unwrap();
        assert_eq!(transformed["delta"]["text"], json!(half));
        joined.push_str(half);
    }
    assert_eq!(joined, "<]minimax[>[");
}
