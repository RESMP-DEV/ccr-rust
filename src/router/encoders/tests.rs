// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::config::{Provider, ProviderProtocol};
use crate::router::types::{AnthropicRequest, InboundPassthrough, Message, ThoughtSignatureCache};
use crate::transform::deepseek::DeepSeekTransformer;
use crate::transform::glm::GlmTransformer;
use crate::transform::maxtoken::MaxTokenTransformer;
use crate::transform::toolcompress::{CompressionLevel, ToolCompressTransformer};
use crate::transformer::{PluginStageError, Transformer, TransformerChain};
use serde_json::{json, Map, Value};
use std::sync::Arc;

fn test_provider(name: &str, url: &str, protocol: ProviderProtocol) -> Provider {
    serde_json::from_value(json!({
        "name": name,
        "api_base_url": url,
        "api_key": "test-key",
        "protocol": protocol,
        "models": ["test-model"]
    }))
    .expect("valid provider")
}

fn base_anthropic_request(model: &str, messages: Vec<Message>) -> AnthropicRequest {
    AnthropicRequest {
        model: model.to_string(),
        messages,
        system: None,
        max_tokens: Some(4096),
        temperature: Some(0.2),
        stream: Some(true),
        tools: None,
        thinking: None,
        output_config: None,
        extra: Map::new(),
    }
}

struct FailingPluginTransformer;

impl Transformer for FailingPluginTransformer {
    fn name(&self) -> &str {
        "failing-plugin"
    }

    fn transform_request(&self, _request: Value) -> anyhow::Result<Value> {
        Err(anyhow::Error::new(PluginStageError {
            plugin: "guardrail".to_string(),
            message: "blocked by policy".to_string(),
        }))
    }
}

struct CustomInjectingTransformer;

impl Transformer for CustomInjectingTransformer {
    fn name(&self) -> &str {
        "custom-injector"
    }

    fn transform_request(&self, mut request: Value) -> anyhow::Result<Value> {
        if let Some(obj) = request.as_object_mut() {
            obj.insert("reasoning_split".to_string(), json!(true));
            obj.insert("reasoning_effort".to_string(), json!("high"));
            obj.insert("reasoning".to_string(), json!({"effort": "high"}));
        }
        Ok(request)
    }
}

