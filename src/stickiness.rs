// SPDX-License-Identifier: AGPL-3.0-or-later
//! Conversation-provider stickiness for fallback routing.
//!
//! A conversation that starts on one protocol/provider family should keep
//! using that family while it remains eligible. This reduces mid-conversation
//! protocol translation and makes fallback less visible. The stable partition
//! preserves configured order inside each family and never moves a directly
//! routed or web-search pinned prefix.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Hard bound on locally retained conversation preferences.
const MAX_ENTRIES: usize = 10_000;

/// Borrowed message view for conversation stickiness hashing without tying
/// the tracker to a specific request struct.
#[derive(serde::Serialize)]
pub struct ConversationMessageRef<'a> {
    pub role: &'a str,
    pub content: &'a serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<&'a str>,
}

/// Hash payload for the conversation fallback key. Derived from request
/// content that already exists; no unavailable identity is assumed.
#[derive(Serialize)]
struct ConversationKeyInput<'a> {
    system: &'a serde_json::Value,
    first_user_message: &'a ConversationMessageRef<'a>,
}

#[derive(Debug, Clone)]
struct Entry {
    provider: String,
    expires_at: Instant,
}

/// TTL cache mapping a stable conversation key to its preferred provider.
#[derive(Debug)]
pub struct StickySessionTracker {
    entries: Mutex<HashMap<String, Entry>>,
    ttl: Duration,
}

impl Default for StickySessionTracker {
    fn default() -> Self {
        Self::new(Duration::from_secs(3600))
    }
}

