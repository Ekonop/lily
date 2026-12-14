//! Fixed-capacity O(1) LRU cache backed by a slot arena so lookups and
//! evictions never shift vectors or allocate per node.

use std::{borrow::Borrow, collections::HashMap, hash::Hash};

const NONE: u32 = u32::MAX;

#[derive(Debug, Clone)]
struct Slot<K, V> {
    entry: Option<(K, V)>,
    prev: u32,
    next: u32,
}

/// Arena-backed LRU cache keeping the oldest entry at `head` and newest at `tail`.
#[derive(Debug, Clone)]
pub struct LruCache<K, V> {
    slots: Vec<Slot<K, V>>,
    index: HashMap<K, u32>,
    head: u32,
    tail: u32,
    free_head: u32,
    limit: usize,
}

impl<K: PartialEq, V: PartialEq> PartialEq for LruCache<K, V> {
    fn eq(&self, other: &Self) -> bool {
        if self.index.len() != other.index.len() {
            return false;
        }
        let a = Iter {
            slots: &self.slots,
            cursor: self.head,
        };
        let b = Iter {
            slots: &other.slots,
            cursor: other.head,
        };
        a.eq(b)
    }
}

impl<K: Eq + Hash + Clone, V> LruCache<K, V> {
    pub fn new(limit: usize) -> Self {
        let limit = limit.clamp(1, (NONE - 1) as usize);
        Self {
            slots: Vec::new(),
            index: HashMap::new(),
            head: NONE,
            tail: NONE,
            free_head: NONE,
            limit,
        }
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    #[cfg(test)]
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Reads `key` and marks it most-recently used.
    pub fn get<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = *self.index.get(key)?;
        self.move_to_tail(idx);
        self.slots[idx as usize].entry.as_ref().map(|(_, v)| v)
    }

    /// Reads `key` without changing recency order.
    pub fn peek<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = *self.index.get(key)?;
        self.slots[idx as usize].entry.as_ref().map(|(_, v)| v)
    }

    /// Updates `key` if present (moving it to MRU tail) without allocating a new key.
    /// Returns `Ok(true)` if value or recency changed, `Ok(false)` if already newest
    /// with an equal value, or `Err(value)` if `key` is absent.
    pub fn update_existing<Q>(&mut self, key: &Q, value: V) -> Result<bool, V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
        V: PartialEq,
    {
        let Some(&idx) = self.index.get(key) else {
            return Err(value);
        };
        let was_newest = self.tail == idx;
        let slot = &mut self.slots[idx as usize];
        if let Some((_, slot_val)) = slot.entry.as_mut() {
            if was_newest && *slot_val == value {
                return Ok(false);
            }
            *slot_val = value;
        }
        self.move_to_tail(idx);
        Ok(true)
    }

    /// Inserts or updates `key`, moving it to the MRU tail and returning any evicted LRU entry.
    pub fn set(&mut self, key: K, value: V) -> Option<(K, V)> {
        if let Some(&idx) = self.index.get(&key) {
            if let Some((_, slot_val)) = self.slots[idx as usize].entry.as_mut() {
                *slot_val = value;
            }
            self.move_to_tail(idx);
            return None;
        }
        // Evict before allocating so `slots.len()` never exceeds `limit`.
        let evicted = (self.index.len() >= self.limit)
            .then(|| self.pop_head())
            .flatten();
        let idx = self.alloc_slot(key.clone(), value);
        self.push_tail(idx);
        self.index.insert(key, idx);
        evicted
    }

    /// Removes `key`, returning its value if present.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.index.remove(key)?;
        self.unlink(idx);
        let (_, val) = self.slots[idx as usize].entry.take()?;
        self.recycle_slot(idx);
        Some(val)
    }

    /// Empties the cache and frees arena storage.
    pub fn clear(&mut self) {
        self.slots.clear();
        self.slots.shrink_to_fit();
        self.index.clear();
        self.index.shrink_to_fit();
        self.head = NONE;
        self.tail = NONE;
        self.free_head = NONE;
    }

    // Compacts free arena holes and releases spare slot and map capacity.
    pub fn shrink_to_fit(&mut self) {
        if self.index.is_empty() {
            self.clear();
            return;
        }
        if self.slots.len() > self.index.len() {
            let mut compact = Vec::with_capacity(self.index.len());
            let mut cursor = self.head;
            while cursor != NONE {
                let idx = cursor as usize;
                let next = self.slots[idx].next;
                if let Some((k, v)) = self.slots[idx].entry.take() {
                    let new_idx = compact.len() as u32;
                    if let Some(pos) = self.index.get_mut(&k) {
                        *pos = new_idx;
                    }
                    let prev = if new_idx == 0 { NONE } else { new_idx - 1 };
                    compact.push(Slot {
                        entry: Some((k, v)),
                        prev,
                        next: NONE,
                    });
                    if prev != NONE {
                        compact[prev as usize].next = new_idx;
                    }
                }
                cursor = next;
            }
            self.head = if compact.is_empty() { NONE } else { 0 };
            self.tail = if compact.is_empty() {
                NONE
            } else {
                (compact.len() - 1) as u32
            };
            self.free_head = NONE;
            self.slots = compact;
        }
        self.slots.shrink_to_fit();
        self.index.shrink_to_fit();
    }

    /// Keeps only entries where `keep(k, v)` is true, preserving recency order.
    pub fn retain(&mut self, mut keep: impl FnMut(&K, &V) -> bool) {
        let mut cursor = self.head;
        while cursor != NONE {
            let idx = cursor;
            let next = self.slots[idx as usize].next;
            let drop_it = self.slots[idx as usize]
                .entry
                .as_ref()
                .is_some_and(|(k, v)| !keep(k, v));
            if drop_it {
                self.unlink(idx);
                if let Some((k, _)) = self.slots[idx as usize].entry.take() {
                    self.index.remove(&k);
                }
                self.recycle_slot(idx);
            }
            cursor = next;
        }
    }

    /// Iterates entries from oldest (LRU) to newest (MRU).
    pub fn iter(&self) -> Iter<'_, K, V> {
        Iter {
            slots: &self.slots,
            cursor: self.head,
        }
    }

    /// Iterates entries from newest (MRU) to oldest (LRU).
    pub fn rev_iter(&self) -> RevIter<'_, K, V> {
        RevIter {
            slots: &self.slots,
            cursor: self.tail,
        }
    }

    fn alloc_slot(&mut self, key: K, value: V) -> u32 {
        if self.free_head != NONE {
            let idx = self.free_head;
            self.free_head = self.slots[idx as usize].next;
            self.slots[idx as usize] = Slot {
                entry: Some((key, value)),
                prev: NONE,
                next: NONE,
            };
            idx
        } else {
            let idx = self.slots.len() as u32;
            self.slots.push(Slot {
                entry: Some((key, value)),
                prev: NONE,
                next: NONE,
            });
            idx
        }
    }

    fn recycle_slot(&mut self, idx: u32) {
        self.slots[idx as usize].prev = NONE;
        self.slots[idx as usize].next = self.free_head;
        self.free_head = idx;
    }

    fn push_tail(&mut self, idx: u32) {
        self.slots[idx as usize].prev = self.tail;
        self.slots[idx as usize].next = NONE;
        if self.tail != NONE {
            self.slots[self.tail as usize].next = idx;
        } else {
            self.head = idx;
        }
        self.tail = idx;
    }

    fn unlink(&mut self, idx: u32) {
        let prev = std::mem::replace(&mut self.slots[idx as usize].prev, NONE);
        let next = std::mem::replace(&mut self.slots[idx as usize].next, NONE);
        if prev != NONE {
            self.slots[prev as usize].next = next;
        } else {
            self.head = next;
        }
        if next != NONE {
            self.slots[next as usize].prev = prev;
        } else {
            self.tail = prev;
        }
    }

    fn move_to_tail(&mut self, idx: u32) {
        if self.tail == idx {
            return;
        }
        self.unlink(idx);
        self.push_tail(idx);
    }

    fn pop_head(&mut self) -> Option<(K, V)> {
        if self.head == NONE {
            return None;
        }
        let head = self.head;
        self.unlink(head);
        let (k, v) = self.slots[head as usize].entry.take()?;
        self.index.remove(&k);
        self.recycle_slot(head);
        Some((k, v))
    }
}

