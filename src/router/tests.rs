use super::openai_compat::internal_request_to_anthropic_request;
use super::responses_api::responses_request_to_openai_chat_request;
use super::translate_request::*;
use super::translate_response::*;
use super::*;

#[tokio::test]
async fn plugin_rejection_response_names_the_plugin() {
    let error = anyhow::Error::new(crate::transformer::PluginStageError {
        plugin: "redact-pii".to_string(),
        message: "plugin 'redact-pii': request stage timed out".to_string(),
    });
    let response = plugin_rejected_response(error, Some("primary,m"));
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response
            .headers()
            .get("x-ccr-served-route")
            .and_then(|value| value.to_str().ok()),
        Some("primary,m")
    );
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "transform_rejected");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("redact-pii"),
        "unexpected message: {body}"
    );
}

#[test]
fn test_normalize_string_content() {
    let content = serde_json::Value::String("Hello world".to_string());
    assert_eq!(
        normalize_message_content(&content),
        serde_json::Value::String("Hello world".to_string())
    );
}

#[test]
fn test_normalize_array_content() {
    let content = serde_json::json!([
        {"type": "text", "text": "Hello "},
        {"type": "text", "text": "world"}
    ]);
    assert_eq!(
        normalize_message_content(&content),
        serde_json::Value::String("Hello world".to_string())
    );
}

#[test]
fn test_translate_request_with_system() {
    let request = AnthropicRequest {
        model: "claude-sonnet-4-6".to_string(),
        messages: vec![Message {
            role: "human".to_string(),
            content: serde_json::Value::String("Hello".to_string()),
            tool_call_id: None,
        }],
        system: Some(serde_json::Value::String("You are Claude.".to_string())),
        max_tokens: Some(1000),
        temperature: Some(0.7),
        stream: Some(false),
        tools: None,
        extra: serde_json::Map::new(),
        thinking: None,
        output_config: None,
    };

    let openai_req = translate_request_anthropic_to_openai(&request, "gpt-4");

    assert_eq!(openai_req.messages.len(), 2);
    assert_eq!(openai_req.messages[0].role, "system");
    assert_eq!(
        openai_req.messages[0].content,
        Some(serde_json::Value::String("You are Claude.".to_string()))
    );
    assert_eq!(openai_req.messages[1].role, "user");
    assert_eq!(
        openai_req.messages[1].content,
        Some(serde_json::Value::String("Hello".to_string()))
    );
}

#[test]
fn test_translate_request_reasoning_model() {
    let request = AnthropicRequest {
        model: "deepseek-reasoner".to_string(),
        messages: vec![Message {
            role: "user".to_string(),
            content: serde_json::Value::String("Solve this.".to_string()),
            tool_call_id: None,
        }],
        system: None,
        max_tokens: Some(4000),
        temperature: None,
        stream: Some(true),
        tools: None,
        extra: serde_json::Map::new(),
        thinking: None,
        output_config: None,
    };

    let openai_req = translate_request_anthropic_to_openai(&request, "deepseek-reasoner");

    // Should use max_completion_tokens for reasoning models
    assert!(openai_req.max_tokens.is_none());
    assert_eq!(openai_req.max_completion_tokens, Some(4000));
    assert_eq!(openai_req.reasoning_effort, Some("high".to_string()));
}