impl StickySessionTracker {
    pub fn new(ttl: Duration) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            ttl,
        }
    }

    /// Extract a stable conversation key from parts. No key means keep today's routing.
    pub fn conversation_key_from_parts(
        system: Option<&serde_json::Value>,
        first_user_message: Option<&ConversationMessageRef<'_>>,
    ) -> Option<String> {
        // Combine the system prompt with the complete first user message so
        // unrelated conversations sharing a common system prompt do not
        // collide. Hash the payload so private prompt text never becomes a
        // cache key in logs or metrics.
        let system = system?;
        let first_user_message = first_user_message?;
        let key_input = ConversationKeyInput {
            system,
            first_user_message,
        };
        let serialized = serde_json::to_vec(&key_input).ok()?;
        let digest = Sha256::digest(&serialized);
        Some(format!("conversation:{digest:x}"))
    }

    pub fn remember(&self, key: &str, provider: &str) {
        if key.is_empty() || provider.is_empty() {
            return;
        }
        let mut entries = self.entries.lock();
        // Bound the local map defensively; conversations are not unbounded
        // state and stale entries are harmless to evict.
        if entries.len() >= MAX_ENTRIES {
            let now = Instant::now();
            entries.retain(|_, entry| entry.expires_at > now);
        }
        while entries.len() >= MAX_ENTRIES {
            let oldest = entries
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at)
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else {
                break;
            };
            entries.remove(&oldest);
        }
        entries.insert(
            key.to_string(),
            Entry {
                provider: provider.to_string(),
                expires_at: Instant::now() + self.ttl,
            },
        );
    }

    pub fn preferred_provider(&self, key: &str) -> Option<String> {
        let mut entries = self.entries.lock();
        let now = Instant::now();
        let entry = entries.get(key)?;
        if entry.expires_at <= now {
            entries.remove(key);
            return None;
        }
        Some(entry.provider.clone())
    }

    /// Stable-partition the fallback portion by provider family. The prefix
    /// remains untouched so direct routing and web-search invariants hold.
    pub fn stable_partition(
        &self,
        conversation_key: &str,
        ordered: &mut [(String, String)],
        pinned_prefix_len: usize,
    ) {
        if conversation_key.is_empty() {
            return;
        }
        let Some(preferred) = self.preferred_provider(conversation_key) else {
            return;
        };
        let split = pinned_prefix_len.min(ordered.len());
        let (_, fallback) = ordered.split_at_mut(split);
        fallback.sort_by_key(|(tier, _)| {
            let provider = tier.split(',').next().unwrap_or(tier.as_str());
            provider != preferred
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_for_system_and_user(system: &str, user: &str) -> String {
        let system_val = serde_json::Value::String(system.to_string());
        let user_val = serde_json::Value::String(user.to_string());
        let msg = ConversationMessageRef {
            role: "user",
            content: &user_val,
            tool_call_id: None,
        };
        StickySessionTracker::conversation_key_from_parts(Some(&system_val), Some(&msg)).unwrap()
    }

    #[test]
    fn system_prompt_keys_are_stable_and_hashed() {
        let one = key_for_system_and_user("stable", "hi");
        let two = key_for_system_and_user("stable", "hi");
        let other = key_for_system_and_user("different", "hi");
        assert_eq!(one, two);
        assert_ne!(one, other);
        assert!(!one.contains("stable"));
    }

    #[test]
    fn common_system_prompts_do_not_collide_across_conversations() {
        let shared = "shared default system prompt";
        let one = key_for_system_and_user(shared, "first task");
        let two = key_for_system_and_user(shared, "second task");
        let repeat = key_for_system_and_user(shared, "first task");
        assert_ne!(one, two);
        assert_eq!(one, repeat);
        assert!(!one.contains(shared));
    }

    #[test]
    fn cap_evicts_until_the_map_fits() {
        let tracker = StickySessionTracker::new(Duration::from_secs(60));
        for index in 0..(MAX_ENTRIES + 500) {
            tracker.remember(&format!("conversation-{index}"), "provider");
        }

        tracker.remember("conversation-overflow", "provider");

        assert_eq!(tracker.entries.lock().len(), MAX_ENTRIES);
    }

    #[test]
    fn partition_preserves_prefix_and_relative_order() {
        let tracker = StickySessionTracker::new(Duration::from_secs(60));
        let key = "conversation";
        tracker.remember(key, "preferred");
        let mut ordered = vec![
            ("pinned,m".to_string(), "pinned".to_string()),
            ("other,a".to_string(), "other-a".to_string()),
            ("preferred,b".to_string(), "preferred-b".to_string()),
            ("preferred,a".to_string(), "preferred-a".to_string()),
            ("other,b".to_string(), "other-b".to_string()),
        ];
        // Put the remembered key at the front as handle_messages would.
        tracker.stable_partition(key, &mut ordered, 1);
        let providers: Vec<_> = ordered
            .iter()
            .map(|(tier, _)| tier.split(',').next().unwrap().to_string())
            .collect();
        assert_eq!(
            providers,
            vec![
                "pinned".to_string(),
                "preferred".to_string(),
                "preferred".to_string(),
                "other".to_string(),
                "other".to_string()
            ]
        );
        assert_eq!(ordered[2].0, "preferred,a");
        assert_eq!(ordered[3].0, "other,a");
    }

    #[test]
    fn ttl_expiry_forgets_preference() {
        let tracker = StickySessionTracker::new(Duration::from_secs(0));
        tracker.remember("conversation", "preferred");
        assert!(tracker.preferred_provider("conversation").is_none());
    }

    #[test]
    fn conversation_key_from_parts_matches_expected_sha256_digest() {
        let content = serde_json::Value::String("hello world".to_string());
        let msg_ref = ConversationMessageRef {
            role: "user",
            content: &content,
            tool_call_id: None,
        };
        let system = serde_json::Value::String("sys-prompt".to_string());

        let from_parts =
            StickySessionTracker::conversation_key_from_parts(Some(&system), Some(&msg_ref))
                .unwrap();

        let expected_json = br#"{"system":"sys-prompt","first_user_message":{"role":"user","content":"hello world"}}"#;
        let expected_digest = format!("conversation:{:x}", Sha256::digest(expected_json));
        assert_eq!(from_parts, expected_digest);

        let with_tool_id_ref = ConversationMessageRef {
            role: "user",
            content: &content,
            tool_call_id: Some("call_1"),
        };
        let with_tool_id = StickySessionTracker::conversation_key_from_parts(
            Some(&system),
            Some(&with_tool_id_ref),
        )
        .unwrap();
        let expected_with_tool_id_json = br#"{"system":"sys-prompt","first_user_message":{"role":"user","content":"hello world","tool_call_id":"call_1"}}"#;
        assert_eq!(
            with_tool_id,
            format!(
                "conversation:{:x}",
                Sha256::digest(expected_with_tool_id_json)
            )
        );

        assert!(StickySessionTracker::conversation_key_from_parts(None, None).is_none());
        assert!(StickySessionTracker::conversation_key_from_parts(Some(&system), None).is_none());
        assert!(StickySessionTracker::conversation_key_from_parts(None, Some(&msg_ref)).is_none());
    }
}