pub struct Iter<'a, K, V> {
    slots: &'a [Slot<K, V>],
    cursor: u32,
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        if self.cursor == NONE {
            return None;
        }
        let idx = self.cursor as usize;
        self.cursor = self.slots[idx].next;
        self.slots[idx].entry.as_ref().map(|(k, v)| (k, v))
    }
}

pub struct RevIter<'a, K, V> {
    slots: &'a [Slot<K, V>],
    cursor: u32,
}

impl<'a, K, V> Iterator for RevIter<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        if self.cursor == NONE {
            return None;
        }
        let idx = self.cursor as usize;
        self.cursor = self.slots[idx].prev;
        self.slots[idx].entry.as_ref().map(|(k, v)| (k, v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_lru_and_recycles_arena_slots() {
        let mut cache = LruCache::new(3);
        assert!(cache.is_empty());
        assert_eq!(cache.limit(), 3);
        assert_eq!(cache.set("a".to_owned(), 1), None);
        assert_eq!(cache.set("b".to_owned(), 2), None);
        assert_eq!(cache.set("c".to_owned(), 3), None);
        // Touching "a" makes "b" the oldest entry.
        assert_eq!(cache.get("a"), Some(&1));
        assert_eq!(cache.peek("b"), Some(&2));
        assert_eq!(cache.set("d".to_owned(), 4), Some(("b".to_owned(), 2)));
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.slots.len(), 3, "arena never grows past limit");
        let order: Vec<_> = cache.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        assert_eq!(order, vec![("c", 3), ("a", 1), ("d", 4)]);

        assert_eq!(cache.remove("a"), Some(1));
        assert_eq!(cache.set("e".to_owned(), 5), None);
        assert_eq!(cache.slots.len(), 3);
    }

    #[test]
    fn retain_and_clear_preserve_links() {
        let mut cache = LruCache::new(4);
        for i in 0..4 {
            cache.set(i, i * 10);
        }
        cache.set(1, 99);
        cache.retain(|&k, &v| k != 0 && v != 20);
        cache.shrink_to_fit();
        assert_eq!(cache.slots.len(), 2);
        let keys: Vec<_> = cache.iter().map(|(&k, &v)| (k, v)).collect();
        assert_eq!(keys, vec![(3, 30), (1, 99)]);
        assert_eq!(cache.get(&3), Some(&30));
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.slots.capacity(), 0);
        assert_eq!(cache.index.capacity(), 0);
        assert_eq!(cache.iter().count(), 0);
    }
}
