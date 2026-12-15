// SPDX-License-Identifier: AGPL-3.0-or-later
//! Unit tests for the transformer chain, built-ins, and registry.

use super::*;
use serde_json::json;

fn test_request() -> Value {
    serde_json::json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "Hello"}],
        "max_tokens": 1000
    })
}

struct CountingTransformer {
    external: bool,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl Transformer for CountingTransformer {
    fn name(&self) -> &str {
        "counting"
    }

    fn transform_response(&self, response: Value) -> Result<Value> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(response)
    }

    fn is_external(&self) -> bool {
        self.external
    }
}

#[test]
fn streaming_frames_skip_external_plugins() {
    let external_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let builtin_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let chain = TransformerChain::new()
        .with_transformer(Arc::new(CountingTransformer {
            external: true,
            calls: external_calls.clone(),
        }))
        .with_transformer(Arc::new(CountingTransformer {
            external: false,
            calls: builtin_calls.clone(),
        }));

    chain
        .apply_response_frame(serde_json::json!({"content": []}))
        .unwrap();
    assert_eq!(external_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(builtin_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    chain
        .apply_response(serde_json::json!({"content": []}))
        .unwrap();
    assert_eq!(external_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(builtin_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

struct FailModeTransformer {
    fail: bool,
}

impl Transformer for FailModeTransformer {
    fn name(&self) -> &str {
        if self.fail {
            "redact-pii"
        } else {
            "identity"
        }
    }

    fn fail_mode(&self) -> bool {
        self.fail
    }
}

#[test]
fn fail_mode_plugin_names_the_first_fail_mode_transformer() {
    let chain = TransformerChain::new()
        .with_transformer(Arc::new(FailModeTransformer { fail: false }))
        .with_transformer(Arc::new(FailModeTransformer { fail: true }));
    assert_eq!(chain.fail_mode_plugin().as_deref(), Some("redact-pii"));

    let passthrough =
        TransformerChain::new().with_transformer(Arc::new(FailModeTransformer { fail: false }));
    assert_eq!(passthrough.fail_mode_plugin(), None);
}

#[test]
fn identity_passthrough() {
    let transformer = IdentityTransformer;
    let request = test_request();
    assert!(transformer.is_passthrough(&request));
    assert_eq!(transformer.name(), "identity");
}

#[test]
fn anthropic_passthrough() {
    let transformer = AnthropicTransformer;
    let request = test_request();
    assert!(transformer.is_passthrough(&request));
    assert_eq!(transformer.name(), "anthropic");
}

#[test]
fn maxtoken_caps_request() {
    let transformer = MaxTokenTransformer::new(5000);
    let mut request = test_request();
    request["max_tokens"] = Value::Number(10000.into());

    let result = transformer.transform_request(request).unwrap();
    assert_eq!(result["max_tokens"], 5000);
}

#[test]
fn option_only_builtins_are_creatable() {
    let registry = TransformerRegistry::new();
    for name in OPTION_ONLY_BUILTINS {
        assert!(
            registry
                .create_with_options(name, &serde_json::json!({}))
                .is_some(),
            "option-only built-in {name} is not creatable"
        );
    }
}

#[test]
fn reserved_names_include_option_only_builtins() {
    let names = TransformerRegistry::new().reserved_names();
    assert!(names.iter().any(|name| name == "maxtoken"));
    assert!(names.iter().any(|name| name == "anthropic"));
}

#[test]
fn maxtoken_adds_if_missing() {
    let transformer = MaxTokenTransformer::new(5000);
    let mut request = test_request();
    request.as_object_mut().unwrap().remove("max_tokens");

    let result = transformer.transform_request(request).unwrap();
    assert_eq!(result["max_tokens"], 5000);
}

#[test]
fn tooluse_adds_id_to_tool_use() {
    let transformer = ToolUseTransformer;
    let response = serde_json::json!({
        "content": [
            {"type": "tool_use", "name": "calculator", "input": {}}
        ]
    });

    let result = transformer.transform_response(response).unwrap();
    let tool_use = result["content"][0].as_object().unwrap();
    assert!(tool_use.contains_key("id"));
    assert!(tool_use["id"].as_str().unwrap().starts_with("toolu_"));
}

#[test]
fn transformer_chain_applies_in_order() {
    let chain = TransformerChain::new()
        .with_transformer(Arc::new(MaxTokenTransformer::new(100)))
        .with_transformer(Arc::new(IdentityTransformer));

    let mut request = test_request();
    request["max_tokens"] = Value::Number(1000.into());

    let result = chain.apply_request(request).unwrap();
    assert_eq!(result["max_tokens"], 100);
}

#[test]
fn transformer_chain_reverses_for_response() {
    let chain = TransformerChain::new()
        .with_transformer(Arc::new(ToolUseTransformer))
        .with_transformer(Arc::new(DeepSeekTransformer));

    let response = serde_json::json!({
        "content": [
            {"type": "tool_use", "name": "test", "input": {}}
        ]
    });

    let result = chain.apply_response(response).unwrap();
    // ToolUseTransformer should add the ID
    assert!(result["content"][0].as_object().unwrap().contains_key("id"));
}

#[test]
fn registry_gets_transformer() {
    let registry = TransformerRegistry::new();
    assert!(registry.get("anthropic").is_some());
    assert!(registry.get("deepseek").is_some());
    assert!(registry.get("minimax").is_some());
    assert!(registry.get("unknown").is_none());
}

#[test]
fn registry_builds_chain() {
    let registry = TransformerRegistry::new();
    let entries = vec![
        TransformerEntry::Name("anthropic".to_string()),
        TransformerEntry::Name("tooluse".to_string()),
    ];

    let chain = registry.build_chain(&entries);
    assert_eq!(chain.len(), 2);
    assert!(!chain.is_empty());
}

#[test]
fn registry_creates_maxtoken_with_options() {
    let registry = TransformerRegistry::new();
    let options = serde_json::json!({"max_tokens": 12345});
    let transformer = registry.create_with_options("maxtoken", &options);

    assert!(transformer.is_some());
    assert_eq!(transformer.unwrap().name(), "maxtoken");
}

#[test]
fn maxtoken_only_if_missing_preserves_higher_value() {
    let registry = TransformerRegistry::new();
    let options = serde_json::json!({"max_tokens": 4096, "only_if_missing": true});
    let transformer = registry.create_with_options("maxtoken", &options).unwrap();

    let result = transformer
        .transform_request(json!({"max_tokens": 16384}))
        .unwrap();
    assert_eq!(result["max_tokens"], 16384);
}

#[test]
fn maxtoken_only_if_missing_inserts_when_absent() {
    let registry = TransformerRegistry::new();
    let options = serde_json::json!({"max_tokens": 4096, "only_if_missing": true});
    let transformer = registry.create_with_options("maxtoken", &options).unwrap();

    let result = transformer.transform_request(json!({})).unwrap();
    assert_eq!(result["max_tokens"], 4096);
}

#[test]
fn maxtoken_override_if_higher_only_raises() {
    let registry = TransformerRegistry::new();
    let options = serde_json::json!({"max_tokens": 4096, "override_if_higher": true});
    let transformer = registry.create_with_options("maxtoken", &options).unwrap();

    let raised = transformer
        .transform_request(json!({"max_tokens": 1000}))
        .unwrap();
    assert_eq!(raised["max_tokens"], 4096);
    let preserved = transformer
        .transform_request(json!({"max_tokens": 16384}))
        .unwrap();
    assert_eq!(preserved["max_tokens"], 16384);
}

#[test]
fn maxtoken_override_if_higher_false_always_sets() {
    let registry = TransformerRegistry::new();
    let options = serde_json::json!({"max_tokens": 4096, "override_if_higher": false});
    let transformer = registry.create_with_options("maxtoken", &options).unwrap();

    for current in [1000, 16384] {
        let result = transformer
            .transform_request(json!({"max_tokens": current}))
            .unwrap();
        assert_eq!(result["max_tokens"], 4096);
    }
}

#[test]
fn maxtoken_defaults_override_to_legacy_capping() {
    let registry = TransformerRegistry::new();
    let options = serde_json::json!({"max_tokens": 4096});
    let transformer = registry.create_with_options("maxtoken", &options).unwrap();

    let capped = transformer
        .transform_request(json!({"max_tokens": 16384}))
        .unwrap();
    assert_eq!(capped["max_tokens"], 4096);
}

#[test]
fn bare_maxtoken_entry_builds_default_chain() {
    let registry = TransformerRegistry::new();
    let chain = registry.build_chain(&[TransformerEntry::Name("maxtoken".to_string())]);

    assert_eq!(chain.len(), 1);
    let request = chain.apply_request(json!({"model": "m"})).unwrap();
    assert_eq!(request["max_tokens"], 65536);
}

#[test]
fn openai_to_anthropic_registry_passes_through_anthropic_response() {
    let body = json!({"id": "m", "type": "message", "content": [{"type": "text", "text": "ok"}]});
    let result = TransformerRegistry::new()
        .get("openai-to-anthropic")
        .unwrap()
        .transform_response(body.clone())
        .unwrap();
    assert_eq!(result, body);
}

#[test]
fn openai_to_anthropic_rejects_content_array_without_message_type() {
    let body = json!({"id": "m", "content": [{"type": "text", "text": "ok"}]});
    let result = TransformerRegistry::new()
        .get("openai-to-anthropic")
        .unwrap()
        .transform_response(body);
    assert!(result.is_err(), "{:?}", result);
}

#[test]
fn maxtoken_rejects_malformed_options() {
    let registry = TransformerRegistry::new();
    for options in [
        json!({"max_tokens": "8192"}),
        json!({"max_tokens": 0}),
        json!({"max_tokens": u64::from(u32::MAX) + 1}),
        json!({"only_if_missing": "yes"}),
        json!({"override_if_higher": 1}),
    ] {
        let error = match registry.create_with_options_checked("maxtoken", &options) {
            Ok(_) => panic!("expected malformed options to be rejected"),
            Err(message) => message,
        };
        assert!(error.contains("maxtoken option"), "{error}");
    }
}

#[test]
fn maxtoken_rejects_conflicting_only_if_missing_and_override_if_higher() {
    let registry = TransformerRegistry::new();
    let options = json!({"max_tokens": 4096, "only_if_missing": true, "override_if_higher": true});
    let error = match registry.create_with_options_checked("maxtoken", &options) {
        Ok(_) => panic!("expected conflicting options to be rejected"),
        Err(message) => message,
    };
    assert!(error.contains("mutually exclusive"), "{error}");
}

#[test]
fn registry_validates_maxtoken_option_entries() {
    let registry = TransformerRegistry::new();
    let malformed = vec![TransformerEntry::WithOptions {
        name: "maxtoken".to_string(),
        options: json!({"max_tokens": "8192"}),
    }];
    let errors = registry.validate_entries(&malformed);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("maxtoken"), "{errors:?}");

    let conflicting = vec![TransformerEntry::WithOptions {
        name: "maxtoken".to_string(),
        options: json!({"max_tokens": 4096, "only_if_missing": true, "override_if_higher": true}),
    }];
    let errors = registry.validate_entries(&conflicting);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("mutually exclusive"), "{errors:?}");

    let valid = vec![TransformerEntry::WithOptions {
        name: "maxtoken".to_string(),
        options: json!({"max_tokens": 8192, "only_if_missing": true}),
    }];
    assert!(registry.validate_entries(&valid).is_empty());
}

#[test]
fn registry_validates_entries() {
    let registry = TransformerRegistry::new();
    let entries = vec![
        TransformerEntry::Name("anthropic".to_string()),
        TransformerEntry::Name("unknown_transformer".to_string()),
    ];

    let errors = registry.validate_entries(&entries);
    assert_eq!(errors.len(), 1);
    assert!(errors[0].contains("unknown_transformer"));
}

#[test]
fn chain_empty_is_passthrough() {
    let chain = TransformerChain::new();
    assert!(chain.is_passthrough(&test_request()));
    assert!(chain.is_empty());
}

#[test]
fn thinktag_strips_blocks() {
    let t = ThinkTagTransformer::default();
    let think_text = format!(
        "{}think{}hidden content{}/think{}Before After",
        '<', '>', '<', '>'
    );
    let resp = serde_json::json!({
        "content": [{"type": "text", "text": think_text}]
    });
    let result = t.transform_response(resp).unwrap();
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains("<think>"), "Should strip think tags");
    assert!(
        !text.contains("hidden content"),
        "Should strip think content"
    );
    assert!(text.contains("Before") && text.contains("After"));
}

/// A transformer that always fails, used to check that a failing frame does
/// not leave the state of the other transformers advanced.
struct AlwaysFailingTransformer;

impl Transformer for AlwaysFailingTransformer {
    fn name(&self) -> &str {
        "always-failing"
    }

    fn transform_response(&self, _response: Value) -> Result<Value> {
        Err(anyhow::anyhow!("transform failed"))
    }
}

#[test]
fn a_failing_frame_rolls_the_state_back_without_a_caller_rollback() {
    let glm = Arc::new(GlmTransformer::default());
    // The chain applies the transformers in reverse order, so the GLM
    // transformer runs first and the failing transformer errors after it.
    let chain = TransformerChain::new()
        .with_transformer(Arc::new(AlwaysFailingTransformer))
        .with_transformer(glm.clone());

    let frame = serde_json::json!({
        "id": "chatcmpl-1",
        "choices": [{"index": 0, "delta": {"content": "<think>secret"}}]
    });
    let (result, _rollback) = chain.apply_response_frame_tracked(frame.clone());
    assert!(result.is_err(), "the failing frame was not reported");
    let (output, _rollback) = chain.apply_frame_str_tracked(&frame.to_string());
    assert_eq!(
        output,
        frame.to_string(),
        "the failed frame was not forwarded"
    );

    // The caller drops the rollback handle, so only the error path itself
    // can have restored the GLM state.
    let observed = glm
        .transform_response(serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "delta": {"content": "hello"}}]
        }))
        .unwrap();
    let delta = &observed["choices"][0]["delta"];
    assert_eq!(delta["content"], "hello");
    assert!(
        delta.get("reasoning_content").is_none(),
        "the failed frame committed the transformer state"
    );
}

