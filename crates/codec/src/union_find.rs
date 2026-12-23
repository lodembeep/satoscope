//! The union-find that joins the addresses spent together (#27).
//!
//! A copy of the one in `ingest::clusters` as `m3` has it, which `ingest`
//! is to use instead once the branches meet. The first two tests are its
//! tests.

/// A union-find over ids `0..len`, whose roots are always the smallest id
/// of their group, so the result never depends on the order of the joins.
#[derive(Debug, Clone)]
pub struct UnionFind {
    parent: Vec<u32>,
}

impl UnionFind {
    /// Every id in a group of its own.
    #[must_use]
    pub fn new(len: u32) -> Self {
        Self {
            parent: (0..len).collect(),
        }
    }

    /// How many ids there are.
    #[must_use]
    pub fn len(&self) -> u32 {
        u32::try_from(self.parent.len()).unwrap_or(u32::MAX)
    }

    /// Whether there is no id at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.parent.is_empty()
    }

    /// The root of every id's group, by id, in the memory of the
    /// union-find. `between` is called before every `step` ids.
    ///
    /// # Errors
    ///
    /// Returns what `between` returns.
    pub fn into_roots<E>(
        mut self,
        step: u32,
        mut between: impl FnMut() -> Result<(), E>,
    ) -> Result<Vec<u32>, E> {
        for id in 0..self.len() {
            if id.is_multiple_of(step) {
                between()?;
            }
            // A parent is never above its id, so it has its root by now.
            let parent = self.parent[id as usize];
            self.parent[id as usize] = self.parent[parent as usize];
        }

        Ok(self.parent)
    }

    /// The root of `id`'s group. Shortens the path on the way.
    ///
    /// # Panics
    ///
    /// Panics if `id` is out of range.
    pub fn find(&mut self, id: u32) -> u32 {
        let mut root = id;
        while self.parent[root as usize] != root {
            root = self.parent[root as usize];
        }
        let mut id = id;
        while self.parent[id as usize] != root {
            let next = self.parent[id as usize];
            self.parent[id as usize] = root;
            id = next;
        }
        root
    }

    /// Joins the groups of `a` and `b`, under the smaller root.
    ///
    /// # Panics
    ///
    /// Panics if either id is out of range.
    pub fn union(&mut self, a: u32, b: u32) {
        let (a, b) = (self.find(a), self.find(b));
        let (low, high) = (a.min(b), a.max(b));
        self.parent[high as usize] = low;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_is_rooted_at_its_smallest_id_in_any_order() {
        let mut groups = UnionFind::new(10);
        groups.union(7, 7);
        assert_eq!(groups.find(7), 7, "joined with itself");
        groups.union(9, 4);
        groups.union(4, 6);
        groups.union(6, 2);
        assert_eq!([2, 4, 6, 9].map(|id| groups.find(id)), [2; 4]);
        assert_eq!(groups.find(3), 3);

        // The same joins in reverse give the same roots.
        let mut reverse = UnionFind::new(10);
        for (a, b) in [(6, 2), (4, 6), (9, 4)] {
            reverse.union(b, a);
        }
        assert_eq!(
            (0..10).map(|id| reverse.find(id)).collect::<Vec<_>>(),
            (0..10).map(|id| groups.find(id)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_long_chain_is_found_without_recursion() {
        let len = 1_000_000;
        let mut groups = UnionFind::new(len);
        for id in 1..len {
            // Each new id under the last root keeps the chain one long.
            groups.parent[id as usize] = id - 1;
        }
        assert_eq!(groups.find(len - 1), 0);
        assert_eq!(
            groups.parent[(len - 1) as usize],
            0,
            "the path is shortened"
        );
    }

    #[test]
    fn the_roots_are_each_groups_smallest_id() {
        let mut groups = UnionFind::new(6);
        groups.union(5, 3);
        groups.union(3, 1);
        groups.union(4, 2);
        assert_eq!(groups.len(), 6);
        let mut calls = 0;
        let roots = groups.into_roots(4, || {
            calls += 1;
            Ok::<_, ()>(())
        });
        assert_eq!(roots, Ok(vec![0, 1, 2, 1, 2, 1]));
        assert_eq!(calls, 2);
        assert!(UnionFind::new(0).is_empty());
    }
}
