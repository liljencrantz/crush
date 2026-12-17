use crate::OrderedMap;
use std::borrow::Borrow;
use std::hash::Hash;

/// A set that preserves insertion order on iteration, built on top of `OrderedMap`.
pub struct OrderedSet<K: Eq + Hash> {
    map: OrderedMap<K, ()>,
}

impl<K: Eq + Hash> OrderedSet<K> {
    pub fn new() -> OrderedSet<K> {
        OrderedSet {
            map: OrderedMap::new(),
        }
    }

    /// Inserts a key. Returns false, leaving its position unchanged, if it was already present.
    pub fn insert(&mut self, k: K) -> bool {
        if self.map.contains_key(&k) {
            false
        } else {
            self.map.insert(k, ());
            true
        }
    }

    pub fn contains<Q: ?Sized>(&self, k: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash,
    {
        self.map.contains_key(k)
    }

    pub fn remove<Q: ?Sized>(&mut self, k: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash,
    {
        self.map.remove(k).is_some()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &K> {
        self.map.keys()
    }
}

impl<K: Eq + Hash + Clone> Clone for OrderedSet<K> {
    fn clone(&self) -> Self {
        OrderedSet {
            map: self.map.clone(),
        }
    }
}

impl<K: Eq + Hash> Default for OrderedSet<K> {
    fn default() -> Self {
        OrderedSet::new()
    }
}

impl<K: Eq + Hash> FromIterator<K> for OrderedSet<K> {
    fn from_iter<I: IntoIterator<Item = K>>(iter: I) -> Self {
        let mut s = OrderedSet::new();
        for k in iter {
            s.insert(k);
        }
        s
    }
}

impl<K: Eq + Hash> IntoIterator for OrderedSet<K> {
    type Item = K;
    type IntoIter = std::iter::Map<crate::IntoIter<K, ()>, fn((K, ())) -> K>;

    fn into_iter(self) -> Self::IntoIter {
        self.map.into_iter().map(|(k, _)| k)
    }
}

impl<'a, K: Eq + Hash> IntoIterator for &'a OrderedSet<K> {
    type Item = &'a K;
    type IntoIter = crate::Keys<'a, K, ()>;

    fn into_iter(self) -> Self::IntoIter {
        self.map.keys()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iterates_in_insertion_order() {
        let mut s = OrderedSet::new();
        s.insert("c");
        s.insert("a");
        s.insert("b");
        assert_eq!(s.iter().copied().collect::<Vec<_>>(), vec!["c", "a", "b"]);
        assert_eq!(s.len(), 3);
    }

    #[test]
    fn reinserting_keeps_first_position() {
        let mut s = OrderedSet::new();
        assert!(s.insert("a"));
        assert!(s.insert("b"));
        assert!(!s.insert("a"));
        assert_eq!(s.iter().copied().collect::<Vec<_>>(), vec!["a", "b"]);
    }

    #[test]
    fn remove_then_insert_moves_to_end() {
        let mut s: OrderedSet<&str> = ["a", "b", "c"].into_iter().collect();
        assert!(s.remove("a"));
        assert!(!s.remove("a"));
        assert!(!s.contains("a"));
        s.insert("a");
        assert_eq!(s.into_iter().collect::<Vec<_>>(), vec!["b", "c", "a"]);
    }
}