#[tokio::test]
async fn openai_chat_maxtoken_preserves_openai_fields_and_caps_limits() {
    let provider = test_provider(
        "openai",
        "https://api.openai.com/v1",
        ProviderProtocol::Openai,
    );
    let cache = ThoughtSignatureCache::new();
    let chain =
        TransformerChain::new().with_transformer(Arc::new(MaxTokenTransformer::new(1024, false)));

    let mut request = base_anthropic_request(
        "openai,gpt-5.4",
        vec![Message {
            role: "user".to_string(),
            content: json!("apply patch"),
            tool_call_id: None,
        }],
    );
    request.max_tokens = Some(4096);

    let chat_body = json!({
        "model": "gpt-5.4",
        "stream": true,
        "max_tokens": 4096,
        "tools": [{
            "type": "function",
            "function": {
                "name": "apply_patch",
                "parameters": {"type": "object"}
            }
        }],
        "tool_choice": {"type": "function", "function": {"name": "apply_patch"}},
        "stop": ["DONE"],
        "top_p": 0.9,
        "n": 1,
        "presence_penalty": 0.1,
        "frequency_penalty": 0.2,
        "logit_bias": {"42": -100},
        "user": "user-42",
        "response_format": {"type": "json_object"},
        "seed": 7,
        "parallel_tool_calls": false,
        "stream_options": {"include_usage": true},
        "messages": [
            {"role": "user", "content": "apply patch"},
            {
                "role": "assistant",
                "content": "",
                "reasoning_blocks": [{"thinking": "internal", "signature": "sig"}],
                "tool_calls": [{
                    "id": "call_patch_1",
                    "type": "function",
                    "extra_content": {"google": {"thought_signature": "sig_live_1"}},
                    "function": {
                        "name": "apply_patch",
                        "arguments": "*** Begin Patch\n*** End Patch"
                    }
                }]
            }
        ],
        "__ccr_responses_request": {"spoofed": true},
        "__ccr_responses_response": {"spoofed": true}
    });

    let passthrough = InboundPassthrough {
        openai_chat: Some(chat_body),
        native_responses: None,
    };

    let encoded = encode_for_provider(
        &provider,
        &request,
        &passthrough,
        "openai,gpt-5.4",
        "gpt-5.4",
        true,
        &chain,
        &cache,
    )
    .await
    .expect("encode succeeds");

    assert!(encoded.stream);
    assert!(!encoded.preserve_responses_response);
    assert_eq!(encoded.body["model"], "gpt-5.4");
    assert_eq!(encoded.body["max_tokens"], 1024);
    assert_eq!(
        encoded.body["tool_choice"],
        json!({"type": "function", "function": {"name": "apply_patch"}})
    );
    assert_eq!(encoded.body["stop"], json!(["DONE"]));
    assert_eq!(encoded.body["top_p"], 0.9);
    assert_eq!(encoded.body["n"], 1);
    assert_eq!(encoded.body["presence_penalty"], 0.1);
    assert_eq!(encoded.body["frequency_penalty"], 0.2);
    assert_eq!(encoded.body["logit_bias"], json!({"42": -100}));
    assert_eq!(encoded.body["user"], "user-42");
    assert_eq!(
        encoded.body["response_format"],
        json!({"type": "json_object"})
    );
    assert_eq!(encoded.body["seed"], 7);
    assert_eq!(encoded.body["parallel_tool_calls"], false);
    assert_eq!(
        encoded.body["stream_options"],
        json!({"include_usage": true})
    );

    let tool_call = &encoded.body["messages"][1]["tool_calls"][0];
    assert_eq!(
        tool_call["function"]["arguments"],
        "*** Begin Patch\n*** End Patch"
    );
    assert_eq!(
        tool_call["extra_content"]["google"]["thought_signature"],
        "sig_live_1"
    );
    assert!(encoded.body["messages"][1]
        .get("reasoning_blocks")
        .is_none());
    assert!(encoded.body.get("__ccr_responses_request").is_none());
    assert!(encoded.body.get("__ccr_responses_response").is_none());

    // Also verify max_completion_tokens is updated in place when chat_body uses it.
    let completion_tokens_chat = json!({
        "model": "gpt-5.4",
        "stream": true,
        "max_completion_tokens": 4096,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let completion_passthrough = InboundPassthrough {
        openai_chat: Some(completion_tokens_chat),
        native_responses: None,
    };
    let encoded_ct = encode_for_provider(
        &provider,
        &request,
        &completion_passthrough,
        "openai,gpt-5.4",
        "gpt-5.4",
        true,
        &chain,
        &cache,
    )
    .await
    .expect("encode succeeds");
    assert_eq!(encoded_ct.body["max_completion_tokens"], 1024);
    assert!(encoded_ct.body.get("max_tokens").is_none());
}

#[tokio::test]
async fn openai_chat_forced_non_streaming_overrides_passthrough_stream_flag() {
    let provider = test_provider(
        "openai",
        "https://api.openai.com/v1",
        ProviderProtocol::Openai,
    );
    let cache = ThoughtSignatureCache::new();
    let chain = TransformerChain::new();
    let request = base_anthropic_request(
        "openai,gpt-5.4",
        vec![Message {
            role: "user".to_string(),
            content: json!("hello"),
            tool_call_id: None,
        }],
    );
    let passthrough = InboundPassthrough {
        openai_chat: Some(json!({
            "model": "gpt-5.4",
            "stream": true,
            "messages": [{"role": "user", "content": "hello"}]
        })),
        native_responses: None,
    };

    let encoded = encode_for_provider(
        &provider,
        &request,
        &passthrough,
        "openai,gpt-5.4",
        "gpt-5.4",
        false,
        &chain,
        &cache,
    )
    .await
    .expect("encode succeeds");

    assert!(!encoded.stream);
    assert_eq!(encoded.body["stream"], false);
}

#[tokio::test]
async fn openai_chat_toolcompress_preserves_strict_true() {
    let provider = test_provider(
        "openai",
        "https://api.openai.com/v1",
        ProviderProtocol::Openai,
    );
    let cache = ThoughtSignatureCache::new();
    let chain = TransformerChain::new().with_transformer(Arc::new(ToolCompressTransformer::new(
        CompressionLevel::High,
    )));

    let mut request = base_anthropic_request(
        "openai,gpt-5.4",
        vec![Message {
            role: "user".to_string(),
            content: json!("use tool"),
            tool_call_id: None,
        }],
    );
    request.tools = Some(vec![json!({
        "name": "exec_command",
        "description": "Long tool description that high compression strips.",
        "input_schema": {
            "type": "object",
            "properties": {
                "cmd": {"type": "string", "description": "Shell command to run"}
            },
            "required": ["cmd"]
        }
    })]);

    let passthrough = InboundPassthrough {
        openai_chat: Some(json!({
            "model": "gpt-5.4",
            "stream": false,
            "messages": [{"role": "user", "content": "use tool"}],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "exec_command",
                    "description": "Long tool description that high compression strips.",
                    "strict": true,
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "cmd": {"type": "string", "description": "Shell command to run"}
                        },
                        "required": ["cmd"]
                    }
                }
            }]
        })),
        native_responses: None,
    };

    let encoded = encode_for_provider(
        &provider,
        &request,
        &passthrough,
        "openai,gpt-5.4",
        "gpt-5.4",
        false,
        &chain,
        &cache,
    )
    .await
    .expect("encode succeeds");

    let func = &encoded.body["tools"][0]["function"];
    assert_eq!(func["name"], "exec_command");
    assert_eq!(func["strict"], true);
    assert!(func.get("description").is_none());
    assert!(func["parameters"]["properties"]["cmd"]
        .get("description")
        .is_none());
}

