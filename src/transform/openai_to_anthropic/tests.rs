// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;

#[test]
fn test_transformer_name() {
    let transformer = OpenAiToAnthropicTransformer;
    assert_eq!(transformer.name(), "openai-to-anthropic");
}

#[test]
fn test_transform_response_passes_through_anthropic_shaped_body() {
    let transformer = OpenAiToAnthropicTransformer;
    let response = serde_json::json!({
        "id": "m",
        "type": "message",
        "content": [{"type": "text", "text": "ok"}]
    });

    let result = transformer.transform_response(response.clone()).unwrap();
    assert_eq!(result, response);
}

#[test]
fn test_transform_response_rejects_content_array_without_message_type() {
    let transformer = OpenAiToAnthropicTransformer;
    let response = serde_json::json!({
        "id": "m",
        "content": [{"type": "text", "text": "ok"}]
    });

    assert!(transformer.transform_response(response).is_err());
}

#[test]
fn test_transform_response_rejects_malformed_payload() {
    let transformer = OpenAiToAnthropicTransformer;
    assert!(transformer
        .transform_response(serde_json::json!({}))
        .is_err());
    assert!(transformer
        .transform_response(serde_json::json!({"choices": []}))
        .is_err());
}

#[test]
fn test_transform_request_system_message_to_top_level() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_request = serde_json::json!({
        "model": "gpt-4",
        "messages": [
            {"role": "system", "content": "You are a helpful assistant."},
            {"role": "user", "content": "Hello"}
        ],
        "max_tokens": 1000
    });

    let result = transformer.transform_request(openai_request).unwrap();

    // System field should be at top level
    assert_eq!(result["system"], "You are a helpful assistant.");

    // System message should be removed from messages array
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
}

#[test]
fn test_transform_request_multiple_system_messages() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_request = serde_json::json!({
        "model": "gpt-4",
        "messages": [
            {"role": "system", "content": "You are helpful."},
            {"role": "system", "content": "Be concise."},
            {"role": "user", "content": "Hello"}
        ],
        "max_tokens": 1000
    });

    let result = transformer.transform_request(openai_request).unwrap();

    // Multiple system messages should be joined
    assert_eq!(result["system"], "You are helpful.\n\nBe concise.");

    // Only user message should remain
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
}

#[test]
fn test_transform_request_string_content_to_blocks() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_request = serde_json::json!({
        "model": "gpt-4",
        "messages": [
            {"role": "user", "content": "Hello"}
        ],
        "max_tokens": 1000
    });

    let result = transformer.transform_request(openai_request).unwrap();

    // String content should be converted to content blocks
    let messages = result["messages"].as_array().unwrap();
    let content = messages[0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "Hello");
}

#[test]
fn test_transform_request_tools_conversion() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_request = serde_json::json!({
        "model": "gpt-4",
        "messages": [{"role": "user", "content": "Hello"}],
        "tools": [
            {
                "type": "function",
                "function": {
                    "name": "calculator",
                    "description": "A calculator tool",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "a": {"type": "number"}
                        }
                    }
                }
            }
        ],
        "max_tokens": 1000
    });

    let result = transformer.transform_request(openai_request).unwrap();

    // Tools should be converted from OpenAI format
    let tools = result["tools"].as_array().unwrap();
    assert_eq!(tools[0]["name"], "calculator");
    assert_eq!(tools[0]["description"], "A calculator tool");
    assert_eq!(tools[0]["input_schema"]["type"], "object");
    assert!(tools[0].get("type").is_none()); // No type field in Anthropic format
    assert!(tools[0].get("function").is_none()); // No function wrapper
}

#[test]
fn test_transform_request_tool_choice_required_to_any() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_request = serde_json::json!({
        "model": "gpt-4",
        "messages": [{"role": "user", "content": "Hello"}],
        "tool_choice": "required",
        "max_tokens": 1000
    });

    let result = transformer.transform_request(openai_request).unwrap();

    // "required" should become "any"
    assert_eq!(result["tool_choice"], "any");
}