#[test]
fn an_empty_chain_returns_the_original_frame() {
    let chain = TransformerChain::new();
    let frame = serde_json::json!({"choices": []});
    let (output, _rollback) = chain.apply_frame_str_tracked(&frame.to_string());
    assert_eq!(output, frame.to_string());
}
#[test]
fn thinktag_strips_tags_split_across_streaming_frames() {
    let transformer = ThinkTagTransformer::default();
    let frames = ["<thi", "nk>sec", "ret</thi", "nk>visible"];
    let mut output = String::new();

    for text in frames {
        let frame = serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "delta": {"content": text}}]
        });
        let transformed = transformer.transform_response(frame).unwrap();
        output.push_str(
            transformed["choices"][0]["delta"]["content"]
                .as_str()
                .unwrap_or_default(),
        );
    }

    assert!(!output.contains("<think>"), "tag leaked: {output}");
    assert!(!output.contains(">"), "tag leaked: {output}");
    assert!(!output.contains("sec"), "think content leaked: {output}");
    assert!(!output.contains("ret"), "think content leaked: {output}");
    assert!(output.contains("visible"), "text lost: {output}");
}

#[test]
fn thinktag_strips_tags_split_across_anthropic_deltas() {
    let transformer = ThinkTagTransformer::default();
    let frames = ["<think", ">hidden</thin", "k>done"];
    let mut output = String::new();

    for text in frames {
        let frame = serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": text}
        });
        let transformed = transformer.transform_response(frame).unwrap();
        output.push_str(transformed["delta"]["text"].as_str().unwrap_or_default());
    }

    assert!(!output.contains("hidden"), "think content leaked: {output}");
    assert!(output.contains("done"), "text lost: {output}");
}

