//! Cache entries with a budget: what they hold in total, and which were
//! used least recently.

use std::collections::{BTreeMap, HashMap};

struct Entry<V> {
    tick: u64,
    bytes: usize,
    value: V,
}

/// Values by key, each with its size. Finding, adding and removing one
/// never looks at the others.
pub(crate) struct Lru<V> {
    entries: HashMap<String, Entry<V>>,
    /// Keys by when they were last used, oldest first.
    used: BTreeMap<u64, String>,
    tick: u64,
    bytes: usize,
}

impl<V> Default for Lru<V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            used: BTreeMap::new(),
            tick: 0,
            bytes: 0,
        }
    }
}

impl<V> Lru<V> {
    /// The value under `key`, now the most recently used.
    pub(crate) fn get(&mut self, key: &str) -> Option<&V> {
        let entry = self.entries.get_mut(key)?;
        self.tick += 1;
        if let Some(key) = self.used.remove(&entry.tick) {
            self.used.insert(self.tick, key);
        }
        entry.tick = self.tick;
        Some(&entry.value)
    }

    /// Keep `value`, which holds `bytes`, in place of what `key` had; then
    /// drop the least recently used past `budget`. This one stays even when
    /// it is larger than the budget by itself.
    pub(crate) fn put(&mut self, key: String, value: V, bytes: usize, budget: usize) {
        // both copies of the key and the entry itself: many small values
        // are bounded too
        let bytes = bytes + 2 * key.len() + size_of::<Entry<V>>();
        self.remove(&key);
        self.tick += 1;
        self.used.insert(self.tick, key.clone());
        self.bytes += bytes;
        self.entries.insert(
            key,
            Entry {
                tick: self.tick,
                bytes,
                value,
            },
        );
        while self.bytes > budget && self.entries.len() > 1 {
            let Some((_, oldest)) = self.used.pop_first() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                self.bytes -= entry.bytes;
            }
        }
    }

    pub(crate) fn remove(&mut self, key: &str) -> Option<V> {
        let entry = self.entries.remove(key)?;
        self.used.remove(&entry.tick);
        self.bytes -= entry.bytes;
        Some(entry.value)
    }

    pub(crate) fn retain(&mut self, keep: impl Fn(&V) -> bool) {
        let (used, bytes) = (&mut self.used, &mut self.bytes);
        self.entries.retain(|_, entry| {
            let keep = keep(&entry.value);
            if !keep {
                used.remove(&entry.tick);
                *bytes -= entry.bytes;
            }
            keep
        });
    }

    /// Bytes held by all of them.
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EACH: usize = 1000;

    fn kept(lru: &Lru<u32>) -> Vec<u32> {
        let mut values: Vec<u32> = lru.entries.values().map(|e| e.value).collect();
        values.sort_unstable();
        values
    }

    #[test]
    fn the_least_recently_used_go_past_the_budget() {
        let mut lru = Lru::default();
        // room for three, with what each needs besides its value
        let budget = 3 * (EACH + 100);
        for n in 0..3 {
            lru.put(format!("k{n}"), n, EACH, budget);
        }
        assert_eq!(lru.get("k0"), Some(&0));
        lru.put("k3".into(), 3, EACH, budget);
        assert_eq!(kept(&lru), [0, 2, 3], "k1 was used longest ago");
        // larger than the budget by itself: the only one left
        lru.put("k4".into(), 4, 2 * budget, budget);
        assert_eq!(kept(&lru), [4]);
    }

    #[test]
    fn the_total_follows_every_change() {
        let mut lru = Lru::default();
        lru.put("a".into(), 1, EACH, usize::MAX);
        let one = lru.bytes();
        assert!(one >= EACH);
        lru.put("a".into(), 2, EACH, usize::MAX);
        assert_eq!(lru.bytes(), one, "replaced, not added");
        lru.put("b".into(), 3, EACH, usize::MAX);
        lru.put("c".into(), 4, EACH, usize::MAX);
        assert_eq!(lru.bytes(), 3 * one);
        assert_eq!(lru.remove("b"), Some(3));
        lru.retain(|v| *v != 4);
        assert_eq!((lru.bytes(), kept(&lru)), (one, vec![2]));
        assert_eq!(lru.remove("a"), Some(2));
        assert_eq!((lru.bytes(), lru.used.len()), (0, 0));
    }
}
