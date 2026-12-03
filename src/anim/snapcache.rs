//! Cache of workspace snapshots. Pure logic: the value type is generic.
//!
//! A snapshot belongs to one workspace of one monitor (the monitor is the owner of the cache).
//! The key holds the workspace number and the size in pixels, so a new resolution or a new
//! work area never reuses an old picture. The cache keeps the most recent entries only.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapKey {
    pub ws: usize,
    pub width: i32,
    pub height: i32,
}

pub struct SnapCache<V> {
    capacity: usize,
    /// Most recently used entry last.
    entries: Vec<(SnapKey, V)>,
}

impl<V> SnapCache<V> {
    pub fn new(capacity: usize) -> Self {
        SnapCache { capacity, entries: Vec::new() }
    }

    /// Store a snapshot. An old snapshot with the same key is replaced. Returns the values
    /// that left the cache (replaced or evicted), so the caller can free them.
    pub fn put(&mut self, key: SnapKey, value: V) -> Vec<V> {
        let mut out = Vec::new();
        if let Some(i) = self.entries.iter().position(|(k, _)| *k == key) {
            out.push(self.entries.remove(i).1);
        }
        self.entries.push((key, value));
        while self.entries.len() > self.capacity {
            out.push(self.entries.remove(0).1);
        }
        out
    }

    /// Find a snapshot. The entry becomes the most recent one.
    pub fn get(&mut self, key: SnapKey) -> Option<&V> {
        let i = self.entries.iter().position(|(k, _)| *k == key)?;
        let e = self.entries.remove(i);
        self.entries.push(e);
        self.entries.last().map(|(_, v)| v)
    }

    /// Drop the snapshots of one workspace (its windows changed).
    pub fn invalidate_ws(&mut self, ws: usize) -> Vec<V> {
        self.drain_where(|k| k.ws == ws)
    }

    /// Drop all snapshots (display change, new size).
    pub fn invalidate_all(&mut self) -> Vec<V> {
        self.drain_where(|_| true)
    }

    fn drain_where(&mut self, f: impl Fn(&SnapKey) -> bool) -> Vec<V> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.entries.len() {
            if f(&self.entries[i].0) {
                out.push(self.entries.remove(i).1);
            } else {
                i += 1;
            }
        }
        out
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(ws: usize, w: i32) -> SnapKey {
        SnapKey { ws, width: w, height: 1080 }
    }

    #[test]
    fn put_get_and_size_in_key() {
        let mut c = SnapCache::new(4);
        c.put(k(1, 1920), "a");
        assert_eq!(c.get(k(1, 1920)), Some(&"a"));
        // Same workspace, other size: no hit.
        assert_eq!(c.get(k(1, 2560)), None);
        assert_eq!(c.get(k(2, 1920)), None);
    }

    #[test]
    fn replace_returns_the_old_value() {
        let mut c = SnapCache::new(4);
        c.put(k(1, 1), "a");
        assert_eq!(c.put(k(1, 1), "b"), vec!["a"]);
        assert_eq!(c.len(), 1);
        assert_eq!(c.get(k(1, 1)), Some(&"b"));
    }

    #[test]
    fn evicts_the_least_recently_used() {
        let mut c = SnapCache::new(2);
        c.put(k(1, 1), 1);
        c.put(k(2, 1), 2);
        c.get(k(1, 1)); // 2 is now the oldest
        assert_eq!(c.put(k(3, 1), 3), vec![2]);
        assert!(c.get(k(2, 1)).is_none());
        assert!(c.get(k(1, 1)).is_some());
    }

    #[test]
    fn invalidate_one_workspace_and_all() {
        let mut c = SnapCache::new(4);
        c.put(k(1, 1), 1);
        c.put(k(1, 2), 2);
        c.put(k(2, 1), 3);
        assert_eq!(c.invalidate_ws(1).len(), 2);
        assert_eq!(c.len(), 1);
        assert_eq!(c.invalidate_all(), vec![3]);
        assert_eq!(c.len(), 0);
    }
}