#[test]
fn chain_skips_shape_incompatible_transformer_and_keeps_the_rest() {
    // `openai-to-anthropic` converts a complete OpenAI response, not a
    // streaming chunk: it must be skipped instead of failing the chain.
    let chain = TransformerChain::new()
        .with_transformer(Arc::new(OpenAiToAnthropicTransformer))
        .with_transformer(Arc::new(ThinkTagTransformer::default()));

    let frame = serde_json::json!({
        "id": "chatcmpl-1",
        "choices": [{"index": 0, "delta": {"content": "<think>x</think>y"}}]
    });
    let transformed = chain.apply_response_frame(frame).unwrap();

    assert!(
        transformed.get("choices").is_some(),
        "the frame was rewritten by an incompatible transformer"
    );
    assert_eq!(transformed["choices"][0]["delta"]["content"], "y");
}

#[test]
fn glm_state_is_rolled_back_when_a_later_transformer_fails() {
    for order in 0..2 {
        let failing = Arc::new(AlwaysFailingTransformer);
        let glm = Arc::new(GlmTransformer::default());
        let chain = if order == 0 {
            // Responses are applied in reverse chain order, so GLM runs
            // first and the failing transformer runs afterwards.
            TransformerChain::new()
                .with_transformer(failing)
                .with_transformer(glm.clone())
        } else {
            TransformerChain::new()
                .with_transformer(glm.clone())
                .with_transformer(failing)
        };

        let frame = serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "delta": {"content": "<think>secret"}}]
        });
        assert!(
            chain.apply_response_frame(frame).is_err(),
            "the failing transformer must fail the frame"
        );

        // The GLM parse position was rolled back: the next chunk is normal
        // text and not swallowed as reasoning content.
        let observed = glm
            .transform_response(serde_json::json!({
                "id": "chatcmpl-1",
                "choices": [{"index": 0, "delta": {"content": "hello"}}]
            }))
            .unwrap();
        let delta = &observed["choices"][0]["delta"];
        assert_eq!(delta["content"], "hello", "chain order {order}");
        assert!(
            delta.get("reasoning_content").is_none(),
            "the GLM stream state stayed advanced, chain order {order}"
        );
    }
}