#[test]
fn test_translate_response_with_reasoning() {
    let openai_resp = OpenAIResponse {
        id: "resp_123".to_string(),
        object: "chat.completion".to_string(),
        created: 1234567890,
        model: "deepseek-reasoner".to_string(),
        choices: vec![OpenAIChoice {
            index: 0,
            message: OpenAIResponseMessage {
                role: "assistant".to_string(),
                content: Some(serde_json::Value::String("The answer is 42.".to_string())),
                reasoning_content: Some("Let me think...".to_string()),
                refusal: None,
                tool_calls: None,
            },
            finish_reason: Some("stop".to_string()),
        }],
        usage: Some(OpenAIUsage {
            prompt_tokens: 10,
            completion_tokens: 20,
            prompt_tokens_details: None,
            completion_tokens_details: None,
        }),
        response_status: None,
        incomplete_details: None,
    };

    let anthropic_resp = translate_response_openai_to_anthropic(openai_resp, "deepseek-reasoner");

    // Reasoning from non-Anthropic providers is skipped (no thinking
    // signature → Anthropic SDK failures), so only the text block remains.
    assert_eq!(anthropic_resp.content.len(), 1);
    assert!(matches!(
        anthropic_resp.content[0],
        AnthropicContentBlock::Text { .. }
    ));
    assert_eq!(anthropic_resp.usage.input_tokens, 10);
    assert_eq!(anthropic_resp.usage.output_tokens, 20);
}

#[test]
fn test_translate_stream_chunk() {
    let chunk = OpenAIStreamChunk {
        id: "chunk_1".to_string(),
        object: "chat.completion.chunk".to_string(),
        created: 1234567890,
        model: "gpt-4".to_string(),
        choices: vec![OpenAIStreamChoice {
            index: 0,
            delta: OpenAIDelta {
                role: Some("assistant".to_string()),
                content: Some("Hello".to_string()),
                reasoning_content: None,
                tool_calls: None,
            },
            finish_reason: None,
        }],
        usage: None,
    };

    let mut state = StreamTranslationState::new();
    let events = translate_stream_chunk_to_anthropic(&chunk, &mut state);

    assert!(!events.is_empty());
    assert_eq!(events[0].event_type, "message_start");
    assert_eq!(events[1].event_type, "content_block_start");
    assert!(!state.is_first);
    assert!(state.text_block_started);
}

#[test]
fn test_translate_stream_chunk_with_reasoning() {
    let chunk = OpenAIStreamChunk {
        id: "chunk_1".to_string(),
        object: "chat.completion.chunk".to_string(),
        created: 1234567890,
        model: "deepseek-reasoner".to_string(),
        choices: vec![OpenAIStreamChoice {
            index: 0,
            delta: OpenAIDelta {
                role: None,
                content: None,
                reasoning_content: Some("Analyzing...".to_string()),
                tool_calls: None,
            },
            finish_reason: None,
        }],
        usage: None,
    };

    let mut state = StreamTranslationState::new();
    state.is_first = false;
    let events = translate_stream_chunk_to_anthropic(&chunk, &mut state);

    // Reasoning from non-Anthropic providers is intentionally skipped to
    // avoid Anthropic SDK parse failures (missing thinking signatures).
    assert!(events.is_empty());
}