#[tokio::test]
async fn openai_chat_glm_keeps_caller_reasoning_effort_and_propagates_when_missing() {
    let provider = test_provider(
        "zai",
        "https://api.z.ai/api/paas/v4",
        ProviderProtocol::Openai,
    );
    let cache = ThoughtSignatureCache::new();
    let chain = TransformerChain::new().with_transformer(Arc::new(GlmTransformer::default()));

    let mut request = base_anthropic_request(
        "glm-5.2",
        vec![Message {
            role: "user".to_string(),
            content: json!("hi"),
            tool_call_id: None,
        }],
    );
    request
        .extra
        .insert("metadata".to_string(), json!({"user_id": "u1"}));

    // Caller omitted reasoning_effort -> GlmTransformer injects "medium", and removes metadata.
    let passthrough_missing = InboundPassthrough {
        openai_chat: Some(json!({
            "model": "glm-5.2",
            "stream": false,
            "metadata": {"user_id": "u1"},
            "messages": [{"role": "user", "content": "hi"}]
        })),
        native_responses: None,
    };
    let encoded_missing = encode_for_provider(
        &provider,
        &request,
        &passthrough_missing,
        "glm-5.2",
        "glm-5.2",
        false,
        &chain,
        &cache,
    )
    .await
    .expect("encode succeeds");
    assert_eq!(encoded_missing.body["reasoning_effort"], "medium");
    assert!(encoded_missing.body.get("metadata").is_none());

    // Caller explicitly set reasoning_effort: "high" -> kept instead of being clobbered.
    let passthrough_explicit = InboundPassthrough {
        openai_chat: Some(json!({
            "model": "glm-5.2",
            "stream": false,
            "reasoning_effort": "high",
            "messages": [{"role": "user", "content": "hi"}]
        })),
        native_responses: None,
    };
    let encoded_explicit = encode_for_provider(
        &provider,
        &request,
        &passthrough_explicit,
        "glm-5.2",
        "glm-5.2",
        false,
        &chain,
        &cache,
    )
    .await
    .expect("encode succeeds");
    assert_eq!(encoded_explicit.body["reasoning_effort"], "high");
}

