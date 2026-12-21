//! A bounded cache from script hash to `addr_id`.

use std::collections::HashMap;

use codec::primitives::AddrId;

/// Keeps recently used scripts, in a fixed amount of memory.
///
/// Scripts live in two generations. When the new one is full it becomes the
/// old one, and the previous old one is dropped. A script found in the old
/// generation moves back to the new one, so what is in use stays.
#[derive(Debug)]
pub(crate) struct ScriptCache {
    new: HashMap<[u8; 32], AddrId>,
    old: HashMap<[u8; 32], AddrId>,

    /// Most scripts in each generation.
    generation: usize,
}

impl ScriptCache {
    /// Creates an empty cache holding up to twice `generation` scripts.
    pub(crate) fn new(generation: usize) -> Self {
        Self {
            new: HashMap::new(),
            old: HashMap::new(),
            generation,
        }
    }

    pub(crate) fn get(&mut self, script_hash: &[u8; 32]) -> Option<AddrId> {
        if let Some(&addr_id) = self.new.get(script_hash) {
            return Some(addr_id);
        }

        let addr_id = self.old.remove(script_hash)?;
        self.insert(*script_hash, addr_id);

        Some(addr_id)
    }

    pub(crate) fn insert(&mut self, script_hash: [u8; 32], addr_id: AddrId) {
        if self.new.len() >= self.generation {
            // Reuses the memory of the generation that is dropped.
            std::mem::swap(&mut self.new, &mut self.old);
            self.new.clear();
        }

        self.new.insert(script_hash, addr_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stays_bounded_and_keeps_what_is_used() {
        let mut cache = ScriptCache::new(10);
        cache.insert([0; 32], AddrId(0));

        for id in 1..=200 {
            cache.insert([id; 32], AddrId(u32::from(id)));

            assert!(cache.new.len() + cache.old.len() <= 20);
            assert_eq!(cache.get(&[id; 32]), Some(AddrId(u32::from(id))));
            assert_eq!(cache.get(&[0; 32]), Some(AddrId(0)), "always in use");
        }

        assert_eq!(cache.get(&[1; 32]), None, "unused for long, so dropped");
    }
}