#[test]
fn rejected_frame_rolls_back_the_transformer_state() {
    let glm = Arc::new(GlmTransformer::default());
    let chain = TransformerChain::new().with_transformer(glm.clone());

    let frame = serde_json::json!({
        "id": "chatcmpl-1",
        "choices": [{"index": 0, "delta": {"content": "<think>secret"}}]
    });
    // The validator rejects every frame, so the frame is not committed.
    let output = chain.apply_frame_str(&frame.to_string(), |_| false);
    assert!(
        output.contains("<think>"),
        "the original frame was not forwarded"
    );

    let observed = glm
        .transform_response(serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "delta": {"content": "hello"}}]
        }))
        .unwrap();
    let delta = &observed["choices"][0]["delta"];
    assert_eq!(delta["content"], "hello");
    assert!(delta.get("reasoning_content").is_none());
}

#[test]
fn longcat_thinking_converts_thinking_only_response_to_text() {
    let transformer = LongCatThinkingTransformer;
    let response = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "LongCat-Flash-Thinking-2601",
        "content": [
            {"type": "thinking", "thinking": "Need a final answer."}
        ],
        "stop_reason": "max_tokens",
        "usage": {"input_tokens": 3, "output_tokens": 5}
    });

    let result = transformer.transform_response(response).unwrap();

    assert_eq!(result["content"][0]["type"], "text");
    assert_eq!(result["content"][0]["text"], "Need a final answer.");
    assert!(result["content"][0].get("signature").is_none());
}

#[test]
fn longcat_thinking_drops_unsigned_thinking_when_tool_use_exists() {
    let transformer = LongCatThinkingTransformer;
    let response = serde_json::json!({
        "content": [
            {"type": "thinking", "thinking": "I should call a tool."},
            {
                "type": "tool_use",
                "id": "call_1",
                "name": "Bash",
                "input": {"command": "pwd"}
            }
        ]
    });

    let result = transformer.transform_response(response).unwrap();
    let blocks = result["content"].as_array().unwrap();

    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["type"], "tool_use");
}

