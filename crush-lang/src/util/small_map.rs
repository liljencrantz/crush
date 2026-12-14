//! `SmallMap`: a map that keeps up to `N` entries inline, searched linearly, and only
//! moves them into a `HashMap` once it grows past that -- the map counterpart of the
//! `SmolSet` used for scope walks. For per-job bookkeeping keyed by command id, where
//! a job almost always has only a handful of commands but nothing bounds how many it
//! can accumulate.
use smallvec::SmallVec;
use std::collections::HashMap;
use std::hash::Hash;

pub enum SmallMap<K, V, const N: usize> {
    Inline(SmallVec<[(K, V); N]>),
    Heap(HashMap<K, V>),
}

impl<K: Eq + Hash, V, const N: usize> Default for SmallMap<K, V, N> {
    fn default() -> Self {
        SmallMap::new()
    }
}

impl<K: Eq + Hash, V, const N: usize> SmallMap<K, V, N> {
    pub fn new() -> Self {
        SmallMap::Inline(SmallVec::new())
    }

    pub fn len(&self) -> usize {
        match self {
            SmallMap::Inline(entries) => entries.len(),
            SmallMap::Heap(map) => map.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        match self {
            SmallMap::Inline(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            SmallMap::Heap(map) => map.get(key),
        }
    }

    /// The value for `key`, inserting `make()` first if there is none.
    pub fn get_or_insert_with(&mut self, key: K, make: impl FnOnce() -> V) -> &mut V {
        let (found, full) = match self {
            SmallMap::Inline(entries) => (entries.iter().position(|(k, _)| *k == key), entries.len() >= N),
            SmallMap::Heap(_) => (None, false),
        };
        if found.is_none() && full {
            self.spill();
        }
        match self {
            SmallMap::Inline(entries) => {
                let idx = match found {
                    Some(idx) => idx,
                    None => {
                        entries.push((key, make()));
                        entries.len() - 1
                    }
                };
                &mut entries[idx].1
            }
            SmallMap::Heap(map) => map.entry(key).or_insert_with(make),
        }
    }

    /// Inserts `value` under `key`, returning the value it replaced, if any.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        if let SmallMap::Inline(entries) = self {
            if let Some(slot) = entries.iter_mut().find(|(k, _)| *k == key) {
                return Some(std::mem::replace(&mut slot.1, value));
            }
            if entries.len() < N {
                entries.push((key, value));
                return None;
            }
            self.spill();
        }
        match self {
            SmallMap::Heap(map) => map.insert(key, value),
            SmallMap::Inline(_) => unreachable!(),
        }
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        match self {
            SmallMap::Inline(entries) => {
                let idx = entries.iter().position(|(k, _)| k == key)?;
                Some(entries.swap_remove(idx).1)
            }
            SmallMap::Heap(map) => map.remove(key),
        }
    }

    pub fn values(&self) -> Values<'_, K, V> {
        match self {
            SmallMap::Inline(entries) => Values::Inline(entries.iter()),
            SmallMap::Heap(map) => Values::Heap(map.values()),
        }
    }

    fn spill(&mut self) {
        if let SmallMap::Inline(entries) = self {
            let map: HashMap<K, V> = entries.drain(..).collect();
            *self = SmallMap::Heap(map);
        }
    }
}

pub enum Values<'a, K, V> {
    Inline(std::slice::Iter<'a, (K, V)>),
    Heap(std::collections::hash_map::Values<'a, K, V>),
}

impl<'a, K, V> Iterator for Values<'a, K, V> {
    type Item = &'a V;

    fn next(&mut self) -> Option<&'a V> {
        match self {
            Values::Inline(it) => it.next().map(|(_, v)| v),
            Values::Heap(it) => it.next(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SmallMap;

    #[test]
    fn stays_inline_up_to_capacity_then_spills_keeping_every_entry() {
        let mut m: SmallMap<u32, String, 2> = SmallMap::new();
        assert_eq!(m.insert(1, "a".into()), None);
        assert_eq!(m.insert(2, "b".into()), None);
        assert!(matches!(m, SmallMap::Inline(_)));
        assert_eq!(m.insert(1, "a2".into()), Some("a".into()));
        assert!(matches!(m, SmallMap::Inline(_)));
        assert_eq!(m.insert(3, "c".into()), None);
        assert!(matches!(m, SmallMap::Heap(_)));
        assert_eq!(m.len(), 3);
        assert_eq!(m.get(&1), Some(&"a2".to_string()));
        assert_eq!(m.get(&2), Some(&"b".to_string()));
        assert_eq!(m.get(&3), Some(&"c".to_string()));
        assert_eq!(m.remove(&2), Some("b".into()));
        assert_eq!(m.get(&2), None);
    }

    #[test]
    fn get_or_insert_with_inserts_once_and_spills_when_full() {
        let mut m: SmallMap<u32, Vec<u32>, 1> = SmallMap::new();
        m.get_or_insert_with(7, Vec::new).push(1);
        m.get_or_insert_with(7, || panic!("already present")).push(2);
        assert_eq!(m.get(&7), Some(&vec![1, 2]));
        m.get_or_insert_with(8, Vec::new).push(3);
        assert!(matches!(m, SmallMap::Heap(_)));
        assert_eq!(m.get(&7), Some(&vec![1, 2]));
        assert_eq!(m.get(&8), Some(&vec![3]));
        let mut all: Vec<u32> = m.values().flatten().copied().collect();
        all.sort();
        assert_eq!(all, vec![1, 2, 3]);
    }

    #[test]
    fn remove_from_inline_keeps_the_others() {
        let mut m: SmallMap<u32, u32, 4> = SmallMap::new();
        for i in 0..4 {
            m.insert(i, i * 10);
        }
        assert_eq!(m.remove(&0), Some(0));
        assert_eq!(m.remove(&0), None);
        for i in 1..4 {
            assert_eq!(m.get(&i), Some(&(i * 10)));
        }
    }
}