#[tokio::test]
async fn openai_inbound_messages_propagates_extras_and_gemini_signatures() {
    let provider = test_provider(
        "gemini",
        "https://generativelanguage.googleapis.com/v1beta/openai",
        ProviderProtocol::Openai,
    );
    let cache = ThoughtSignatureCache::new();
    cache.record("call_1", "cached_sig_xyz");
    let chain = TransformerChain::new().with_transformer(Arc::new(CustomInjectingTransformer));

    let mut request = base_anthropic_request(
        "gemini,gemini-4-hydrogen",
        vec![Message {
            role: "assistant".to_string(),
            content: json!([
                {"type": "thinking", "thinking": "check tool", "signature": "anth_sig"},
                {"type": "tool_use", "id": "call_1", "name": "lookup", "input": {"q": "rust"}}
            ]),
            tool_call_id: None,
        }],
    );
    request.tools = Some(vec![json!({
        "name": "lookup",
        "description": "Search",
        "input_schema": {"type": "object", "properties": {"q": {"type": "string"}}}
    })]);
    request.extra.insert("top_p".to_string(), json!(0.85));
    request
        .extra
        .insert("stop_sequences".to_string(), json!(["END"]));
    request
        .extra
        .insert("tool_choice".to_string(), json!("any"));

    let encoded = encode_for_provider(
        &provider,
        &request,
        &InboundPassthrough::default(),
        "gemini,gemini-4-hydrogen",
        "gemini-4-hydrogen",
        false,
        &chain,
        &cache,
    )
    .await
    .expect("encode succeeds");

    assert_eq!(encoded.body["model"], "gemini-4-hydrogen");
    assert_eq!(encoded.body["top_p"], 0.85);
    assert_eq!(encoded.body["stop"], json!(["END"]));
    assert_eq!(encoded.body["tool_choice"], "required");
    assert_eq!(encoded.body["reasoning_split"], true);
    assert_eq!(encoded.body["reasoning_effort"], "high");
    assert!(encoded.body["messages"][0]
        .get("reasoning_blocks")
        .is_none());
    assert_eq!(
        encoded.body["messages"][0]["tool_calls"][0]["extra_content"]["google"]
            ["thought_signature"],
        "cached_sig_xyz"
    );
}