#[test]
fn anthropic_to_openai_converts_string_system() {
    let transformer = AnthropicToOpenaiTransformer;
    let request = serde_json::json!({
        "model": "claude-sonnet-4-6",
        "system": "You are a helpful assistant.",
        "messages": [{"role": "user", "content": "Hello"}],
        "max_tokens": 1000
    });

    let result = transformer.transform_request(request).unwrap();

    // System field should be removed
    assert!(result.get("system").is_none());

    // System message should be prepended to messages
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[0]["content"], "You are a helpful assistant.");
    assert_eq!(messages[1]["role"], "user");
}

#[test]
fn anthropic_to_openai_converts_array_system() {
    let transformer = AnthropicToOpenaiTransformer;
    let request = serde_json::json!({
        "model": "claude-sonnet-4-6",
        "system": [
            {"type": "text", "text": "First instruction"},
            {"type": "text", "text": "Second instruction"}
        ],
        "messages": [{"role": "user", "content": "Hello"}],
        "max_tokens": 1000
    });

    let result = transformer.transform_request(request).unwrap();

    // System field should be removed
    assert!(result.get("system").is_none());

    // System message should be prepended to messages with combined text
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(
        messages[0]["content"],
        "First instruction\n\nSecond instruction"
    );
}

#[test]
fn anthropic_to_openai_system_creates_messages_if_missing() {
    let transformer = AnthropicToOpenaiTransformer;
    let request = serde_json::json!({
        "model": "claude-sonnet-4-6",
        "system": "You are helpful",
        "max_tokens": 1000
    });

    let result = transformer.transform_request(request).unwrap();

    // System message should create messages array
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[0]["content"], "You are helpful");
}

#[test]
fn anthropic_to_openai_no_system_field_passthrough() {
    let transformer = AnthropicToOpenaiTransformer;
    let request = test_request();

    let result = transformer.transform_request(request).unwrap();

    // Should have original messages without system prefix
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
}

#[test]
fn deepseek_injects_thinking_after_tool_result_turn() {
    let transformer = DeepSeekTransformer;
    let request = serde_json::json!({
        "model": "deepseek-flash",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "run it"}]},
            {
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "call_1", "content": "ok"}]
            },
            {
                "role": "assistant",
                "content": [{"type": "tool_use", "id": "call_2", "name": "bash", "input": {}}]
            }
        ]
    });

    let result = transformer.transform_request(request).unwrap();
    let blocks = result["messages"][2]["content"].as_array().unwrap();

    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "thinking");
    assert_eq!(blocks[0]["thinking"], " ");
    assert_eq!(blocks[0]["signature"], "");
    assert_eq!(blocks[1]["type"], "tool_use");
}

#[test]
fn deepseek_keeps_existing_leading_thinking_block() {
    let transformer = DeepSeekTransformer;
    let request = serde_json::json!({
        "messages": [
            {
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "call_1", "content": "ok"}]
            },
            {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "prior reasoning", "signature": "sig"},
                    {"type": "tool_use", "id": "call_2", "name": "bash", "input": {}}
                ]
            }
        ]
    });

    let result = transformer.transform_request(request).unwrap();
    let blocks = result["messages"][1]["content"].as_array().unwrap();

    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "thinking");
    assert_eq!(blocks[0]["thinking"], "prior reasoning");
    assert_eq!(blocks[0]["signature"], "sig");
}

#[test]
fn deepseek_leaves_text_only_turn_untouched() {
    let transformer = DeepSeekTransformer;
    let request = serde_json::json!({
        "messages": [
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": [{"type": "text", "text": "hi"}]}
        ]
    });

    let result = transformer.transform_request(request).unwrap();
    let blocks = result["messages"][1]["content"].as_array().unwrap();

    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[0]["text"], "hi");
}

#[test]
fn deepseek_injects_thinking_for_tool_use_without_tool_result() {
    let transformer = DeepSeekTransformer;
    let request = serde_json::json!({
        "messages": [
            {"role": "user", "content": "list the files"},
            {
                "role": "assistant",
                "content": [{"type": "tool_use", "id": "call_1", "name": "ls", "input": {}}]
            }
        ]
    });

    let result = transformer.transform_request(request).unwrap();
    let blocks = result["messages"][1]["content"].as_array().unwrap();

    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "thinking");
    assert_eq!(blocks[0]["thinking"], " ");
    assert_eq!(blocks[0]["signature"], "");
    assert_eq!(blocks[1]["type"], "tool_use");
}

#[test]
fn deepseek_leaves_string_content_untouched() {
    let transformer = DeepSeekTransformer;
    let request = serde_json::json!({
        "messages": [
            {
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "call_1", "content": "ok"}]
            },
            {"role": "assistant", "content": "plain string answer"}
        ]
    });

    let result = transformer.transform_request(request).unwrap();

    assert_eq!(result["messages"][1]["content"], "plain string answer");
}

#[test]
fn deepseek_returns_request_without_messages_unchanged() {
    let transformer = DeepSeekTransformer;

    let without_messages = serde_json::json!({"model": "deepseek-flash", "max_tokens": 100});
    let result = transformer.transform_request(without_messages).unwrap();
    assert_eq!(
        result,
        serde_json::json!({"model": "deepseek-flash", "max_tokens": 100})
    );

    let non_array_messages = serde_json::json!({"messages": "not-an-array"});
    let result = transformer.transform_request(non_array_messages).unwrap();
    assert_eq!(result, serde_json::json!({"messages": "not-an-array"}));
}

