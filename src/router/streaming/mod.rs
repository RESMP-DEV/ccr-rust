// SPDX-License-Identifier: AGPL-3.0-or-later
//! SSE streaming adapters: the shared pump plus per-protocol handlers.
//!
//! `pump.rs` owns the shared select loop and payload senders, `wrap.rs`
//! owns the non-streaming JSON pseudo-SSE adapter, and the `anthropic` /
//! `openai_translated` modules own the per-protocol frame handling.

mod anthropic;
mod openai_translated;
mod pump;
mod wrap;

pub use anthropic::stream_anthropic_response_with_tracking;
pub use openai_translated::stream_response_translated;
pub use pump::BoxByteStream;

pub(super) use wrap::{apply_sse_headers, wrap_json_response_as_sse};

#[cfg(test)]
mod reasoning_tests;
#[cfg(test)]
mod tests;
