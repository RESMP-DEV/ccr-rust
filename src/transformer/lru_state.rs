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

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

/// Per-stream state with a bounded number of tracked streams.
#[derive(Debug, Clone)]
pub(crate) struct LruStateMap<K, V> {
    states: HashMap<K, V>,
    order: VecDeque<K>,
    capacity: usize,
}

impl<K: Eq + Hash + Clone, V: Default + Clone> LruStateMap<K, V> {
    /// Create an empty map that tracks at most `capacity` streams.
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            states: HashMap::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    /// State of one key, created empty when the key is unknown.
    ///
    /// The map is not trimmed here: the eviction of the least recently used
    /// entry happens when a frame is committed, so a rolled-back frame
    /// cannot remove the state of another stream.
    pub(crate) fn entry(&mut self, key: &K) -> &mut V {
        if self.states.contains_key(key) {
            // Refresh the recency order: the entry is used again, so it
            // must not be the next one evicted.
            self.order.retain(|entry| entry != key);
        }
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
        self.states.remove(key)
    }

    /// Snapshot the state of the given keys.
    ///
    /// A key without a state is remembered as absent, so restoring the
    /// snapshot removes the state the frame created.
    pub(crate) fn snapshot_entries(&self, keys: &[K]) -> Vec<(K, Option<V>)> {
        keys.iter()
            .map(|key| (key.clone(), self.states.get(key).cloned()))
            .collect()
    }

    /// Snapshot the recency position of the given keys.
    pub(crate) fn snapshot_order(&self, keys: &[K]) -> Vec<(K, usize)> {
        keys.iter()
            .filter_map(|key| {
                self.order
                    .iter()
                    .position(|entry| entry == key)
                    .map(|position| (key.clone(), position))
            })
            .collect()
    }

    /// Restore the state and the recency order of the given keys, leaving
    /// every other stream untouched.
    pub(crate) fn restore(&mut self, entries: Vec<(K, Option<V>)>, order: Vec<(K, usize)>) {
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

        // Every touched key leaves the recency order first, so the keys that
        // existed before the frame can be put back at their old position.
        for (key, _) in &entries {
            self.order.retain(|entry| entry != key);
        }
        let mut positions = order;
        positions.sort_by_key(|(_, position)| *position);
        for (key, position) in positions {
            let position = position.min(self.order.len());
            self.order.insert(position, key);
        }
    }

    /// Evict the least recently used entries past the capacity.
    ///
    /// Called when a frame is committed: the bound therefore holds for
    /// accepted frames, and a rolled-back frame never evicts anything.
    pub(crate) fn evict_over_capacity(&mut self) {
        while self.states.len() > self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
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

    /// Recency position of a key.
    fn position<K: std::hash::Hash + Eq + Clone, V: Default + Clone>(
        map: &LruStateMap<K, V>,
        key: &K,
    ) -> Option<usize> {
        map.snapshot_order(std::slice::from_ref(key))
            .first()
            .map(|(_, position)| *position)
    }

    #[test]
    fn eviction_is_deferred_to_the_commit() {
        let mut map: LruStateMap<String, String> = LruStateMap::new(2);
        map.entry(&"a".to_string());
        map.entry(&"b".to_string());
        map.entry(&"c".to_string());

        assert_eq!(
            map.keys().count(),
            3,
            "the map was trimmed before the commit"
        );

        map.evict_over_capacity();
        assert_eq!(map.keys().count(), 2);
        assert!(!tracked(&map, &"a".to_string()));
        assert!(tracked(&map, &"c".to_string()));
    }

    #[test]
    fn a_rolled_back_frame_does_not_evict_another_stream() {
        let mut map: LruStateMap<String, String> = LruStateMap::new(2);
        map.entry(&"a".to_string());
        map.entry(&"b".to_string());

        let keys = vec!["c".to_string()];
        let entries = map.snapshot_entries(&keys);
        let order = map.snapshot_order(&keys);

        // The frame adds one stream and is then rolled back.
        map.entry(&"c".to_string());
        map.restore(entries, order);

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
        map.entry(&"c".to_string());
        map.evict_over_capacity();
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
        assert_eq!(position(&map, &"a".to_string()), Some(2));

        map.restore(entries, order);
        assert_eq!(
            (
                position(&map, &"a".to_string()),
                position(&map, &"b".to_string()),
                position(&map, &"c".to_string()),
            ),
            (Some(0), Some(1), Some(2)),
            "the recency order was not restored"
        );
    }
}