// ---------------------------------------------------------------------------
// Streaming parse position: visible text, per-block state, end-of-stream
// flush, and per-key snapshots.
// ---------------------------------------------------------------------------

/// Collect the delta content of every OpenAI streaming frame.
fn collect_openai_delta(transformer: &ThinkTagTransformer, frames: &[Value]) -> String {
    let mut output = String::new();
    for frame in frames {
        let transformed = transformer.transform_response(frame.clone()).unwrap();
        if let Some(content) = transformed["choices"][0]["delta"]["content"].as_str() {
            output.push_str(content);
        }
    }
    output
}

#[test]
fn thinktag_keeps_visible_text_before_a_tag() {
    let transformer = ThinkTagTransformer::default();
    let output = collect_openai_delta(
        &transformer,
        &[serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "delta": {"content": "before <think>x</think>after"}}]
        })],
    );

    assert_eq!(output, "before after", "visible text was dropped: {output}");
}

#[test]
fn thinktag_keeps_a_literal_less_than_sign() {
    let transformer = ThinkTagTransformer::default();
    let output = collect_openai_delta(
        &transformer,
        &[serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "delta": {"content": "a < b"}}]
        })],
    );

    assert_eq!(output, "a < b", "literal `<` was dropped: {output}");
}

#[test]
fn thinktag_keeps_text_before_a_partial_tag() {
    let transformer = ThinkTagTransformer::default();
    let output = collect_openai_delta(
        &transformer,
        &[
            serde_json::json!({
                "id": "chatcmpl-1",
                "choices": [{"index": 0, "delta": {"content": "hello <thi"}}]
            }),
            serde_json::json!({
                "id": "chatcmpl-1",
                "choices": [{"index": 0, "delta": {"content": "x"}}]
            }),
        ],
    );

    assert_eq!(
        output, "hello <thix",
        "text before the partial tag was dropped or the partial tag was lost: {output}"
    );
}

#[test]
fn thinktag_anthropic_blocks_do_not_share_state() {
    let transformer = ThinkTagTransformer::default();

    // The first block opens a thinking block that is never closed.
    let first = transformer
        .transform_response(serde_json::json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "text", "text": "<think>secret"}
        }))
        .unwrap();
    assert_eq!(first["content_block"]["text"], "");

    // The second block of the same message has its own parse position, so
    // its text is not swallowed by the thinking block of the first one.
    let second = transformer
        .transform_response(serde_json::json!({
            "type": "content_block_delta",
            "index": 1,
            "delta": {"type": "text_delta", "text": "visible"}
        }))
        .unwrap();
    assert_eq!(
        second["delta"]["text"], "visible",
        "the second content block shared the state of the first one"
    );
}

#[test]
fn thinktag_flushes_pending_text_at_the_end_of_the_stream() {
    let transformer = ThinkTagTransformer::default();

    let first = transformer
        .transform_response(serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "delta": {"content": "hello <thi"}}]
        }))
        .unwrap();
    assert_eq!(first["choices"][0]["delta"]["content"], "hello ");

    // The terminal frame releases the held-back text.
    let last = transformer
        .transform_response(serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        }))
        .unwrap();
    assert_eq!(
        last["choices"][0]["delta"]["content"], "<thi",
        "the held-back text was dropped at the end of the stream"
    );
}

#[test]
fn thinktag_flushes_pending_text_at_an_anthropic_block_stop() {
    let transformer = ThinkTagTransformer::default();

    let first = transformer
        .transform_response(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "hello <thi"}
        }))
        .unwrap();
    assert_eq!(first["delta"]["text"], "hello ");

    let (stop, flush) = transformer
        .transform_streaming_frame_with_hint(
            serde_json::json!({
                "type": "content_block_stop",
                "index": 0
            }),
            None,
        )
        .unwrap();
    assert_eq!(
        flush.block_text.as_deref(),
        Some("<thi"),
        "the held-back text was dropped at the end of the block"
    );
    assert!(
        stop.get("text").is_none() && stop.get("_ccr_flushed_text").is_none(),
        "flushed text must not be injected into the JSON frame: {stop}"
    );
}

#[test]
fn thinktag_flushes_every_block_at_a_message_stop() {
    let transformer = ThinkTagTransformer::default();

    // The message ends without a content_block_stop for either block.
    for (index, text) in [(0u64, "first <thi"), (1, "second <th")] {
        transformer
            .transform_response(serde_json::json!({
                "type": "content_block_delta",
                "index": index,
                "delta": {"type": "text_delta", "text": text}
            }))
            .unwrap();
    }

    let (stop, flush) = transformer
        .transform_streaming_frame_with_hint(serde_json::json!({"type": "message_stop"}), None)
        .unwrap();
    assert_eq!(
        flush.pending_blocks,
        vec![
            crate::transformer::FlushedTextBlock {
                index: 0,
                text: "<thi".to_string()
            },
            crate::transformer::FlushedTextBlock {
                index: 1,
                text: "<th".to_string()
            }
        ],
        "the pending text of a block was lost at the message stop: {flush:?}"
    );
    assert!(
        stop.get("text").is_none() && stop.get("_ccr_flushed_blocks").is_none(),
        "flushed text must not be injected into the message_stop JSON: {stop}"
    );
}