#[test]
fn test_transform_request_tool_choice_function_to_tool() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_request = serde_json::json!({
        "model": "gpt-4",
        "messages": [{"role": "user", "content": "Hello"}],
        "tool_choice": {
            "type": "function",
            "function": {"name": "calculator"}
        },
        "max_tokens": 1000
    });

    let result = transformer.transform_request(openai_request).unwrap();

    // {"type": "function", "function": {"name": "..."}} should become {"type": "tool", "name": "..."}
    assert_eq!(result["tool_choice"]["type"], "tool");
    assert_eq!(result["tool_choice"]["name"], "calculator");
}

#[test]
fn test_transform_request_tool_choice_none_removed() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_request = serde_json::json!({
        "model": "gpt-4",
        "messages": [{"role": "user", "content": "Hello"}],
        "tool_choice": "none",
        "max_tokens": 1000
    });

    let result = transformer.transform_request(openai_request).unwrap();
    assert!(result.get("tool_choice").is_none());
}

#[test]
fn test_transform_request_stop_to_stop_sequences() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_request = serde_json::json!({
        "model": "gpt-4",
        "messages": [{"role": "user", "content": "Hello"}],
        "stop": ["STOP", "END"],
        "max_tokens": 1000
    });

    let result = transformer.transform_request(openai_request).unwrap();

    // stop should become stop_sequences
    assert!(result.get("stop").is_none());
    assert_eq!(result["stop_sequences"], serde_json::json!(["STOP", "END"]));
}

#[test]
fn test_transform_request_removes_openai_specific_fields() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_request = serde_json::json!({
        "model": "gpt-4",
        "messages": [{"role": "user", "content": "Hello"}],
        "n": 3,
        "logprobs": true,
        "logit_bias": {"123": 100},
        "max_tokens": 1000
    });

    let result = transformer.transform_request(openai_request).unwrap();

    // OpenAI-specific fields should be removed
    assert!(result.get("n").is_none());
    assert!(result.get("logprobs").is_none());
    assert!(result.get("logit_bias").is_none());
}

#[test]
fn test_transform_request_no_default_max_tokens() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_request = serde_json::json!({
        "model": "gpt-4",
        "messages": [{"role": "user", "content": "Hello"}]
    });

    let result = transformer.transform_request(openai_request).unwrap();

    // No artificial max_tokens cap - let the API decide
    assert!(result.get("max_tokens").is_none());
}

#[test]
fn test_transform_request_uses_max_completion_tokens() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_request = serde_json::json!({
        "model": "gpt-4",
        "messages": [{"role": "user", "content": "Hello"}],
        "max_completion_tokens": 777
    });

    let result = transformer.transform_request(openai_request).unwrap();

    assert_eq!(result["max_tokens"], 777);
    assert!(result.get("max_completion_tokens").is_none());
}

#[test]
fn test_transform_response_simple() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_response = serde_json::json!({
        "id": "chatcmpl-123",
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "Hello, world!"
            },
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 5
        }
    });

    let result = transformer.transform_response(openai_response).unwrap();

    assert_eq!(result["id"], "chatcmpl-123");
    assert_eq!(result["type"], "message");
    assert_eq!(result["role"], "assistant");
    assert_eq!(result["stop_reason"], "end_turn");
    assert_eq!(result["content"][0]["type"], "text");
    assert_eq!(result["content"][0]["text"], "Hello, world!");
    assert_eq!(result["usage"]["prompt_tokens"], 10);
}

