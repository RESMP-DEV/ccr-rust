use super::*;

#[test]
fn preserved_items_reserve_their_output_indices() {
    let preserved = serde_json::json!({
        "id": "resp_preserved",
        "output": [
            {"id": "item_0", "type": "reasoning", "summary": []},
            {"id": "item_1", "type": "message", "role": "assistant", "content": []}
        ]
    });
    let mut converter = ResponsesStreamConverter::new(Some(preserved));
    let frame = serde_json::json!({
        "id": "resp_preserved",
        "choices": []
    });

    converter.push_frame(None, &frame.to_string());

    assert_eq!(converter.next_output_index, 2);
}

#[test]
fn signed_streaming_reasoning_is_replayable() {
    let mut converter = ResponsesStreamConverter::new(None);
    let frames = [
        serde_json::json!({
            "id": "resp_signed",
            "choices": [{
                "delta": {"reasoning_block_index": 0}
            }]
        }),
        serde_json::json!({
            "id": "resp_signed",
            "choices": [{
                "delta": {"reasoning_content": "Select the tool."}
            }]
        }),
        serde_json::json!({
            "id": "resp_signed",
            "choices": [{
                "delta": {"reasoning_signature": "sig-1"}
            }]
        }),
        serde_json::json!({
            "id": "resp_signed",
            "choices": [{
                "delta": {"reasoning_block_index": 2}
            }]
        }),
        serde_json::json!({
            "id": "resp_signed",
            "choices": [{
                "delta": {"reasoning_content": "Use the result."}
            }]
        }),
        serde_json::json!({
            "id": "resp_signed",
            "choices": [{
                "delta": {"reasoning_signature": "sig-2"}
            }]
        }),
    ];
    for frame in frames {
        converter.push_frame(None, &frame.to_string());
    }
    let output = converter.finish();

    let mut done_item = None;
    for line in output.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        let event: serde_json::Value = serde_json::from_str(data).unwrap();
        if event["type"] == "response.output_item.done" {
            done_item = Some(event["item"].clone());
        }
    }
    let item = done_item.expect("reasoning output item should complete");
    assert_eq!(item["type"], "reasoning");
    assert_eq!(
        item["content"][0]["text"],
        "Select the tool.\n\nUse the result."
    );
    let blocks: Vec<serde_json::Value> =
        serde_json::from_str(item["encrypted_content"].as_str().unwrap()).unwrap();
    assert_eq!(blocks[0]["thinking"], "Select the tool.");
    assert_eq!(blocks[0]["signature"], "sig-1");
    assert_eq!(blocks[1]["thinking"], "Use the result.");
    assert_eq!(blocks[1]["signature"], "sig-2");
}

mod tool_argument_tests {
    use super::*;

