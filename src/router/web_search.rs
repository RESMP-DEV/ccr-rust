// SPDX-License-Identifier: AGPL-3.0-or-later
use super::AnthropicRequest;
use crate::config::WebSearchConfig;

/// Return the search provider when it should route this request. This keeps
/// tag stripping tied to route selection, rather than merely to search
/// enablement or strict-model state.
pub(super) fn web_search_route(
    search: &WebSearchConfig,
    strict_model: bool,
    request: &AnthropicRequest,
) -> Option<String> {
    if !search.enabled || strict_model {
        return None;
    }
    let provider = search
        .search_provider
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())?;
    needs_web_search(request).then(|| provider.to_string())
}

/// Apply `Router.webSearch` routing: only strip `[search]`/`[web]` tags when
/// an enabled search provider actually prepends a pinned search tier.
pub(super) fn apply_web_search_route(
    search: &WebSearchConfig,
    strict_model: bool,
    request: &mut AnthropicRequest,
    ordered: &mut Vec<(String, String)>,
    pinned_prefix_len: &mut usize,
) -> bool {
    let Some(search_provider) = web_search_route(search, strict_model, request) else {
        return false;
    };
    strip_search_tags(request);
    ordered.insert(0, (search_provider, "search".to_string()));
    *pinned_prefix_len = pinned_prefix_len.saturating_add(1);
    true
}

fn has_search_tag(text: &str) -> bool {
    text.contains("[search]") || text.contains("[web]")
}

fn strip_tags_from_text(text: &str) -> String {
    strip_tags_from_block_text(text).trim().to_string()
}

/// Byte length of the routing tag that starts at `index`, if any.
fn tag_at(text: &str, index: usize) -> Option<usize> {
    let tail = &text[index..];
    if tail.starts_with("[search]") {
        Some("[search]".len())
    } else if tail.starts_with("[web]") {
        Some("[web]".len())
    } else {
        None
    }
}

/// Find the next `[search]`/`[web]` tag at or after `from`.
///
/// The scan walks the text once, so stripping many tags stays linear instead
/// of rescanning the remaining suffix for every tag.
fn next_tag(text: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut index = from;
    while index < bytes.len() {
        if bytes[index] == b'[' {
            if let Some(len) = tag_at(text, index) {
                return Some((index, len));
            }
        }
        index += 1;
    }
    None
}

/// Remove `[search]`/`[web]` tags from an Anthropic text content block
/// without discarding the whitespace that separates adjacent blocks.
///
/// Whitespace that follows a tag is dropped only for a leading routing
/// marker (the first tag of the block). An inline or trailing tag keeps the
/// whitespace after it, so `latest[search] ` stays `latest ` and does not
/// glue itself onto the next block (`latest ` + `news` -> `latest news`),
/// while a leading `[search] latest ` still loses its marker and separator.
fn strip_tags_from_block_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some((index, tag_len)) = next_tag(text, cursor) {
        out.push_str(&text[cursor..index]);
        let leading_marker = out.trim().is_empty();
        let mut after = index + tag_len;
        if leading_marker {
            let bytes = text.as_bytes();
            while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                after += 1;
            }
        }
        cursor = after;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Check if request contains [search] or [web] tags in string content or