#[test]
fn test_translate_stream_tool_calls() {
    let mut state = StreamTranslationState::new();

    // First chunk: message_start + text block start
    let first_chunk = OpenAIStreamChunk {
        id: "chunk_1".to_string(),
        object: "chat.completion.chunk".to_string(),
        created: 1234567890,
        model: "qwen-3.5".to_string(),
        choices: vec![OpenAIStreamChoice {
            index: 0,
            delta: OpenAIDelta {
                role: Some("assistant".to_string()),
                content: Some("I'll read the file.".to_string()),
                reasoning_content: None,
                tool_calls: None,
            },
            finish_reason: None,
        }],
        usage: None,
    };
    let events = translate_stream_chunk_to_anthropic(&first_chunk, &mut state);
    assert_eq!(events[0].event_type, "message_start");
    assert_eq!(events[1].event_type, "content_block_start");
    assert_eq!(events[2].event_type, "content_block_delta");

    // Second chunk: tool call start
    let tool_start_chunk = OpenAIStreamChunk {
        id: "chunk_1".to_string(),
        object: "chat.completion.chunk".to_string(),
        created: 1234567890,
        model: "qwen-3.5".to_string(),
        choices: vec![OpenAIStreamChoice {
            index: 0,
            delta: OpenAIDelta {
                role: None,
                content: None,
                reasoning_content: None,
                tool_calls: Some(vec![OpenAIStreamToolCall {
                    index: 0,
                    id: Some("call_abc".to_string()),
                    function: Some(OpenAIStreamToolFunction {
                        name: Some("bash".to_string()),
                        arguments: Some(String::new()),
                    }),
                }]),
            },
            finish_reason: None,
        }],
        usage: None,
    };
    let events = translate_stream_chunk_to_anthropic(&tool_start_chunk, &mut state);
    assert_eq!(events[0].event_type, "content_block_start");
    let block = events[0].content_block.as_ref().unwrap();
    assert_eq!(block["type"], "tool_use");
    assert_eq!(block["id"], "call_abc");
    assert_eq!(block["name"], "bash");
    assert_eq!(state.active_tool_indices, vec![1]);

    // Third chunk: tool call arguments
    let tool_args_chunk = OpenAIStreamChunk {
        id: "chunk_1".to_string(),
        object: "chat.completion.chunk".to_string(),
        created: 1234567890,
        model: "qwen-3.5".to_string(),
        choices: vec![OpenAIStreamChoice {
            index: 0,
            delta: OpenAIDelta {
                role: None,
                content: None,
                reasoning_content: None,
                tool_calls: Some(vec![OpenAIStreamToolCall {
                    index: 0,
                    id: None,
                    function: Some(OpenAIStreamToolFunction {
                        name: None,
                        arguments: Some("{\"command\":\"ls\"}".to_string()),
                    }),
                }]),
            },
            finish_reason: None,
        }],
        usage: None,
    };
    let events = translate_stream_chunk_to_anthropic(&tool_args_chunk, &mut state);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_type, "content_block_delta");
    let delta = events[0].delta.as_ref().unwrap();
    assert_eq!(delta["type"], "input_json_delta");
    assert_eq!(delta["partial_json"], "{\"command\":\"ls\"}");

    // Fourth chunk: finish_reason
    let finish_chunk = OpenAIStreamChunk {
        id: "chunk_1".to_string(),
        object: "chat.completion.chunk".to_string(),
        created: 1234567890,
        model: "qwen-3.5".to_string(),
        choices: vec![OpenAIStreamChoice {
            index: 0,
            delta: OpenAIDelta::default(),
            finish_reason: Some("tool_calls".to_string()),
        }],
        usage: None,
    };
    let events = translate_stream_chunk_to_anthropic(&finish_chunk, &mut state);
    // A finish chunk leaves blocks open so late argument frames are still
    // emitted; the terminal flush closes each block exactly once.
    assert!(
        events.is_empty(),
        "a finish chunk must not close blocks before the terminal: {events:?}"
    );
    assert_eq!(state.finish_reason.as_deref(), Some("tool_calls"));

    let stops = close_open_content_blocks(&mut state);
    assert_eq!(stops.len(), 2);
    assert_eq!(stops[0].event_type, "content_block_stop");
    assert_eq!(stops[0].index, Some(0));
    assert_eq!(stops[1].event_type, "content_block_stop");
    assert_eq!(stops[1].index, Some(1));
}