#[test]
fn test_transform_response_with_tool_calls() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_response = serde_json::json!({
        "id": "chatcmpl-789",
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "I'll call a tool for you.",
                "tool_calls": [{
                    "id": "call_abc123",
                    "type": "function",
                    "function": {
                        "name": "calculator",
                        "arguments": "{\"operation\": \"add\", \"a\": 1, \"b\": 2}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });

    let result = transformer.transform_response(openai_response).unwrap();

    assert_eq!(result["stop_reason"], "tool_use");
    assert_eq!(result["content"][0]["type"], "text");
    assert_eq!(result["content"][1]["type"], "tool_use");
    assert_eq!(result["content"][1]["id"], "call_abc123");
    assert_eq!(result["content"][1]["name"], "calculator");
    assert_eq!(result["content"][1]["input"]["operation"], "add");
}

#[test]
fn test_map_openai_finish_reason() {
    assert_eq!(map_openai_finish_reason("stop"), "end_turn");
    assert_eq!(map_openai_finish_reason("length"), "max_tokens");
    assert_eq!(map_openai_finish_reason("tool_calls"), "tool_use");
    assert_eq!(map_openai_finish_reason("content_filter"), "stop_sequence");
    assert_eq!(map_openai_finish_reason("error"), "end_turn");
    assert_eq!(map_openai_finish_reason("unknown"), "end_turn");
}

#[test]
fn test_extract_system_messages() {
    let mut request = serde_json::json!({
        "messages": [
            {"role": "system", "content": "First system"},
            {"role": "user", "content": "Hello"},
            {"role": "system", "content": "Second system"}
        ]
    });

    let system = extract_system_messages(request.as_object_mut().unwrap()).unwrap();
    assert_eq!(system, "First system\n\nSecond system");
}

#[test]
fn test_transform_message_content_with_image() {
    let mut message = serde_json::json!({
        "role": "user",
        "content": [
            {"type": "text", "text": "What's in this image?"},
            {"type": "image_url", "image_url": {"url": "https://example.com/image.jpg"}}
        ]
    });

    let mut ordinal = 0;
    let mut generated_ids = Vec::new();
    transform_message_content_to_anthropic(
        message.as_object_mut().unwrap(),
        &mut ordinal,
        &mut generated_ids,
    )
    .unwrap();

    let content = message["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["source"]["type"], "url");
}

#[test]
fn test_transform_request_tool_result_message() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_request = serde_json::json!({
        "model": "gpt-4",
        "messages": [
            {
                "role": "assistant",
                "content": "Calling tool",
                "tool_calls": [{
                    "id": "call_123",
                    "type": "function",
                    "function": {"name": "tool", "arguments": "{}"}
                }]
            },
            {
                "role": "tool",
                "tool_call_id": "call_123",
                "content": "tool output"
            }
        ],
        "max_tokens": 1000
    });

    let result = transformer.transform_request(openai_request).unwrap();
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(messages[1]["content"][0]["type"], "tool_result");
    assert_eq!(messages[1]["content"][0]["tool_use_id"], "call_123");
    assert_eq!(messages[1]["content"][0]["content"], "tool output");
}

#[test]
fn test_transform_request_merges_parallel_tool_turns_and_drops_blank_assistant() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_request = serde_json::json!({
        "messages": [
            {"role": "user", "content": "Check state"},
            {"role": "assistant", "content": "Checking"},
            {"role": "assistant", "content": ""},
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "first", "arguments": "{}"}
                }]
            },
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_2",
                    "type": "function",
                    "function": {"name": "second", "arguments": "{}"}
                }]
            },
            {"role": "tool", "tool_call_id": "call_1", "content": "one"},
            {"role": "tool", "tool_call_id": "call_2", "content": "two"},
            {"role": "assistant", "content": ""},
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_3",
                    "type": "function",
                    "function": {"name": "third", "arguments": "{}"}
                }]
            },
            {"role": "tool", "tool_call_id": "call_3", "content": "three"},
            {"role": "assistant", "content": "Finished"}
        ]
    });

    let result = transformer.transform_request(openai_request).unwrap();
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 6);
    assert_eq!(messages[0]["role"], "user");

    let assistant = &messages[1];
    assert_eq!(assistant["role"], "assistant");
    let blocks = assistant["content"].as_array().unwrap();
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[0]["text"], "Checking");
    let tool_ids: Vec<_> = blocks[1..]
        .iter()
        .map(|block| block["id"].as_str().unwrap())
        .collect();
    assert_eq!(tool_ids, vec!["call_1", "call_2"]);

    let results = &messages[2];
    assert_eq!(results["role"], "user");
    let result_ids: Vec<_> = results["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| block["tool_use_id"].as_str().unwrap())
        .collect();
    assert_eq!(result_ids, vec!["call_1", "call_2"]);
    assert_eq!(messages[3]["role"], "assistant");
    assert_eq!(messages[3]["content"][0]["type"], "tool_use");
    assert_eq!(messages[3]["content"][0]["id"], "call_3");
    assert_eq!(messages[4]["role"], "user");
    assert_eq!(messages[4]["content"][0]["tool_use_id"], "call_3");
    assert_eq!(messages[5]["role"], "assistant");
    assert_eq!(messages[5]["content"][0]["text"], "Finished");
}