#[test]
fn thinktag_message_stop_drops_reasoning_of_a_block() {
    let transformer = ThinkTagTransformer::default();

    transformer
        .transform_response(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "<think>secret"}
        }))
        .unwrap();
    transformer
        .transform_response(serde_json::json!({
            "type": "content_block_delta",
            "index": 1,
            "delta": {"type": "text_delta", "text": "visible <thi"}
        }))
        .unwrap();

    let (_stop, flush) = transformer
        .transform_streaming_frame_with_hint(serde_json::json!({"type": "message_stop"}), None)
        .unwrap();
    assert_eq!(
        flush.pending_blocks,
        vec![crate::transformer::FlushedTextBlock {
            index: 1,
            text: "<thi".to_string()
        }],
        "reasoning content was flushed as text: {flush:?}"
    );
}

#[test]
fn thinktag_restores_the_anthropic_message_id_when_a_start_is_rejected() {
    let transformer = ThinkTagTransformer::default();

    // The stream of message A is active and buffers a partial tag before B arrives.
    transformer
        .transform_response(serde_json::json!({
            "type": "message_start",
            "message": {"id": "msg_a"}
        }))
        .unwrap();
    transformer
        .transform_response(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "hello <thi"}
        }))
        .unwrap();

    // A message_start for message B is rejected: the router rolls the
    // frame back, so the block stop of message A must still find its buffered text.
    let start_b = serde_json::json!({
        "type": "message_start",
        "message": {"id": "msg_b"}
    });
    let snapshot = transformer.snapshot_state(&start_b).unwrap();
    transformer.transform_response(start_b).unwrap();
    transformer.restore_state(snapshot);

    let (_stop, flush) = transformer
        .transform_streaming_frame_with_hint(
            serde_json::json!({
                "type": "content_block_stop",
                "index": 0
            }),
            None,
        )
        .unwrap();
    assert_eq!(
        flush.block_text.as_deref(),
        Some("<thi"),
        "the rejected message_start corrupted the active message id"
    );
}

#[test]
fn thinktag_snapshots_a_typed_text_delta_without_an_outer_type() {
    let transformer = ThinkTagTransformer::default();
    // A frame that carries `delta.type == "text_delta"` but no outer event
    // type enters the parser, so its block must be snapshotted as well.
    let delta_frame = serde_json::json!({
        "index": 0,
        "delta": {"type": "text_delta", "text": "<think>hidden"}
    });

    let snapshot = transformer.snapshot_state(&delta_frame).unwrap();
    transformer.transform_response(delta_frame).unwrap();
    transformer.restore_state(snapshot);

    let after_restore = transformer
        .transform_response(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "visible"}
        }))
        .unwrap();
    assert_eq!(
        after_restore["delta"]["text"], "visible",
        "restoring the snapshot of a typed text delta failed to revert in_think"
    );
}

#[test]
fn thinktag_per_stream_instance_keeps_the_choice_state_across_chunk_ids() {
    let transformer = ThinkTagTransformer::default();
    let fresh = transformer
        .fresh_for_stream()
        .expect("thinktag is stateful");

    // Chunk A opens a thinking block for choice 0.
    let first = fresh
        .transform_response(serde_json::json!({
            "id": "chunk-a",
            "choices": [{"index": 0, "delta": {"content": "<think>secret"}}]
        }))
        .unwrap();
    assert_eq!(first["choices"][0]["delta"]["content"], "");

    // Chunk B continues the same choice under a different chunk id.
    let second = fresh
        .transform_response(serde_json::json!({
            "id": "chunk-b",
            "choices": [{"index": 0, "delta": {"content": "still secret"}}]
        }))
        .unwrap();
    assert_eq!(
        second["choices"][0]["delta"]["content"], "",
        "the per-stream state was reset by a changed chunk id"
    );

    // A shared instance keeps isolating its streams by chunk id.
    let shared = ThinkTagTransformer::default();
    shared
        .transform_response(serde_json::json!({
            "id": "chunk-a",
            "choices": [{"index": 0, "delta": {"content": "<think>secret"}}]
        }))
        .unwrap();
    let other = shared
        .transform_response(serde_json::json!({
            "id": "chunk-b",
            "choices": [{"index": 0, "delta": {"content": "hello"}}]
        }))
        .unwrap();
    assert_eq!(other["choices"][0]["delta"]["content"], "hello");
}

#[test]
fn thinktag_drops_pending_text_inside_a_thinking_block() {
    let transformer = ThinkTagTransformer::default();

    let first = transformer
        .transform_response(serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "delta": {"content": "<think>hidden <thi"}}]
        }))
        .unwrap();
    assert_eq!(first["choices"][0]["delta"]["content"], "");

    let last = transformer
        .transform_response(serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        }))
        .unwrap();
    assert_eq!(
        last["choices"][0]["delta"]["content"]
            .as_str()
            .unwrap_or_default(),
        "",
        "reasoning content leaked at the end of the stream"
    );
}