#[tokio::test]
async fn anthropic_encoder_preserves_extras_strips_openai_keys_and_never_synthesizes_controls() {
    let provider = test_provider(
        "anthropic",
        "https://api.anthropic.com",
        ProviderProtocol::Anthropic,
    );
    let cache = ThoughtSignatureCache::new();
    let chain = TransformerChain::new().with_transformer(Arc::new(CustomInjectingTransformer));

    // Case 1: direct Anthropic request (no role == "tool"), no thinking/output_config.
    let mut request = base_anthropic_request(
        "anthropic,claude-sonnet",
        vec![Message {
            role: "user".to_string(),
            content: json!("hi"),
            tool_call_id: None,
        }],
    );
    request
        .extra
        .insert("tool_choice".to_string(), json!({"type": "auto"}));
    request
        .extra
        .insert("stop_sequences".to_string(), json!(["STOP"]));
    request.extra.insert("top_p".to_string(), json!(0.95));
    request.extra.insert("top_k".to_string(), json!(40));
    request
        .extra
        .insert("metadata".to_string(), json!({"user_id": "abc"}));
    request
        .extra
        .insert("service_tier".to_string(), json!("auto"));
    request
        .extra
        .insert("__ccr_responses_request".to_string(), json!({"bad": true}));
    request
        .extra
        .insert("__ccr_responses_response".to_string(), json!({"bad": true}));

    let encoded = encode_for_provider(
        &provider,
        &request,
        &InboundPassthrough::default(),
        "anthropic,claude-sonnet",
        "claude-sonnet-4-6",
        true,
        &chain,
        &cache,
    )
    .await
    .expect("encode succeeds");

    assert!(encoded.stream);
    assert!(!encoded.preserve_responses_response);
    assert_eq!(encoded.body["model"], "claude-sonnet-4-6");
    assert_eq!(encoded.body["stream"], true);
    assert_eq!(encoded.body["tool_choice"], json!({"type": "auto"}));
    assert_eq!(encoded.body["stop_sequences"], json!(["STOP"]));
    assert_eq!(encoded.body["top_p"], 0.95);
    assert_eq!(encoded.body["top_k"], 40);
    assert_eq!(encoded.body["metadata"], json!({"user_id": "abc"}));
    assert_eq!(encoded.body["service_tier"], "auto");
    assert_eq!(encoded.body["reasoning_split"], true);
    assert!(encoded.body.get("reasoning_effort").is_none());
    assert!(encoded.body.get("reasoning").is_none());
    assert!(encoded.body.get("thinking").is_none());
    assert!(encoded.body.get("output_config").is_none());
    assert!(encoded.body.get("__ccr_responses_request").is_none());
    assert!(encoded.body.get("__ccr_responses_response").is_none());

    // Case 2: needs_normalization (role == "tool") preserves extras & thinking/output_config when present,
    // and never synthesizes them when absent (even on deepseek model names).
    let mut tool_req_no_controls = base_anthropic_request(
        "deepseek,deepseek-chat",
        vec![
            Message {
                role: "assistant".to_string(),
                content: json!([{"type": "tool_use", "id": "call_1", "name": "f", "input": {}}]),
                tool_call_id: None,
            },
            Message {
                role: "tool".to_string(),
                content: json!("ok"),
                tool_call_id: Some("call_1".to_string()),
            },
        ],
    );
    tool_req_no_controls
        .extra
        .insert("top_p".to_string(), json!(0.8));
    tool_req_no_controls
        .extra
        .insert("metadata".to_string(), json!({"trace": "t1"}));
    tool_req_no_controls
        .extra
        .insert("tool_choice".to_string(), json!({"type": "any"}));
    tool_req_no_controls
        .extra
        .insert("stop_sequences".to_string(), json!(["HALT"]));

    let encoded_no_ctrl = encode_for_provider(
        &provider,
        &tool_req_no_controls,
        &InboundPassthrough::default(),
        "deepseek,deepseek-chat",
        "deepseek-chat",
        false,
        &TransformerChain::new(),
        &cache,
    )
    .await
    .expect("encode succeeds");

    assert!(encoded_no_ctrl.body.get("thinking").is_none());
    assert!(encoded_no_ctrl.body.get("output_config").is_none());
    assert!(encoded_no_ctrl.body.get("reasoning_effort").is_none());
    assert_eq!(encoded_no_ctrl.body["top_p"], 0.8);
    assert_eq!(encoded_no_ctrl.body["metadata"], json!({"trace": "t1"}));
    assert_eq!(encoded_no_ctrl.body["tool_choice"], json!({"type": "any"}));
    assert_eq!(encoded_no_ctrl.body["stop_sequences"], json!(["HALT"]));

    // Case 3: needs_normalization restores original thinking & output_config verbatim.
    let mut tool_req_with_controls = tool_req_no_controls;
    tool_req_with_controls.thinking = Some(json!({"type": "enabled", "budget_tokens": 2048}));
    tool_req_with_controls.output_config = Some(json!({"effort": "high"}));

    let encoded_with_ctrl = encode_for_provider(
        &provider,
        &tool_req_with_controls,
        &InboundPassthrough::default(),
        "anthropic,claude-opus",
        "claude-opus-4-6",
        true,
        &TransformerChain::new(),
        &cache,
    )
    .await
    .expect("encode succeeds");

    assert_eq!(
        encoded_with_ctrl.body["thinking"],
        json!({"type": "enabled", "budget_tokens": 2048})
    );
    assert_eq!(
        encoded_with_ctrl.body["output_config"],
        json!({"effort": "high"})
    );
}

#[tokio::test]
async fn responses_encoder_rejects_native_payload_with_nonempty_chain() {
    let provider = test_provider(
        "meta",
        "https://api.meta.example/v1",
        ProviderProtocol::Responses,
    );
    let cache = ThoughtSignatureCache::new();
    let chain =
        TransformerChain::new().with_transformer(Arc::new(MaxTokenTransformer::new(512, false)));
    let request = base_anthropic_request(
        "meta,muse-spark",
        vec![Message {
            role: "user".to_string(),
            content: json!("hi"),
            tool_call_id: None,
        }],
    );
    let passthrough = InboundPassthrough {
        openai_chat: Some(
            json!({"model": "muse-spark", "messages": [{"role": "user", "content": "hi"}]}),
        ),
        native_responses: Some(json!({
            "model": "muse-spark",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
        })),
    };

    let err = encode_for_provider(
        &provider,
        &request,
        &passthrough,
        "meta,muse-spark",
        "muse-spark-1.1",
        false,
        &chain,
        &cache,
    )
    .await
    .err()
    .expect("must fail closed");

    assert_eq!(
        err.to_string(),
        "Responses provider 'meta' cannot apply request transformers to a native Responses payload"
    );
}