#[test]
fn test_translate_tool_result() {
    let request = AnthropicRequest {
        model: "claude-sonnet-4-6".to_string(),
        messages: vec![
            Message {
                role: "user".to_string(),
                content: serde_json::json!("What's 2+2?"),
                tool_call_id: None,
            },
            Message {
                role: "assistant".to_string(),
                content: serde_json::json!([{
                    "type": "tool_use",
                    "id": "toolu_123",
                    "name": "calculator",
                    "input": {"expression": "2+2"}
                }]),
                tool_call_id: None,
            },
            Message {
                role: "user".to_string(),
                content: serde_json::json!([{
                    "type": "tool_result",
                    "tool_use_id": "toolu_123",
                    "content": "4"
                }]),
                tool_call_id: None,
            },
        ],
        system: None,
        max_tokens: Some(1000),
        temperature: None,
        stream: None,
        tools: None,
        extra: serde_json::Map::new(),
        thinking: None,
        output_config: None,
    };

    let openai_req = translate_request_anthropic_to_openai(&request, "gpt-4");

    // Should have: user, assistant, tool messages
    let assistant_msg = openai_req
        .messages
        .iter()
        .find(|m| m.role == "assistant")
        .expect("Should have assistant message");
    let assistant_tool_calls = assistant_msg
        .tool_calls
        .as_ref()
        .expect("assistant should include tool_calls");
    assert_eq!(assistant_tool_calls.len(), 1);
    assert_eq!(assistant_tool_calls[0].id.as_deref(), Some("toolu_123"));
    assert_eq!(
        assistant_tool_calls[0]
            .function
            .as_ref()
            .map(|f| f.name.as_str()),
        Some("calculator")
    );

    let tool_msg = openai_req
        .messages
        .iter()
        .find(|m| m.role == "tool")
        .expect("Should have tool message");
    assert_eq!(
        tool_msg.content,
        Some(serde_json::Value::String("4".to_string()))
    );
    assert_eq!(tool_msg.tool_call_id, Some("toolu_123".to_string()));
}

#[test]
fn test_translate_reasoning_model_adds_reasoning_content_for_assistant_tool_calls() {
    let request = AnthropicRequest {
        model: "deepseek-reasoner".to_string(),
        messages: vec![Message {
            role: "assistant".to_string(),
            content: serde_json::json!([{
                "type": "tool_use",
                "id": "call_abc",
                "name": "calculator",
                "input": {"expression": "2+2"}
            }]),
            tool_call_id: None,
        }],
        system: None,
        max_tokens: Some(1000),
        temperature: None,
        stream: Some(false),
        tools: None,
        extra: serde_json::Map::new(),
        thinking: None,
        output_config: None,
    };

    let openai_req = translate_request_anthropic_to_openai(&request, "deepseek-reasoner");
    assert_eq!(openai_req.messages.len(), 1);
    let msg = &openai_req.messages[0];
    assert_eq!(msg.role, "assistant");
    assert_eq!(msg.reasoning_content.as_deref(), Some(""));
    assert!(msg.tool_calls.is_some());
}

#[test]
fn test_translate_preserves_tool_call_id_for_tool_role_message() {
    let request = AnthropicRequest {
        model: "deepseek-reasoner".to_string(),
        messages: vec![
            Message {
                role: "assistant".to_string(),
                content: serde_json::json!({
                    "tool_calls": [{
                        "id": "call_abc",
                        "type": "function",
                        "function": {
                            "name": "calculator",
                            "arguments": "{\"expression\":\"2+2\"}"
                        }
                    }]
                }),
                tool_call_id: None,
            },
            Message {
                role: "tool".to_string(),
                content: serde_json::Value::String("4".to_string()),
                tool_call_id: Some("call_abc".to_string()),
            },
        ],
        system: None,
        max_tokens: Some(1000),
        temperature: None,
        stream: Some(false),
        tools: None,
        extra: serde_json::Map::new(),
        thinking: None,
        output_config: None,
    };

    let openai_req = translate_request_anthropic_to_openai(&request, "deepseek-reasoner");
    let tool_msg = openai_req
        .messages
        .iter()
        .find(|m| m.role == "tool")
        .expect("expected tool message");

    assert_eq!(tool_msg.tool_call_id.as_deref(), Some("call_abc"));
    assert_eq!(
        tool_msg.content,
        Some(serde_json::Value::String("4".to_string()))
    );
}

#[test]
fn test_internal_request_to_anthropic_preserves_tool_call_id() {
    let internal = crate::frontend::InternalRequest {
        model: "deepseek,deepseek-reasoner".to_string(),
        messages: vec![
            crate::frontend::Message {
                role: "user".to_string(),
                content: serde_json::Value::String("use a tool".to_string()),
                tool_call_id: None,
            },
            crate::frontend::Message {
                role: "tool".to_string(),
                content: serde_json::Value::String("4".to_string()),
                tool_call_id: Some("call_abc".to_string()),
            },
        ],
        system: None,
        max_tokens: Some(512),
        temperature: None,
        stream: Some(false),
        tools: None,
        tool_choice: None,
        stop_sequences: None,
        extra_params: None,
    };

    let anthropic_req = internal_request_to_anthropic_request(internal);
    let tool_msg = anthropic_req
        .messages
        .iter()
        .find(|m| m.role == "tool")
        .expect("expected tool role message");
    assert_eq!(tool_msg.tool_call_id.as_deref(), Some("call_abc"));
}