#[test]
fn test_transform_request_repairs_missing_parallel_tool_result() {
    let transformer = OpenAiToAnthropicTransformer;
    let request = serde_json::json!({
        "messages": [
            {
                "role": "assistant",
                "tool_calls": [
                    {"id": "call_a", "type": "function", "function": {"name": "a", "arguments": "{}"}},
                    {"id": "call_b", "type": "function", "function": {"name": "b", "arguments": "{}"}}
                ]
            },
            {"role": "tool", "tool_call_id": "call_a", "content": "real a"}
        ]
    });

    let result = transformer.transform_request(request).unwrap();
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    let results = messages[1]["content"].as_array().unwrap();
    assert_eq!(results[0]["tool_use_id"], "call_a");
    assert_eq!(results[0]["content"], "real a");
    assert_eq!(results[1]["tool_use_id"], "call_b");
    assert_eq!(results[1]["is_error"], true);
    assert!(results[1]["content"]
        .as_str()
        .unwrap()
        .contains("CCR_TOOL_RESULT_MISSING"));
}

#[test]
fn test_transform_request_keeps_malformed_tool_call_paired_with_result() {
    let transformer = OpenAiToAnthropicTransformer;
    let request = serde_json::json!({
        "messages": [
            {
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_bad_json",
                    "type": "function",
                    "function": {"name": "probe", "arguments": "{truncated"}
                }]
            },
            {"role": "tool", "tool_call_id": "call_bad_json", "content": "real result"}
        ]
    });

    let result = transformer.transform_request(request).unwrap();
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages[0]["content"][0]["type"], "tool_use");
    assert_eq!(messages[0]["content"][0]["id"], "call_bad_json");
    assert_eq!(
        messages[0]["content"][0]["input"]["ccr_invalid_arguments"],
        "{truncated"
    );
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(messages[1]["content"][0]["type"], "tool_result");
    assert_eq!(messages[1]["content"][0]["tool_use_id"], "call_bad_json");
}

#[test]
fn test_transform_request_assigns_distinct_ids_to_identical_idless_tool_calls() {
    let transformer = OpenAiToAnthropicTransformer;
    let request = serde_json::json!({
        "messages": [
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "type": "function",
                    "function": {"name": "probe", "arguments": "{\"same\":true}"}
                }]
            },
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "type": "function",
                    "function": {"name": "probe", "arguments": "{\"same\":true}"}
                }]
            },
            {"role": "tool", "content": "first result"},
            {"role": "tool", "content": "second result"}
        ]
    });

    let result = transformer.transform_request(request).unwrap();
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    let tool_ids: Vec<_> = messages[0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| block["id"].as_str().unwrap())
        .collect();
    assert_ne!(tool_ids[0], tool_ids[1]);

    let result_blocks = messages[1]["content"].as_array().unwrap();
    let result_ids: Vec<_> = result_blocks
        .iter()
        .map(|block| block["tool_use_id"].as_str().unwrap())
        .collect();
    assert_eq!(result_ids, tool_ids);
    assert_eq!(result_blocks[0]["content"], "first result");
    assert_eq!(result_blocks[1]["content"], "second result");
}

#[test]
fn test_transform_request_leaves_complete_ordered_tool_turn_unchanged() {
    let transformer = OpenAiToAnthropicTransformer;
    let request = serde_json::json!({
        "messages": [
            {"role": "user", "content": "run"},
            {
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_complete",
                    "type": "function",
                    "function": {"name": "probe", "arguments": "{\"ok\":true}"}
                }]
            },
            {"role": "tool", "tool_call_id": "call_complete", "content": "result"},
            {"role": "user", "content": "continue"}
        ]
    });

    let result = transformer.transform_request(request).unwrap();
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    let blocks = messages[2]["content"].as_array().unwrap();
    assert_eq!(blocks[0]["type"], "tool_result");
    assert_eq!(blocks[0]["tool_use_id"], "call_complete");
    assert_eq!(blocks[1]["type"], "text");
    assert_eq!(blocks[1]["text"], "continue");
}

#[test]
fn test_transform_request_does_not_synthesize_result_for_final_tool_turn() {
    let transformer = OpenAiToAnthropicTransformer;
    let request = serde_json::json!({
        "messages": [
            {"role": "user", "content": "run"},
            {
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_pending",
                    "type": "function",
                    "function": {"name": "probe", "arguments": "{}"}
                }]
            }
        ]
    });

    let result = transformer.transform_request(request).unwrap();
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1]["content"][0]["type"], "tool_use");
    assert_eq!(messages[1]["content"][0]["id"], "call_pending");
}