#[test]
fn thinktag_uses_the_choice_index_for_the_stream_state() {
    let transformer = ThinkTagTransformer::default();

    // The choices of the first frame are reordered: the choice with index 0
    // is the second entry of the array.
    let first = transformer
        .transform_response(serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [
                {"index": 1, "delta": {"content": "<think>hidden"}},
                {"index": 0, "delta": {"content": "visible"}}
            ]
        }))
        .unwrap();
    assert_eq!(first["choices"][1]["delta"]["content"], "visible");

    // The next frame continues choice 0, which never entered a thinking
    // block.
    let second = transformer
        .transform_response(serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "delta": {"content": "tail"}}]
        }))
        .unwrap();
    assert_eq!(
        second["choices"][0]["delta"]["content"], "tail",
        "the choice index was ignored and the states of two choices were mixed"
    );
}

#[test]
fn thinktag_snapshot_covers_only_the_touched_stream() {
    let transformer = ThinkTagTransformer::default();

    // The first stream enters a thinking block.
    transformer
        .transform_response(serde_json::json!({
            "id": "stream-1",
            "choices": [{"index": 0, "delta": {"content": "<think>hidden"}}]
        }))
        .unwrap();

    // A snapshot of another stream must not carry the state of the first
    // one.
    let snapshot = transformer
        .snapshot_state(&serde_json::json!({
            "id": "stream-2",
            "choices": [{"index": 0, "delta": {"content": "other"}}]
        }))
        .expect("the transformer snapshots its state");
    transformer.restore_state(snapshot);

    // The state of the first stream survived the restore, so its text is
    // still treated as reasoning content.
    let observed = transformer
        .transform_response(serde_json::json!({
            "id": "stream-1",
            "choices": [{"index": 0, "delta": {"content": "tail"}}]
        }))
        .unwrap();
    assert_eq!(
        observed["choices"][0]["delta"]["content"], "",
        "the state of an untouched stream was replaced by the snapshot"
    );
}

#[test]
fn thinktag_snapshot_covers_anthropic_content_block_delta() {
    let transformer = ThinkTagTransformer::default();
    let delta_frame = serde_json::json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": "<think>hidden"}
    });

    let snapshot = transformer
        .snapshot_state(&delta_frame)
        .expect("content_block_delta frames must be snapshotted");
    transformer.transform_response(delta_frame).unwrap();
    transformer.restore_state(snapshot);

    let after_restore = transformer
        .transform_response(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "visible"}
        }))
        .unwrap();
    assert_eq!(
        after_restore["delta"]["text"], "visible",
        "restoring the content_block_delta snapshot failed to revert in_think"
    );
}

#[test]
fn rollback_restores_the_earliest_snapshot_of_a_repeated_transformer() {
    let shared: Arc<dyn Transformer> = Arc::new(ThinkTagTransformer::default());
    let chain = TransformerChain::new()
        .with_transformer(shared.clone())
        .with_transformer(shared);

    // The stream validator rejects the frame, so both invocations of the
    // shared transformer must roll back to the state before the frame.
    let frame = json!({
        "id": "chatcmpl-1",
        "choices": [{"index": 0, "delta": {"content": "<think>hidden"}}]
    })
    .to_string();
    let output = chain.apply_frame_str(&frame, |_| false);
    assert_eq!(output, frame, "a rejected frame must forward the original");

    // The thinking block must not be open any more, or the following visible
    // text would be swallowed by the state of the rejected frame.
    let visible = chain.apply_frame_str(
        &json!({
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "delta": {"content": "visible"}}]
        })
        .to_string(),
        |_| true,
    );
    let visible: Value = serde_json::from_str(&visible).unwrap();
    assert_eq!(
        visible["choices"][0]["delta"]["content"], "visible",
        "the rollback restored the later snapshot of the repeated transformer"
    );
}

#[test]
fn thinktag_preserves_array_content_when_flushing_pending_text() {
    let transformer = ThinkTagTransformer::default();

    let first = transformer
        .transform_response(json!({
            "id": "chatcmpl-array",
            "choices": [{"index": 0, "delta": {"content": "answer <thi"}}]
        }))
        .unwrap();
    assert_eq!(first["choices"][0]["delta"]["content"], "answer ");

    let last = transformer
        .transform_response(json!({
            "id": "chatcmpl-array",
            "choices": [{
                "index": 0,
                "delta": {"content": [{"type": "text", "text": "tail"}]},
                "finish_reason": "stop"
            }]
        }))
        .unwrap();
    assert_eq!(
        last["choices"][0]["delta"]["content"],
        json!([{"type": "text", "text": "<thitail"}]),
        "array content was overwritten or lost its earlier carry"
    );
}

#[test]
fn thinktag_uses_sse_event_hint_for_snapshot_and_flush() {
    let transformer = ThinkTagTransformer::default();

    transformer
        .transform_streaming_frame_with_hint(
            json!({"index": 0, "delta": {"type": "text_delta", "text": "hello <thi"}}),
            Some("content_block_delta"),
        )
        .unwrap();

    let (_stop, flush) = transformer
        .transform_streaming_frame_with_hint(json!({"index": 0}), Some("content_block_stop"))
        .unwrap();
    assert_eq!(flush.block_text.as_deref(), Some("<thi"));
}
