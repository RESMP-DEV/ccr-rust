// SPDX-License-Identifier: AGPL-3.0-or-later

use axum::{
    body::{to_bytes, Body},
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};

use super::{
    convert_openai_json_response_to_responses, convert_openai_stream_response_to_responses,
    decode_request_body, parse_json_payload, responses_request_to_openai_chat_request,
    DecodeRequestBodyError, ResponsesBodyBudget,
};
use crate::router::{openai_compat::handle_responses_chat_completions, AppState};

fn body_read_error_status(error: &(dyn std::error::Error + 'static)) -> StatusCode {
    if error
        .source()
        .is_some_and(|source| source.is::<http_body_util::LengthLimitError>())
    {
        StatusCode::PAYLOAD_TOO_LARGE
    } else {
        StatusCode::BAD_REQUEST
    }
}

fn decode_error_status(error: &DecodeRequestBodyError) -> StatusCode {
    if error.is_payload_too_large() {
        StatusCode::PAYLOAD_TOO_LARGE
    } else if matches!(error, DecodeRequestBodyError::UnsupportedEncoding(_)) {
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    } else {
        StatusCode::BAD_REQUEST
    }
}

#[derive(Clone, Default)]
pub(super) struct ResponsesCustomToolNames(pub(super) std::collections::HashSet<String>);

pub(super) fn responses_custom_tool_names(
    parts: &axum::http::response::Parts,
) -> std::collections::HashSet<String> {
    parts
        .extensions
        .get::<ResponsesCustomToolNames>()
        .map(|names| names.0.clone())
        .unwrap_or_default()
}

fn collect_custom_tool_names(
    tools: Option<&serde_json::Value>,
    names: &mut std::collections::HashSet<String>,
) {
    let mut stack = Vec::new();
    if let Some(root) = tools {
        stack.push(root);
    }
    while let Some(current) = stack.pop() {
        let Some(items) = current.as_array() else {
            continue;
        };
        for tool in items {
            let tool_type = tool.get("type").and_then(|value| value.as_str());
            if tool_type == Some("custom") {
                if let Some(name) = tool
                    .get("name")
                    .and_then(|value| value.as_str())
                    .filter(|name| !name.is_empty())
                {
                    names.insert(name.to_string());
                }
            } else if tool_type == Some("namespace") {
                if let Some(nested) = tool.get("tools") {
                    stack.push(nested);
                }
            }
        }
    }
}

pub(super) fn extract_custom_tool_names(
    request_body: &serde_json::Value,
) -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    collect_custom_tool_names(request_body.get("tools"), &mut names);
    names
}

pub(super) fn unwrap_custom_tool_input(arguments: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(serde_json::Value::Object(map)) => {
            if let Some(value) = map.get("input") {
                if let Some(s) = value.as_str() {
                    return s.to_string();
                }
                if !value.is_null() {
                    return value.to_string();
                }
            }
            if map.len() == 1 {
                if let Some(serde_json::Value::String(s)) = map.values().next() {
                    return s.clone();
                }
            }
            arguments.to_string()
        }
        Ok(serde_json::Value::String(s)) => s,
        _ => arguments.to_string(),
    }
}

pub(super) fn openai_tool_call_to_responses_item(
    call_id: &str,
    name: &str,
    arguments: &str,
    custom_tool_names: &std::collections::HashSet<String>,
) -> serde_json::Value {
    if !name.is_empty() && custom_tool_names.contains(name) {
        serde_json::json!({
            "id": call_id,
            "type": "custom_tool_call",
            "status": "completed",
            "call_id": call_id,
            "name": name,
            "input": unwrap_custom_tool_input(arguments)
        })
    } else {
        serde_json::json!({
            "id": call_id,
            "type": "function_call",
            "call_id": call_id,
            "name": name,
            "arguments": arguments
        })
    }
}