#[test]
fn test_transform_request_orders_tool_results_before_user_text() {
    let transformer = OpenAiToAnthropicTransformer;
    let request = serde_json::json!({
        "messages": [
            {
                "role": "assistant",
                "tool_calls": [
                    {"id": "call_a", "type": "function", "function": {"name": "a", "arguments": "{}"}},
                    {"id": "call_b", "type": "function", "function": {"name": "b", "arguments": "{}"}}
                ]
            },
            {"role": "tool", "tool_call_id": "call_a", "content": "real a"},
            {"role": "user", "content": "continue"}
        ]
    });

    let result = transformer.transform_request(request).unwrap();
    let messages = result["messages"].as_array().unwrap();
    let blocks = messages[1]["content"].as_array().unwrap();
    assert_eq!(blocks[0]["type"], "tool_result");
    assert_eq!(blocks[0]["tool_use_id"], "call_a");
    assert_eq!(blocks[1]["type"], "tool_result");
    assert_eq!(blocks[1]["tool_use_id"], "call_b");
    assert_eq!(blocks[1]["is_error"], true);
    assert_eq!(blocks[2]["type"], "text");
    assert_eq!(blocks[2]["text"], "continue");
}

#[test]
fn test_transform_request_inserts_missing_result_before_next_assistant() {
    let transformer = OpenAiToAnthropicTransformer;
    let request = serde_json::json!({
        "messages": [
            {"role": "user", "content": "run"},
            {
                "role": "assistant",
                "tool_calls": [{"id": "call_missing", "type": "function", "function": {"name": "probe", "arguments": "{}"}}]
            },
            {"role": "assistant", "content": "done"}
        ]
    });

    let result = transformer.transform_request(request).unwrap();
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"][0]["type"], "tool_use");
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "call_missing");
    assert_eq!(messages[2]["content"][0]["is_error"], true);
    assert_eq!(messages[3]["role"], "assistant");
    assert_eq!(messages[3]["content"][0]["text"], "done");
}

#[test]
fn test_transform_request_retains_orphan_tool_result_as_text() {
    let transformer = OpenAiToAnthropicTransformer;
    let request = serde_json::json!({
        "messages": [
            {"role": "user", "content": "history begins mid-turn"},
            {"role": "tool", "tool_call_id": "orphan", "content": "orphan output"}
        ]
    });

    let result = transformer.transform_request(request).unwrap();
    let messages = result["messages"].as_array().unwrap();
    let text = messages[0]["content"][1]["text"].as_str().unwrap();
    assert!(text.contains("Unmatched tool result orphan"));
    assert!(text.contains("orphan output"));
    assert!(!text.contains("\"type\":\"tool_result\""));
}

#[test]
fn test_transform_request_assistant_tool_calls_to_tool_use() {
    let transformer = OpenAiToAnthropicTransformer;

    let openai_request = serde_json::json!({
        "model": "gpt-4",
        "messages": [
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_abc123",
                    "type": "function",
                    "function": {
                        "name": "calculator",
                        "arguments": "{\"a\":1,\"b\":2}"
                    }
                }]
            }
        ],
        "max_tokens": 1000
    });

    let result = transformer.transform_request(openai_request).unwrap();
    let messages = result["messages"].as_array().unwrap();
    let content = messages[0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "tool_use");
    assert_eq!(content[0]["id"], "call_abc123");
    assert_eq!(content[0]["name"], "calculator");
    assert_eq!(content[0]["input"]["a"], 1);
    assert_eq!(content[0]["input"]["b"], 2);
}

#[test]
fn test_extract_system_messages_content_blocks() {
    let mut request = serde_json::json!({
        "messages": [
            {
                "role": "system",
                "content": [
                    {"type": "text", "text": "Policy A"},
                    {"type": "text", "text": "Policy B"}
                ]
            },
            {"role": "user", "content": "Hello"}
        ]
    });

    let system = extract_system_messages(request.as_object_mut().unwrap()).unwrap();
    assert_eq!(system, "Policy A\n\nPolicy B");
}