#[tokio::test]
async fn responses_encoder_preserves_native_and_converts_chat_and_anthropic() {
    let provider = test_provider(
        "meta",
        "https://api.meta.example/v1",
        ProviderProtocol::Responses,
    );
    let cache = ThoughtSignatureCache::new();
    let empty_chain = TransformerChain::new();

    // 1. Native Responses passthrough
    let request = base_anthropic_request(
        "meta,muse-spark",
        vec![Message {
            role: "user".to_string(),
            content: json!("hi"),
            tool_call_id: None,
        }],
    );
    let native_passthrough = InboundPassthrough {
        openai_chat: None,
        native_responses: Some(json!({
            "model": "client-model",
            "stream": true,
            "tool_choice": null,
            "previous_response_id": "resp_prev_1",
            "input": [{"role": "user", "content": [{"type": "input_file", "file_id": "file_9"}]}],
            "__ccr_responses_request": {"spoofed": 1},
            "__ccr_responses_response": {"spoofed": 2}
        })),
    };
    let encoded_native = encode_for_provider(
        &provider,
        &request,
        &native_passthrough,
        "meta,muse-spark",
        "muse-spark-1.1",
        true,
        &empty_chain,
        &cache,
    )
    .await
    .expect("native responses encode succeeds");

    assert!(!encoded_native.stream);
    assert!(encoded_native.preserve_responses_response);
    assert_eq!(encoded_native.body["model"], "muse-spark-1.1");
    assert_eq!(encoded_native.body["stream"], false);
    assert_eq!(encoded_native.body["previous_response_id"], "resp_prev_1");
    assert_eq!(
        encoded_native.body["input"][0]["content"][0]["file_id"],
        "file_9"
    );
    assert!(encoded_native.body.get("tool_choice").is_none());
    assert!(encoded_native.body.get("__ccr_responses_request").is_none());
    assert!(encoded_native
        .body
        .get("__ccr_responses_response")
        .is_none());

    // 2. OpenAI Chat passthrough -> Responses conversion (retains previous_response_id, response_format, parallel_tool_calls)
    let chat_passthrough = InboundPassthrough {
        openai_chat: Some(json!({
            "model": "muse-spark",
            "stream": true,
            "previous_response_id": "resp_chat_1",
            "parallel_tool_calls": false,
            "top_p": 0.7,
            "reasoning_effort": "high",
            "response_format": {
                "type": "json_schema",
                "json_schema": {"name": "out", "schema": {"type": "object"}, "strict": true}
            },
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "ping", "parameters": {"type": "object"}}}],
            "tool_choice": {"type": "function", "function": {"name": "ping"}}
        })),
        native_responses: None,
    };
    let encoded_chat = encode_for_provider(
        &provider,
        &request,
        &chat_passthrough,
        "meta,muse-spark",
        "muse-spark-1.1",
        true,
        &empty_chain,
        &cache,
    )
    .await
    .expect("chat-to-responses encode succeeds");

    assert!(!encoded_chat.stream);
    assert!(!encoded_chat.preserve_responses_response);
    assert_eq!(encoded_chat.body["model"], "muse-spark-1.1");
    assert_eq!(encoded_chat.body["stream"], false);
    assert_eq!(encoded_chat.body["previous_response_id"], "resp_chat_1");
    assert_eq!(encoded_chat.body["parallel_tool_calls"], false);
    assert_eq!(encoded_chat.body["top_p"], 0.7);
    assert_eq!(encoded_chat.body["reasoning"], json!({"effort": "high"}));
    assert_eq!(encoded_chat.body["text"]["format"]["type"], "json_schema");
    assert_eq!(encoded_chat.body["tools"][0]["name"], "ping");
    assert_eq!(
        encoded_chat.body["tool_choice"],
        json!({"type": "function", "name": "ping"})
    );

    // 3. Inbound /v1/messages -> Responses conversion
    let mut anth_req = base_anthropic_request(
        "meta,muse-spark",
        vec![Message {
            role: "user".to_string(),
            content: json!("ping"),
            tool_call_id: None,
        }],
    );
    anth_req.system = Some(json!("Be terse."));
    anth_req.tools = Some(vec![json!({
        "name": "ping",
        "description": "Ping",
        "input_schema": {"type": "object", "properties": {}}
    })]);
    anth_req.extra.insert("top_p".to_string(), json!(0.8));
    anth_req.extra.insert(
        "tool_choice".to_string(),
        json!({"type": "tool", "name": "ping"}),
    );

    let encoded_anth = encode_for_provider(
        &provider,
        &anth_req,
        &InboundPassthrough::default(),
        "meta,muse-spark",
        "muse-spark-1.1",
        true,
        &empty_chain,
        &cache,
    )
    .await
    .expect("anthropic-to-responses encode succeeds");

    assert!(!encoded_anth.stream);
    assert!(!encoded_anth.preserve_responses_response);
    assert_eq!(encoded_anth.body["model"], "muse-spark-1.1");
    assert_eq!(encoded_anth.body["stream"], false);
    assert_eq!(encoded_anth.body["max_output_tokens"], 4096);
    assert_eq!(encoded_anth.body["top_p"], 0.8);
    assert_eq!(encoded_anth.body["input"][0]["role"], "developer");
    assert_eq!(
        encoded_anth.body["tool_choice"],
        json!({"type": "function", "name": "ping"})
    );
}