/// Anthropic text content blocks.
pub(super) fn needs_web_search(request: &AnthropicRequest) -> bool {
    for msg in &request.messages {
        if let Some(text) = msg.content.as_str() {
            if has_search_tag(text) {
                return true;
            }
        } else if let Some(blocks) = msg.content.as_array() {
            for block in blocks {
                if block.get("type").and_then(|value| value.as_str()) == Some("text") {
                    if let Some(text) = block.get("text").and_then(|value| value.as_str()) {
                        if has_search_tag(text) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Remove [search] and [web] tags from string content and from Anthropic
/// text content blocks.
pub(super) fn strip_search_tags(request: &mut AnthropicRequest) {
    for msg in &mut request.messages {
        if let Some(text) = msg.content.as_str() {
            msg.content = serde_json::Value::String(strip_tags_from_text(text));
        } else if let Some(blocks) = msg.content.as_array_mut() {
            for block in blocks {
                if block.get("type").and_then(|value| value.as_str()) == Some("text") {
                    if let Some(text) = block.get("text").and_then(|value| value.as_str()) {
                        let cleaned = strip_tags_from_block_text(text);
                        if let Some(block_text) = block
                            .as_object_mut()
                            .and_then(|object| object.get_mut("text"))
                        {
                            *block_text = serde_json::Value::String(cleaned);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod web_search_tests {
    use super::super::Message;
    use super::*;

    fn request_with_content(content: serde_json::Value) -> AnthropicRequest {
        AnthropicRequest {
            model: "provider,model".to_string(),
            messages: vec![Message {
                role: "user".to_string(),
                content,
                tool_call_id: None,
            }],
            system: None,
            max_tokens: Some(16),
            temperature: None,
            stream: Some(false),
            tools: None,
            extra: serde_json::Map::new(),
            thinking: None,
            output_config: None,
        }
    }

    fn web_search(enabled: bool, provider: Option<&str>) -> WebSearchConfig {
        WebSearchConfig {
            enabled,
            search_provider: provider.map(str::to_string),
        }
    }

    #[test]
    fn web_search_config_accepts_camel_case_and_snake_case() {
        let router_cfg: crate::config::RouterConfig = serde_json::from_value(serde_json::json!({
            "default": "default,m",
            "webSearch": {"enabled": true, "searchProvider": "p,m"}
        }))
        .unwrap();
        assert!(router_cfg.web_search.enabled);
        assert_eq!(
            router_cfg.web_search.search_provider.as_deref(),
            Some("p,m")
        );

        let snake: WebSearchConfig = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "search_provider": "p,m"
        }))
        .unwrap();
        assert!(snake.enabled);
        assert_eq!(snake.search_provider.as_deref(), Some("p,m"));
    }

    #[test]
    fn detects_and_strips_tags_from_content_blocks() {
        let request = request_with_content(serde_json::json!([
            {"type": "text", "text": "[search] latest "},
            {"type": "text", "text": "[web] news"}
        ]));
        assert!(needs_web_search(&request));

        let mut request = request;
        strip_search_tags(&mut request);
        assert_eq!(
            request.messages[0].content,
            serde_json::json!([
                {"type": "text", "text": "latest "},
                {"type": "text", "text": "news"}
            ])
        );
    }

    #[test]
    fn adjacent_text_blocks_keep_separating_whitespace() {
        let mut request = request_with_content(serde_json::json!([
            {"type": "text", "text": "[search] latest "},
            {"type": "text", "text": "news"}
        ]));
        strip_search_tags(&mut request);

        let blocks = request.messages[0].content.as_array().unwrap();
        let first = blocks[0]["text"].as_str().unwrap();
        let second = blocks[1]["text"].as_str().unwrap();
        assert_eq!(first, "latest ");
        assert_eq!(second, "news");
        assert_eq!(format!("{first}{second}"), "latest news");
    }

    #[test]
    fn string_content_still_trims_after_stripping_tags() {
        let mut request = request_with_content(serde_json::json!("  [search] latest news  "));
        strip_search_tags(&mut request);
        assert_eq!(
            request.messages[0].content,
            serde_json::json!("latest news")
        );
    }

    #[test]
    fn inline_and_trailing_tags_keep_their_trailing_whitespace() {
        // A trailing tag keeps the whitespace that separates it from the
        // next block, so the two blocks do not collapse into `latestnews`.
        let mut request = request_with_content(serde_json::json!([
            {"type": "text", "text": "latest[search] "},
            {"type": "text", "text": "news"}
        ]));
        strip_search_tags(&mut request);

        let blocks = request.messages[0].content.as_array().unwrap();
        assert_eq!(blocks[0]["text"].as_str().unwrap(), "latest ");
        assert_eq!(blocks[1]["text"].as_str().unwrap(), "news");
        let joined = format!(
            "{}{}",
            blocks[0]["text"].as_str().unwrap(),
            blocks[1]["text"].as_str().unwrap()
        );
        assert_eq!(joined, "latest news");

        // An inline tag keeps the separator that follows it.
        let mut inline = request_with_content(serde_json::json!([
            {"type": "text", "text": "latest[search] news"}
        ]));
        strip_search_tags(&mut inline);
        assert_eq!(
            inline.messages[0].content,
            serde_json::json!([{"type": "text", "text": "latest news"}])
        );

        // A leading marker still loses the marker and the space after it.
        let mut leading = request_with_content(serde_json::json!([
            {"type": "text", "text": "[search] latest "}
        ]));
        strip_search_tags(&mut leading);
        assert_eq!(
            leading.messages[0].content,
            serde_json::json!([{"type": "text", "text": "latest "}])
        );
    }

    #[test]
    fn many_tags_are_stripped_in_a_single_pass() {
        let text = "[search]a ".repeat(500);
        let mut request = request_with_content(serde_json::json!([
            {"type": "text", "text": text}
        ]));
        strip_search_tags(&mut request);

        let stripped = request.messages[0].content.as_array().unwrap()[0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!stripped.contains("[search]"));
        assert!(!stripped.contains("[web]"));
        assert_eq!(stripped, "a ".repeat(500));
    }

    #[test]
    fn strips_tags_only_when_search_provider_routes() {
        let request = request_with_content(serde_json::json!("[search] q"));

        assert!(web_search_route(&web_search(true, Some("p,m")), false, &request).is_some());
        assert!(web_search_route(&web_search(false, Some("p,m")), false, &request).is_none());
        assert!(web_search_route(&web_search(true, None), false, &request).is_none());
        assert!(web_search_route(&web_search(true, Some("   ")), false, &request).is_none());
        assert!(web_search_route(&web_search(true, Some("p,m")), true, &request).is_none());

        for (cfg, strict) in [
            (web_search(false, Some("p,m")), false),
            (web_search(true, None), false),
            (web_search(true, Some("")), false),
            (web_search(true, Some("p,m")), true),
        ] {
            let mut req = request_with_content(serde_json::json!([
                {"type": "text", "text": "[search] q"}
            ]));
            let mut ordered = vec![("default,m".to_string(), "tier-0".to_string())];
            let mut pinned = 0usize;
            assert!(!apply_web_search_route(
                &cfg,
                strict,
                &mut req,
                &mut ordered,
                &mut pinned
            ));
            assert_eq!(
                req.messages[0].content,
                serde_json::json!([{"type": "text", "text": "[search] q"}])
            );
            assert_eq!(ordered.len(), 1);
            assert_eq!(pinned, 0);
        }

        let mut with_route = request_with_content(serde_json::json!([
            {"type": "text", "text": "[search] q"}
        ]));
        let mut ordered = vec![("default,m".to_string(), "tier-0".to_string())];
        let mut pinned = 0usize;
        assert!(apply_web_search_route(
            &web_search(true, Some("p,m")),
            false,
            &mut with_route,
            &mut ordered,
            &mut pinned
        ));
        assert_eq!(
            with_route.messages[0].content,
            serde_json::json!([{"type": "text", "text": "q"}])
        );
        assert_eq!(ordered[0], ("p,m".to_string(), "search".to_string()));
        assert_eq!(pinned, 1);
    }
}