    fn data_events(output: &str) -> Vec<serde_json::Value> {
        output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str(data).ok())
            .collect()
    }

    fn tool_call_frame(arguments: &str) -> String {
        serde_json::json!({
            "id": "resp_tool_args",
            "choices": [{
                "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "get_blob", "arguments": arguments}
                }]}
            }]
        })
        .to_string()
    }

    fn function_call_done(events: &[serde_json::Value]) -> Option<&serde_json::Value> {
        events.iter().find(|event| {
            event["type"] == "response.output_item.done" && event["item"]["type"] == "function_call"
        })
    }

    #[test]
    fn truncated_tool_arguments_fail_instead_of_completing() {
        let mut converter = ResponsesStreamConverter::new(None);
        converter.push_frame(None, &tool_call_frame("{\"blob\":\"alpha-42\""));
        let output = converter.finish();

        let events = data_events(&output);
        let failed = events
            .iter()
            .find(|event| event["type"] == "response.failed")
            .expect("truncated arguments must fail the response");
        assert_eq!(failed["response"]["status"], "failed");
        let message = failed["response"]["error"]["message"]
            .as_str()
            .expect("failed event carries an error message");
        assert!(
            message.contains("invalid arguments for function call get_blob"),
            "message must name the function: {message}"
        );
        assert!(
            message.contains("EOF while parsing an object"),
            "message must name the parse failure: {message}"
        );
        assert!(
            events
                .iter()
                .all(|event| event["type"] != "response.completed"),
            "a failed stream must not also complete: {output}"
        );
        assert!(
            function_call_done(&events).is_none(),
            "the truncated function call must not be emitted as done: {output}"
        );
    }

    #[test]
    fn truncated_tool_does_not_emit_message_item_done_before_response_failed() {
        let mut converter = ResponsesStreamConverter::new(None);
        converter.push_frame(
            None,
            &serde_json::json!({
                "id": "resp_partial",
                "choices": [{"delta": {"content": "Running command..."}}]
            })
            .to_string(),
        );
        converter.push_frame(None, &tool_call_frame("{\"cmd\":\"pwd\""));
        let output = converter.finish();

        let events = data_events(&output);
        assert!(events.iter().any(|e| e["type"] == "response.failed"));
        assert!(
            events
                .iter()
                .all(|e| e["type"] != "response.output_item.done"),
            "failed stream must not commit preceding message items: {output}"
        );
    }

    #[test]
    fn parallel_tool_calls_without_index_stay_separate() {
        let mut converter = ResponsesStreamConverter::new(None);
        converter.push_frame(
            None,
            &serde_json::json!({
                "id": "resp_gemini",
                "choices": [{"delta": {"tool_calls": [{
                    "id": "call_a",
                    "type": "function",
                    "function": {"name": "exec_command", "arguments": "{\"cmd\":\"pwd\"}"}
                }]}}]
            })
            .to_string(),
        );
        converter.push_frame(
            None,
            &serde_json::json!({
                "id": "resp_gemini",
                "choices": [{"delta": {"tool_calls": [{
                    "id": "call_b",
                    "type": "function",
                    "function": {"name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"}
                }]}}]
            })
            .to_string(),
        );
        let output = converter.finish();

        let events = data_events(&output);
        let calls: Vec<_> = events
            .iter()
            .filter(|e| {
                e["type"] == "response.output_item.done" && e["item"]["type"] == "function_call"
            })
            .collect();
        assert_eq!(calls.len(), 2, "expected 2 function_call items: {output}");
        assert_eq!(calls[0]["item"]["call_id"], "call_a");
        assert_eq!(calls[0]["item"]["arguments"], "{\"cmd\":\"pwd\"}");
        assert_eq!(calls[1]["item"]["call_id"], "call_b");
        assert_eq!(calls[1]["item"]["arguments"], "{\"cmd\":\"ls\"}");
        assert!(events.iter().any(|e| e["type"] == "response.completed"));
        assert!(events.iter().all(|e| e["type"] != "response.failed"));
    }

    #[test]
    fn valid_tool_arguments_keep_the_completed_item_unchanged() {
        let mut converter = ResponsesStreamConverter::new(None);
        let arguments = "{\"blob\":\"alpha-42\"}";
        converter.push_frame(None, &tool_call_frame(arguments));
        let output = converter.finish();

        let events = data_events(&output);
        let done = function_call_done(&events).expect("valid function call must complete");
        assert_eq!(done["output_index"], 0);
        assert_eq!(
            done["item"],
            serde_json::json!({
                "id": "call_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": "get_blob",
                "arguments": arguments
            })
        );
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "response.completed"),
            "valid arguments must still complete the response: {output}"
        );
        assert!(
            events
                .iter()
                .all(|event| event["type"] != "response.failed"),
            "valid arguments must not fail: {output}"
        );
    }

    #[test]
    fn empty_tool_arguments_emit_an_empty_object_delta() {
        let mut converter = ResponsesStreamConverter::new(None);
        converter.push_frame(None, &tool_call_frame(""));
        let output = converter.finish();

        let events = data_events(&output);
        let delta = events
            .iter()
            .find(|event| event["type"] == "response.function_call_arguments.delta")
            .expect("empty arguments must emit a delta");
        assert_eq!(delta["delta"], "{}");
        let done = function_call_done(&events).expect("empty arguments must complete the item");
        let arguments = done["item"]["arguments"]
            .as_str()
            .expect("completed item carries arguments");
        assert_eq!(arguments, "{}");
        serde_json::from_str::<serde_json::Value>(arguments)
            .expect("completed item arguments must be valid JSON");
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "response.completed"),
            "empty arguments must complete the response: {output}"
        );
        assert!(
            events
                .iter()
                .all(|event| event["type"] != "response.failed"),
            "empty arguments must not fail: {output}"
        );
    }

    #[test]
    fn non_function_items_are_unaffected_by_argument_validation() {
        let mut converter = ResponsesStreamConverter::new(None);
        converter.push_frame(
            None,
            &serde_json::json!({
                "id": "resp_message",
                "choices": [{"delta": {"content": "hello"}}]
            })
            .to_string(),
        );
        let output = converter.finish();

        let events = data_events(&output);
        let done = events
            .iter()
            .find(|event| event["type"] == "response.output_item.done")
            .expect("message item must complete");
        assert_eq!(done["item"]["type"], "message");
        assert_eq!(done["item"]["content"][0]["text"], "hello");
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "response.completed"),
            "message output must still complete the response: {output}"
        );
        assert!(
            events
                .iter()
                .all(|event| event["type"] != "response.failed"),
            "message output must not fail: {output}"
        );
    }

    #[test]
    fn custom_tool_stream_unwraps_input_and_preserves_parallel_function_call() {
        let custom_tools = std::collections::HashSet::from(["apply_patch".to_string()]);
        let mut converter =
            ResponsesStreamConverter::new(None).with_custom_tool_names(custom_tools);
        let frames = [
            serde_json::json!({
                "id": "resp_custom_stream",
                "choices": [{"delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_patch",
                    "type": "function",
                    "function": {"name": "", "arguments": ""}
                }]}}]
            }),
            serde_json::json!({
                "id": "resp_custom_stream",
                "choices": [{"delta": {"tool_calls": [{
                    "index": 0,
                    "function": {"name": "apply_patch", "arguments": "{\"input\":\"*** Begin Patch\\n"}
                }]}}]
            }),
            serde_json::json!({
                "id": "resp_custom_stream",
                "choices": [{"delta": {"tool_calls": [{
                    "index": 0,
                    "function": {"arguments": "*** End Patch\"}"}
                }]}}]
            }),
            serde_json::json!({
                "id": "resp_custom_stream",
                "choices": [{"delta": {"tool_calls": [{
                    "index": 1,
                    "id": "call_exec",
                    "type": "function",
                    "function": {"name": "exec_command", "arguments": "{\"cmd\":\"pwd\"}"}
                }]}}]
            }),
        ];

        let mut output = String::new();
        for frame in frames {
            output.push_str(&converter.push_frame(None, &frame.to_string()));
        }
        output.push_str(&converter.finish());

        let events = data_events(&output);
        let arg_deltas: Vec<_> = events
            .iter()
            .filter(|e| e["type"] == "response.function_call_arguments.delta")
            .collect();
        assert_eq!(
            arg_deltas.len(),
            1,
            "only exec_command should emit function_call_arguments.delta: {output}"
        );
        assert_eq!(arg_deltas[0]["item_id"], "call_exec");
        assert_eq!(arg_deltas[0]["delta"], "{\"cmd\":\"pwd\"}");

        let patch_added = events
            .iter()
            .find(|e| e["type"] == "response.output_item.added" && e["item"]["id"] == "call_patch")
            .expect("apply_patch must emit output_item.added");
        assert_eq!(
            patch_added["item"],
            serde_json::json!({
                "id": "call_patch",
                "type": "custom_tool_call",
                "status": "in_progress",
                "call_id": "call_patch",
                "name": "apply_patch",
                "input": ""
            })
        );

        let patch_done = events
            .iter()
            .find(|e| e["type"] == "response.output_item.done" && e["item"]["id"] == "call_patch")
            .expect("apply_patch must emit output_item.done");
        let expected_patch_item = serde_json::json!({
            "id": "call_patch",
            "type": "custom_tool_call",
            "status": "completed",
            "call_id": "call_patch",
            "name": "apply_patch",
            "input": "*** Begin Patch\n*** End Patch"
        });
        assert_eq!(patch_done["item"], expected_patch_item);

        let exec_done = events
            .iter()
            .find(|e| e["type"] == "response.output_item.done" && e["item"]["id"] == "call_exec")
            .expect("exec_command must emit output_item.done");
        assert_eq!(exec_done["item"]["type"], "function_call");
        assert_eq!(exec_done["item"]["arguments"], "{\"cmd\":\"pwd\"}");

        let completed = events
            .iter()
            .find(|e| e["type"] == "response.completed")
            .expect("stream must complete");
        assert_eq!(completed["response"]["output"][0], exec_done["item"]);
        assert_eq!(completed["response"]["output"][1], expected_patch_item);
    }

    #[test]
    fn truncated_custom_tool_json_fails_without_committing_message() {
        let custom_tools = std::collections::HashSet::from(["apply_patch".to_string()]);
        let mut converter =
            ResponsesStreamConverter::new(None).with_custom_tool_names(custom_tools);
        converter.push_frame(
            None,
            &serde_json::json!({
                "id": "resp_custom_fail",
                "choices": [{"delta": {"content": "Applying patch..."}}]
            })
            .to_string(),
        );
        converter.push_frame(
            None,
            &serde_json::json!({
                "id": "resp_custom_fail",
                "choices": [{"delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_patch",
                    "type": "function",
                    "function": {"name": "apply_patch", "arguments": "{\"input\":\"*** Begin Patch"}
                }]}}]
            })
            .to_string(),
        );
        let output = converter.finish();

        let events = data_events(&output);
        let failed = events
            .iter()
            .find(|e| e["type"] == "response.failed")
            .expect("truncated custom tool arguments must fail");
        assert_eq!(
            failed["response"]["error"]["code"],
            "invalid_tool_arguments"
        );
        assert!(
            events
                .iter()
                .all(|e| e["type"] != "response.output_item.done"),
            "failed custom tool stream must not commit preceding message items: {output}"
        );
    }

    #[test]
    fn non_streaming_response_maps_custom_tools_when_listed() {
        let openai = serde_json::json!({
            "id": "resp_non_stream",
            "created": 123,
            "model": "gemini-2.5-pro",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_patch",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": "{\"input\":\"*** Begin Patch\\n*** End Patch\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let custom_tools = std::collections::HashSet::from(["apply_patch".to_string()]);
        let custom_resp = crate::router::responses_api::openai_chat_completion_to_responses_json_with_custom_tools(
            &openai,
            None,
            &custom_tools,
        );
        assert_eq!(
            custom_resp["output"][1],
            serde_json::json!({
                "id": "call_patch",
                "type": "custom_tool_call",
                "status": "completed",
                "call_id": "call_patch",
                "name": "apply_patch",
                "input": "*** Begin Patch\n*** End Patch"
            })
        );

        let fn_resp =
            crate::router::responses_api::openai_chat_completion_to_responses_json(&openai, None);
        assert_eq!(fn_resp["output"][1]["type"], "function_call");
        assert_eq!(
            fn_resp["output"][1]["arguments"],
            "{\"input\":\"*** Begin Patch\\n*** End Patch\"}"
        );
    }
}

mod truncation_tests {
    use super::*;

    fn data_events(output: &str) -> Vec<serde_json::Value> {
        output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str(data).ok())
            .collect()
    }

    fn terminal_event<'a>(
        events: &'a [serde_json::Value],
        event_type: &str,
    ) -> Option<&'a serde_json::Value> {
        events.iter().find(|event| event["type"] == event_type)
    }

    fn push(converter: &mut ResponsesStreamConverter, frame: serde_json::Value) -> String {
        converter.push_frame(None, &frame.to_string())
    }

    fn assert_incomplete_reason(output: &str, reason: &str) {
        let events = data_events(output);
        let incomplete =
            terminal_event(&events, "response.incomplete").expect("stream must end incomplete");
        assert_eq!(incomplete["response"]["status"], "incomplete");
        assert_eq!(
            incomplete["response"]["incomplete_details"]["reason"],
            reason
        );
    }

    #[test]
    fn openai_length_finish_reason_maps_to_incomplete_max_output_tokens() {
        let mut converter = ResponsesStreamConverter::new(None);
        converter.push_frame(
            None,
            &serde_json::json!({
                "id": "resp_len",
                "choices": [{"delta": {"content": "hi"}, "finish_reason": "length"}]
            })
            .to_string(),
        );
        assert_incomplete_reason(&converter.finish(), "max_output_tokens");
    }

    #[test]
    fn openai_content_filter_finish_reason_maps_to_incomplete_content_filter() {
        let mut converter = ResponsesStreamConverter::new(None);
        converter.push_frame(
            None,
            &serde_json::json!({
                "id": "resp_filter",
                "choices": [{"delta": {}, "finish_reason": "content_filter"}]
            })
            .to_string(),
        );
        assert_incomplete_reason(&converter.finish(), "content_filter");
    }

    #[test]
    fn anthropic_max_tokens_stop_reason_maps_to_incomplete_max_output_tokens() {
        let mut converter = ResponsesStreamConverter::new(None);
        converter.push_frame(
            None,
            &serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg_max", "model": "claude", "usage": {}}
            })
            .to_string(),
        );
        converter.push_frame(
            Some("message_delta"),
            &serde_json::json!({
                "type": "message_delta",
                "delta": {"stop_reason": "max_tokens"},
                "usage": {"output_tokens": 4}
            })
            .to_string(),
        );
        assert_incomplete_reason(&converter.finish(), "max_output_tokens");
    }

    #[test]
    fn anthropic_refusal_stop_reason_maps_to_incomplete_content_filter() {
        let mut converter = ResponsesStreamConverter::new(None);
        converter.push_frame(
            Some("message_delta"),
            &serde_json::json!({
                "type": "message_delta",
                "delta": {"stop_reason": "refusal"}
            })
            .to_string(),
        );
        assert_incomplete_reason(&converter.finish(), "content_filter");
    }

    #[test]
    fn anthropic_error_frame_fails_and_finish_does_not_complete() {
        let mut converter = ResponsesStreamConverter::new(None);
        let mut output = push(
            &mut converter,
            serde_json::json!({
                "type": "error",
                "error": {"type": "overloaded_error", "message": "upstream overloaded"}
            }),
        );
        output.push_str(&converter.finish());
        let events = data_events(&output);
        let failed = terminal_event(&events, "response.failed")
            .expect("error frame must emit response.failed");
        assert_eq!(failed["response"]["status"], "failed");
        assert_eq!(
            failed["response"]["error"]["message"],
            "upstream overloaded"
        );
        assert_eq!(failed["response"]["error"]["code"], "overloaded_error");
        assert!(events.iter().all(|e| e["type"] != "response.completed"));
    }

    #[test]
    fn openai_error_chunk_fails_when_choices_are_absent() {
        let mut converter = ResponsesStreamConverter::new(None);
        let mut output = push(
            &mut converter,
            serde_json::json!({
                "error": {"code": "server_error", "message": "backend exploded"}
            }),
        );
        output.push_str(&converter.finish());
        let events = data_events(&output);
        let failed = terminal_event(&events, "response.failed")
            .expect("error chunk must emit response.failed");
        assert_eq!(failed["response"]["error"]["message"], "backend exploded");
        assert_eq!(failed["response"]["error"]["code"], "server_error");
        assert!(events.iter().all(|e| e["type"] != "response.completed"));
    }

    #[test]
    fn anthropic_stream_terminal_usage_counts_cache_buckets_once() {
        let mut converter = ResponsesStreamConverter::new(None);
        push(
            &mut converter,
            serde_json::json!({
                "type": "message_start",
                "message": {
                    "id": "msg_cached",
                    "model": "claude",
                    "usage": {
                        "input_tokens": 1000,
                        "cache_read_input_tokens": 140000,
                        "cache_creation_input_tokens": 3193,
                        "output_tokens": 2
                    }
                }
            }),
        );
        push(
            &mut converter,
            serde_json::json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 84}
            }),
        );

        let mut output = String::new();
        output.push_str(&converter.finish());
        let events = data_events(&output);
        let completed =
            terminal_event(&events, "response.completed").expect("stream must end completed");
        let usage = &completed["response"]["usage"];

        assert_eq!(usage["input_tokens"], 144_193);
        assert_eq!(usage["input_tokens_details"]["cached_tokens"], 140_000);
        assert_eq!(usage["cache_creation_input_tokens"], 3193);
        assert_eq!(usage["output_tokens"], 84);
        assert_eq!(usage["total_tokens"], 144_277);
    }
}