#[tokio::test]
async fn apply_request_chain_maps_plugin_stage_error_to_plugin_rejected() {
    let chain = TransformerChain::new().with_transformer(Arc::new(FailingPluginTransformer));
    let err = apply_request_chain(chain, json!({"model": "x"}))
        .await
        .expect_err("plugin failure must error");

    assert!(
        matches!(err, TryRequestError::PluginRejected(_)),
        "expected PluginRejected, got: {err:?}"
    );
}

#[tokio::test]
async fn openai_chat_retranslates_messages_only_when_transformer_mutates_messages() {
    let provider = test_provider(
        "deepseek",
        "https://api.deepseek.com/v1",
        ProviderProtocol::Openai,
    );
    let cache = ThoughtSignatureCache::new();
    let chain = TransformerChain::new().with_transformer(Arc::new(DeepSeekTransformer));

    // DeepSeekTransformer injects a thinking block on assistant turns with tool_use when
    // none is present, which changes `after["messages"]` and triggers message re-translation
    // while keeping non-message OpenAI parameters intact.
    let request = base_anthropic_request(
        "deepseek,deepseek-reasoner",
        vec![
            Message {
                role: "user".to_string(),
                content: json!("run tool"),
                tool_call_id: None,
            },
            Message {
                role: "assistant".to_string(),
                content: json!([
                    {"type": "tool_use", "id": "call_1", "name": "ping", "input": {}}
                ]),
                tool_call_id: None,
            },
            Message {
                role: "tool".to_string(),
                content: json!("pong"),
                tool_call_id: Some("call_1".to_string()),
            },
        ],
    );
    let passthrough = InboundPassthrough {
        openai_chat: Some(json!({
            "model": "deepseek-reasoner",
            "stream": false,
            "seed": 99,
            "tool_choice": "auto",
            "messages": [
                {"role": "user", "content": "run tool"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "ping", "arguments": "{}"}
                    }]
                },
                {"role": "tool", "tool_call_id": "call_1", "content": "pong"}
            ]
        })),
        native_responses: None,
    };

    let encoded = encode_for_provider(
        &provider,
        &request,
        &passthrough,
        "deepseek,deepseek-reasoner",
        "deepseek-reasoner",
        false,
        &chain,
        &cache,
    )
    .await
    .expect("encode succeeds");

    assert_eq!(encoded.body["seed"], 99);
    assert_eq!(encoded.body["tool_choice"], "auto");
    assert_eq!(encoded.body["messages"][1]["reasoning_content"], " ");
}

#[test]
fn native_responses_request_for_model_rejects_non_object() {
    let err = super::super::responses_protocol::native_responses_request_for_model(
        &json!(["not", "an", "object"]),
        "muse-spark",
    )
    .expect_err("non-object must error");
    assert!(err.to_string().contains("JSON object"));
}