/// Handle OpenAI Responses API requests.
pub async fn handle_responses(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let max_body_bytes = state.config.max_request_body_bytes();
    let body_bytes = match to_bytes(body, max_body_bytes).await {
        Ok(bytes) => bytes,
        Err(err) => {
            let status = body_read_error_status(&err);
            return (
                status,
                Json(serde_json::json!({
                    "error": {
                        "message": format!(
                            "Failed to read request body (limit {} bytes): {}; raise MAX_REQUEST_BODY_BYTES in the ccr-rust config if this is a legitimate large agent request",
                            max_body_bytes, err
                        )
                    }
                })),
            )
                .into_response();
        }
    };

    let decoded = match decode_request_body(&body_bytes, &headers, max_body_bytes) {
        Ok(bytes) => bytes,
        Err(err) => {
            return (
                decode_error_status(&err),
                Json(serde_json::json!({"error": {"message": err.to_string()}})),
            )
                .into_response();
        }
    };

    let request_body = match parse_json_payload(&decoded) {
        Ok(value) => value,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": {"message": err}})),
            )
                .into_response();
        }
    };

    let stream_requested = request_body
        .get("stream")
        .and_then(|value| value.as_bool())
        .unwrap_or(true);

    let openai_chat_request = match responses_request_to_openai_chat_request(&request_body) {
        Ok(request) => request,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": {"message": err}})),
            )
                .into_response();
        }
    };

    let custom_tool_names = extract_custom_tool_names(&request_body);

    let mut openai_response = handle_responses_chat_completions(
        State(state),
        headers,
        Json(openai_chat_request),
        request_body,
    )
    .await;
    openai_response
        .extensions_mut()
        .insert(ResponsesBodyBudget(max_body_bytes));
    openai_response
        .extensions_mut()
        .insert(ResponsesCustomToolNames(custom_tool_names));

    if stream_requested {
        convert_openai_stream_response_to_responses(openai_response).await
    } else {
        convert_openai_json_response_to_responses(openai_response).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn responses_requests_require_valid_input_or_instructions() {
        let missing = responses_request_to_openai_chat_request(&json!({"model": "test"}));
        assert_eq!(
            missing.unwrap_err(),
            "responses request requires 'input' or 'instructions'"
        );

        let invalid = responses_request_to_openai_chat_request(&json!({
            "model": "test",
            "input": {"unexpected": true}
        }));
        assert_eq!(
            invalid.unwrap_err(),
            "responses request 'input' must be text or an array"
        );

        let reasoning = responses_request_to_openai_chat_request(&json!({
            "model": "test",
            "input": "think carefully",
            "reasoning": {"effort": "high", "summary": "detailed"}
        }))
        .unwrap();
        assert_eq!(reasoning["reasoning_effort"], "high");
        assert!(reasoning.get("reasoning").is_none());
        let default_reasoning = responses_request_to_openai_chat_request(&json!({
            "model": "test",
            "input": "think carefully",
            "reasoning": {"summary": "auto"}
        }))
        .unwrap();
        assert!(default_reasoning.get("reasoning_effort").is_none());

        let invalid_reasoning = responses_request_to_openai_chat_request(&json!({
            "model": "test",
            "input": "think carefully",
            "reasoning": {"effort": 7}
        }));
        assert_eq!(
            invalid_reasoning.unwrap_err(),
            "responses request 'reasoning.effort' must be a string"
        );

        for invalid_tools in [json!(null), json!({}), json!([null]), json!(["tool"])] {
            let invalid = responses_request_to_openai_chat_request(&json!({
                "model": "test",
                "input": "use tools",
                "tools": invalid_tools
            }));
            assert!(invalid.is_err());
        }

        for invalid_choice in [json!(""), json!(7), json!({}), json!({"type": ""})] {
            let invalid = responses_request_to_openai_chat_request(&json!({
                "model": "test",
                "input": "use tools",
                "tool_choice": invalid_choice
            }));
            assert_eq!(
                invalid.unwrap_err(),
                "responses request 'tool_choice' must be a non-empty string or typed object"
            );
        }

        let invalid_function_tool = responses_request_to_openai_chat_request(&json!({
            "model": "test",
            "input": "use tools",
            "tools": [{"type": "function", "name": ""}]
        }));
        assert_eq!(
            invalid_function_tool.unwrap_err(),
            "responses function tools require a non-empty string 'name'"
        );

        let invalid_function_choice = responses_request_to_openai_chat_request(&json!({
            "model": "test",
            "input": "use tools",
            "tool_choice": {"type": "function"}
        }));
        assert_eq!(
            invalid_function_choice.unwrap_err(),
            "responses function tool choices require a non-empty string 'name'"
        );
    }

    #[test]
    fn zstd_request_decompression_is_bounded() {
        let limit = 4096_usize;
        let encoded =
            zstd::stream::encode_all(std::io::Cursor::new(vec![0_u8; limit + 1]), 1).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_ENCODING,
            axum::http::HeaderValue::from_static("zstd"),
        );

        let error = decode_request_body(&encoded, &headers, limit).unwrap_err();
        assert!(error.contains("exceeds"));
        assert!(error.contains("MAX_REQUEST_BODY_BYTES"));
        assert_eq!(decode_error_status(&error), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn zstd_request_within_configured_limit_decodes() {
        let limit = 8192_usize;
        let encoded =
            zstd::stream::encode_all(std::io::Cursor::new(vec![0_u8; limit - 1]), 1).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_ENCODING,
            axum::http::HeaderValue::from_static("zstd"),
        );

        let decoded = decode_request_body(&encoded, &headers, limit).unwrap();
        assert_eq!(decoded.len(), limit - 1);
    }

    #[test]
    fn zstd_request_rejects_frames_above_window_limit() {
        let mut encoder = zstd::stream::Encoder::new(Vec::new(), 1).unwrap();
        encoder.include_contentsize(false).unwrap();
        encoder.long_distance_matching(true).unwrap();
        encoder
            .window_log(super::super::MAX_RESPONSES_ZSTD_WINDOW_LOG + 1)
            .unwrap();
        std::io::Write::write_all(&mut encoder, b"small request").unwrap();
        let encoded = encoder.finish().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_ENCODING,
            axum::http::HeaderValue::from_static("zstd"),
        );

        let error = decode_request_body(&encoded, &headers, 4096).unwrap_err();

        assert!(
            error.contains("requires too much memory"),
            "unexpected zstd error: {error}"
        );
    }

    #[test]
    fn unsupported_content_encoding_maps_to_unsupported_media_type() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_ENCODING,
            axum::http::HeaderValue::from_static("gzip"),
        );

        let error = decode_request_body(b"{}", &headers, 4096).unwrap_err();

        assert_eq!(
            decode_error_status(&error),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
    }

    #[tokio::test]
    async fn oversized_request_body_maps_to_payload_too_large() {
        let limit = 4096_usize;
        let error = to_bytes(Body::from(vec![0_u8; limit + 1]), limit)
            .await
            .unwrap_err();

        assert_eq!(
            body_read_error_status(&error),
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    #[test]
    fn extract_custom_tool_names_collects_top_level_and_namespaced_custom_tools() {
        let body = json!({
            "tools": [
                {"type": "function", "name": "exec_command"},
                {"type": "custom", "name": "apply_patch"},
                {"type": "custom", "name": ""},
                {
                    "type": "namespace",
                    "name": "editing",
                    "tools": [
                        {"type": "custom", "name": "ns_patch"},
                        {"type": "function", "name": "ns_fn"}
                    ]
                }
            ]
        });

        let names = extract_custom_tool_names(&body);
        assert_eq!(names.len(), 2);
        assert!(names.contains("apply_patch"));
        assert!(names.contains("ns_patch"));
        assert!(!names.contains("exec_command"));
        assert!(!names.contains("ns_fn"));
    }

    #[test]
    fn extract_custom_tool_names_handles_deeply_nested_namespaces() {
        let mut inner = json!([{"type": "custom", "name": "deep_patch"}]);
        for level in 0..128 {
            inner = json!([{
                "type": "namespace",
                "name": format!("ns_{level}"),
                "tools": inner
            }]);
        }
        let body = json!({ "tools": inner });
        let names = extract_custom_tool_names(&body);
        assert_eq!(names.len(), 1);
        assert!(names.contains("deep_patch"));
    }

    #[test]
    fn unwrap_custom_tool_input_handles_expected_shapes() {
        assert_eq!(
            unwrap_custom_tool_input(r#"{"input":"*** Begin Patch\n*** End Patch"}"#),
            "*** Begin Patch\n*** End Patch"
        );
        assert_eq!(unwrap_custom_tool_input(r#"{"input":42}"#), "42");
        assert_eq!(
            unwrap_custom_tool_input(r#"{"patch":"diff --git a b"}"#),
            "diff --git a b"
        );
        assert_eq!(unwrap_custom_tool_input(r#""raw string""#), "raw string");
        assert_eq!(
            unwrap_custom_tool_input(r#"{"a":"1","b":"2"}"#),
            r#"{"a":"1","b":"2"}"#
        );
        assert_eq!(unwrap_custom_tool_input("raw text"), "raw text");
    }
}
