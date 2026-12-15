// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bounded map of per-stream parser state.
//!
//! The stateful streaming transformers (think tags and GLM reasoning tags)
//! keep one parse position per stream in this map. Two properties matter
//! for a streaming frame that can be rolled back:
//!
//! * The eviction of the least recently used entry is deferred to the
//!   commit of the frame. A frame that is rolled back must not remove the
//!   state of another stream.
//! * The recency order is part of the snapshot, so a rollback restores the
//!   order as it was before the frame ran.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;

/// Per-stream state with a bounded number of tracked streams.
#[derive(Debug, Clone)]
pub(crate) struct LruStateMap<K, V> {
    states: HashMap<K, V>,
    order: VecDeque<K>,
    seqs: HashMap<K, u64>,
    next_seq: u64,
    defer_evict_depth: usize,
    capacity: usize,
}

impl<K: Eq + Hash + Clone, V: Default + Clone> LruStateMap<K, V> {
    /// Create an empty map that tracks at most `capacity` streams.
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            states: HashMap::new(),
            order: VecDeque::new(),
            seqs: HashMap::new(),
            next_seq: 0,
            defer_evict_depth: 0,
            capacity,
        }
    }

    /// Mark the start of a tracked frame so eviction waits for commit.
    pub(crate) fn begin_tracked(&mut self) {
        self.defer_evict_depth = self.defer_evict_depth.saturating_add(1);
    }

    /// Mark the end of a tracked frame, evicting when no tracked frame remains active.
    pub(crate) fn end_tracked(&mut self, commit: bool) {
        self.defer_evict_depth = self.defer_evict_depth.saturating_sub(1);
        if commit && self.defer_evict_depth == 0 {
            self.evict_over_capacity();
        }
    }

    /// Enforce capacity immediately when no tracked frame is active (direct `transform_response` calls).
    pub(crate) fn evict_if_untracked(&mut self) {
        if self.defer_evict_depth == 0 {
            self.evict_over_capacity();
        }
    }

    /// State of one key, created empty when the key is unknown.
    ///
    /// The map is not trimmed here: the eviction of the least recently used
    /// entry happens when a tracked frame commits or a direct call completes,
    /// so a rolled-back frame cannot remove the state of another stream.
    pub(crate) fn entry(&mut self, key: &K) -> &mut V {
        if self.states.contains_key(key) {
            // Refresh the recency order: the entry is used again, so it
            // must not be the next one evicted.
            self.order.retain(|entry| entry != key);
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.seqs.insert(key.clone(), seq);
        self.order.push_back(key.clone());
        self.states.entry(key.clone()).or_default()
    }

    /// Mutable state of one key, if it is tracked.
    pub(crate) fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.states.get_mut(key)
    }

    /// The tracked keys.
    pub(crate) fn keys(&self) -> impl Iterator<Item = &K> {
        self.states.keys()
    }

    /// Remove the state of one key.
    pub(crate) fn remove(&mut self, key: &K) -> Option<V> {
        self.order.retain(|entry| entry != key);
        self.seqs.remove(key);
        self.states.remove(key)
    }

    /// Snapshot the state of each unique key in `keys`.
    ///
    /// A key without a state is remembered as absent, so restoring the
    /// snapshot removes the state the frame created.
    pub(crate) fn snapshot_entries(&self, keys: &[K]) -> Vec<(K, Option<V>)> {
        let mut seen = HashSet::with_capacity(keys.len());
        keys.iter()
            .filter(|key| seen.insert((*key).clone()))
            .map(|key| (key.clone(), self.states.get(key).cloned()))
            .collect()
    }

    /// Snapshot the monotonic recency sequence of each unique key in `keys`.
    pub(crate) fn snapshot_order(&self, keys: &[K]) -> Vec<(K, Option<u64>)> {
        let mut seen = HashSet::with_capacity(keys.len());
        keys.iter()
            .filter(|key| seen.insert((*key).clone()))
            .filter_map(|key| {
                self.seqs
                    .get(key)
                    .copied()
                    .map(|seq| (key.clone(), Some(seq)))
            })
            .collect()
    }

    /// Restore the state and relative recency order of the given keys, leaving
    /// every other stream untouched.
    pub(crate) fn restore(&mut self, entries: Vec<(K, Option<V>)>, order: Vec<(K, Option<u64>)>) {
        for (key, state) in &entries {
            match state {
                Some(state) => {
                    self.states.insert(key.clone(), state.clone());
                }
                None => {
                    self.states.remove(key);
                }
            }
        }

        // Every touched key leaves the recency order first, so keys that
        // existed before the frame can be reinserted by their saved monotonic
        // sequence number relative to all surviving keys.
        for (key, _) in &entries {
            self.order.retain(|entry| entry != key);
            self.seqs.remove(key);
        }
        let mut seen = HashSet::with_capacity(order.len());
        let mut saved: Vec<(K, u64)> = order
            .into_iter()
            .filter_map(|(key, seq)| Some((key, seq?)))
            .filter(|(key, _)| self.states.contains_key(key) && seen.insert(key.clone()))
            .collect();
        saved.sort_by_key(|(_, seq)| *seq);
        for (key, seq) in saved {
            self.seqs.insert(key.clone(), seq);
            let insert_at = self
                .order
                .iter()
                .position(|existing| self.seqs.get(existing).copied().unwrap_or(u64::MAX) > seq)
                .unwrap_or(self.order.len());
            self.order.insert(insert_at, key);
        }
    }

    /// Evict the least recently used entries past the capacity.
    ///
    /// Called when a tracked frame commits or a direct call completes: the bound
    /// therefore holds for accepted frames, and a rolled-back frame never evicts
    /// anything.
    pub(crate) fn evict_over_capacity(&mut self) {
        while self.states.len() > self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.seqs.remove(&oldest);
            self.states.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::LruStateMap;

    /// Whether the map tracks a key.
    fn tracked<K: std::hash::Hash + Eq + Clone, V: Default + Clone>(
        map: &LruStateMap<K, V>,
        key: &K,
    ) -> bool {
        map.keys().any(|tracked| tracked == key)
    }

    /// Ordered tracked keys from oldest to newest.
    fn ordered_keys<K: std::hash::Hash + Eq + Clone, V: Default + Clone>(
        map: &LruStateMap<K, V>,
    ) -> Vec<K> {
        map.order.iter().cloned().collect()
    }

    #[test]
    fn eviction_is_deferred_to_the_commit() {
        let mut map: LruStateMap<String, String> = LruStateMap::new(2);
        map.begin_tracked();
        map.entry(&"a".to_string());
        map.entry(&"b".to_string());
        map.entry(&"c".to_string());
        map.evict_if_untracked();

        assert_eq!(
            map.keys().count(),
            3,
            "the map was trimmed before the commit"
        );

        map.end_tracked(true);
        assert_eq!(map.keys().count(), 2);
        assert!(!tracked(&map, &"a".to_string()));
        assert!(tracked(&map, &"c".to_string()));
    }

    #[test]
    fn untracked_eviction_enforces_capacity_immediately() {
        let mut map: LruStateMap<String, String> = LruStateMap::new(2);
        map.entry(&"a".to_string());
        map.entry(&"b".to_string());
        map.entry(&"c".to_string());
        map.evict_if_untracked();

        assert_eq!(map.keys().count(), 2);
        assert!(!tracked(&map, &"a".to_string()));
        assert!(tracked(&map, &"b".to_string()));
        assert!(tracked(&map, &"c".to_string()));
    }

    #[test]
    fn a_rolled_back_frame_does_not_evict_another_stream() {
        let mut map: LruStateMap<String, String> = LruStateMap::new(2);
        map.entry(&"a".to_string());
        map.entry(&"b".to_string());

        let keys = vec!["c".to_string()];
        map.begin_tracked();
        let entries = map.snapshot_entries(&keys);
        let order = map.snapshot_order(&keys);

        // The frame adds one stream and is then rolled back.
        map.entry(&"c".to_string());
        map.restore(entries, order);
        map.end_tracked(false);

        assert!(
            !tracked(&map, &"c".to_string()),
            "the state the frame created was not removed"
        );
        assert!(
            tracked(&map, &"a".to_string()),
            "the frame evicted the state of another stream before it was committed"
        );
        assert_eq!(map.keys().count(), 2);

        // Only the commit of an accepted frame evicts.
        map.begin_tracked();
        map.entry(&"c".to_string());
        map.end_tracked(true);
        assert!(!tracked(&map, &"a".to_string()));
        assert!(tracked(&map, &"c".to_string()));
    }

    #[test]
    fn restore_reinstates_the_recency_order() {
        let mut map: LruStateMap<String, String> = LruStateMap::new(4);
        map.entry(&"a".to_string());
        map.entry(&"b".to_string());
        map.entry(&"c".to_string());

        let keys = vec!["a".to_string()];
        let entries = map.snapshot_entries(&keys);
        let order = map.snapshot_order(&keys);

        // The frame uses "a" again, so it becomes the most recent entry.
        map.entry(&"a".to_string());
        assert_eq!(ordered_keys(&map), vec!["b", "c", "a"]);

        map.restore(entries, order);
        assert_eq!(
            ordered_keys(&map),
            vec!["a", "b", "c"],
            "the recency order was not restored"
        );
    }

    #[test]
    fn duplicate_snapshot_keys_do_not_duplicate_order_entries() {
        let mut map: LruStateMap<String, String> = LruStateMap::new(2);
        map.entry(&"a".to_string());
        map.entry(&"b".to_string());

        let keys = vec!["a".to_string(), "a".to_string()];
        let entries = map.snapshot_entries(&keys);
        let order = map.snapshot_order(&keys);
        assert_eq!(entries.len(), 1);
        assert_eq!(order.len(), 1);

        map.entry(&"a".to_string());
        map.restore(entries, order);
        assert_eq!(ordered_keys(&map), vec!["a", "b"]);
    }

    #[test]
    fn rollback_preserves_relative_order_after_intervening_eviction() {
        let mut map: LruStateMap<String, String> = LruStateMap::new(3);
        map.entry(&"a".to_string());
        map.entry(&"b".to_string());
        map.entry(&"c".to_string());

        // Frame 1 snapshots "b" and touches it -> order: a, c, b.
        let keys = vec!["b".to_string()];
        let entries = map.snapshot_entries(&keys);
        let order = map.snapshot_order(&keys);
        map.entry(&"b".to_string());

        // An intervening operation adds "d" and evicts "a" -> order: c, b, d.
        map.entry(&"d".to_string());
        map.evict_over_capacity();
        assert_eq!(ordered_keys(&map), vec!["c", "b", "d"]);

        // Rolling back frame 1 must put "b" back before "c" (relative pre-frame order).
        map.restore(entries, order);
        assert_eq!(
            ordered_keys(&map),
            vec!["b", "c", "d"],
            "relative recency order among surviving keys was corrupted"
        );
    }
}