#[test]
fn test_responses_request_normalizes_developer_role() {
    let request = serde_json::json!({
        "model": "mock,test-model",
        "stream": false,
        "input": [{
            "type": "message",
            "role": "developer",
            "content": [{"type": "input_text", "text": "Follow policy"}]
        }]
    });

    let openai = responses_request_to_openai_chat_request(&request).unwrap();
    let messages = openai
        .get("messages")
        .and_then(|v| v.as_array())
        .expect("messages array");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "system");
}

#[test]
fn test_responses_request_uses_max_completion_tokens() {
    let request = serde_json::json!({
        "model": "codex,gpt-5.5",
        "stream": false,
        "max_output_tokens": 128,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "Hello"}]
        }]
    });

    let openai = responses_request_to_openai_chat_request(&request).unwrap();
    assert_eq!(openai["max_completion_tokens"], 128);
    assert!(openai.get("max_tokens").is_none());
}

#[tokio::test]
async fn handle_messages_with_policy_and_context_keeps_pinned_snapshot_across_store() {
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let upstream_a = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_partial_json(serde_json::json!({"model": "model-a"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "snap-a",
            "object": "chat.completion",
            "created": 1234567890,
            "model": "model-a",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "from-pinned-a"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })))
        .expect(1)
        .mount(&upstream_a)
        .await;

    let upstream_b = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&upstream_b)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let path_a = dir.path().join("a.json");
    std::fs::write(
        &path_a,
        serde_json::to_vec(&serde_json::json!({
            "Providers": [{
                "name": "mock-a",
                "api_base_url": upstream_a.uri(),
                "api_key": "k-a",
                "models": ["model-a"]
            }],
            "Router": {"default": "mock-a,model-a"},
            "Presets": {
                "fast": {"route": "mock-a,model-a"}
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let config_a = crate::config::Config::from_file(path_a.to_str().unwrap()).unwrap();
    let state = AppState::from_config(config_a).unwrap();
    let pinned_policy = state.policy_snapshot();
    let preset_route = pinned_policy
        .config
        .get_preset("fast")
        .expect("preset in policy A")
        .route
        .clone();

    let path_b = dir.path().join("b.json");
    std::fs::write(
        &path_b,
        serde_json::to_vec(&serde_json::json!({
            "Providers": [{
                "name": "mock-b",
                "api_base_url": upstream_b.uri(),
                "api_key": "k-b",
                "models": ["model-b"]
            }],
            "Router": {"default": "mock-b,model-b"}
        }))
        .unwrap(),
    )
    .unwrap();
    let config_b = crate::config::Config::from_file(path_b.to_str().unwrap()).unwrap();
    let next_policy = crate::config::RuntimePolicy::from_config(config_b).unwrap();
    state.policy.store(Arc::new(next_policy));

    let request = AnthropicRequest {
        model: preset_route,
        messages: vec![Message {
            role: "user".to_string(),
            content: serde_json::Value::String("hello".to_string()),
            tool_call_id: None,
        }],
        system: None,
        max_tokens: Some(32),
        temperature: None,
        stream: Some(false),
        tools: None,
        extra: serde_json::Map::new(),
        thinking: None,
        output_config: None,
    };

    let response = handle_messages_with_policy_and_context(
        state,
        pinned_policy,
        HeaderMap::new(),
        request,
        InboundPassthrough::default(),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["content"][0]["text"], "from-pinned-a");

    upstream_a.verify().await;
    upstream_b.verify().await;
}
