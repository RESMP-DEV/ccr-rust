// SPDX-License-Identifier: AGPL-3.0-or-later
//! Transform module with factory-based registry.
//!
//! This module provides a factory-based approach to transformer instantiation,
//! separate from the existing static registry in `transformer.rs`.
//!
//! Supported transformers:
//! - DeepSeek
//! - GLM
//! - Kimi
//! - Minimax

// Core model transformers
pub mod deepseek;
pub mod glm;
pub mod kimi;
pub mod minimax;

pub use deepseek::DeepSeekTransformer;
pub use glm::GlmTransformer;
pub use kimi::KimiTransformer;
pub use minimax::MinimaxTransformer;

// Other transformers
pub mod anthropic_to_openai;
pub use anthropic_to_openai::AnthropicToOpenAiResponseTransformer;
pub mod maxtoken;
pub use maxtoken::MaxTokenTransformer;
pub mod openai_to_anthropic;
pub use openai_to_anthropic::OpenAiToAnthropicTransformer;
pub mod output_compress;
pub mod toolcompress;
pub use output_compress::OutputCompressTransformer;
pub use toolcompress::ToolCompressTransformer;

/// Strip every `<think>`-style span that `pattern` matches from `content` and
/// return the remaining text with the spans' contents joined as the reasoning.
pub(crate) fn split_thinking(content: &str, pattern: &regex::Regex) -> (String, Option<String>) {
    let mut reasoning = String::new();
    let clean = pattern.replace_all(content, |caps: &regex::Captures| {
        if let Some(think) = caps.get(1) {
            if !reasoning.is_empty() {
                reasoning.push('\n');
            }
            reasoning.push_str(think.as_str().trim());
        }
        ""
    });
    let reasoning_opt = (!reasoning.is_empty()).then_some(reasoning);
    (clean.trim().to_string(), reasoning_opt)
}
