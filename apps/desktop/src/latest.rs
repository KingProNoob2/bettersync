//! Telling the newest load of something from older ones still running, so
//! a late result doesn't overwrite a newer one.

use std::collections::HashMap;
use std::hash::Hash;

/// The newest load of each key.
pub(crate) struct Latest<K> {
    next: u64,
    current: HashMap<K, u64>,
}

impl<K> Default for Latest<K> {
    fn default() -> Self {
        Self {
            next: 0,
            current: HashMap::new(),
        }
    }
}

impl<K: Eq + Hash> Latest<K> {
    /// A load of `key` starts. Returns its ticket; earlier loads of `key`
    /// are stale from now on.
    pub(crate) fn start(&mut self, key: K) -> u64 {
        self.next += 1;
        self.current.insert(key, self.next);
        self.next
    }

    /// The load of `key` with `ticket` finished. Returns whether it is the
    /// newest, so its result is kept.
    pub(crate) fn finish(&mut self, key: &K, ticket: u64) -> bool {
        if self.current.get(key) == Some(&ticket) {
            self.current.remove(key);
            true
        } else {
            false
        }
    }

    /// The loads of `key` so far are stale.
    pub(crate) fn forget(&mut self, key: &K) {
        self.current.remove(key);
    }

    /// Every load so far is stale.
    pub(crate) fn forget_all(&mut self) {
        self.current.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::Latest;

    #[test]
    fn only_the_newest_load_counts() {
        let mut l = Latest::default();
        let old = l.start("a");
        let new = l.start("a");
        let other = l.start("b");
        assert!(!l.finish(&"a", old), "an older load landing late");
        assert!(l.finish(&"a", new));
        assert!(!l.finish(&"a", new), "only once");
        assert!(l.finish(&"b", other));
    }

    #[test]
    fn forgotten_loads_are_stale() {
        let mut l = Latest::default();
        let a = l.start("a");
        let b = l.start("b");
        l.forget(&"a");
        assert!(!l.finish(&"a", a));
        l.forget_all();
        assert!(!l.finish(&"b", b));
        // Tickets aren't reused after forgetting.
        let again = l.start("b");
        assert_ne!(again, b);
        assert!(l.finish(&"b", again));
    }
}
