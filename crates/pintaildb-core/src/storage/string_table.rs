//! The distinct strings of a dictionary while DICT_FSST estimates and fills it. The strings stay where the column has
//! them, and each is hashed once, however often the table is asked, extended or grown.

use hashbrown::{DefaultHashBuilder, HashTable};
use std::hash::BuildHasher;

#[derive(Default)]
pub(super) struct StringTable<'a> {
    hasher: DefaultHashBuilder,
    /// the hash of a string, and where it is in `strings`
    slots: HashTable<(u64, u32)>,
    strings: Vec<&'a [u8]>,
}

impl<'a> StringTable<'a> {
    pub fn hash(&self, string: &[u8]) -> u64 {
        self.hasher.hash_one(string)
    }

    /// The index of a string: how many were there when it came.
    pub fn find(&self, hash: u64, string: &[u8]) -> Option<u32> {
        let same = |slot: &(u64, u32)| slot.0 == hash && self.strings[slot.1 as usize] == string;
        self.slots.find(hash, same).map(|slot| slot.1)
    }

    /// Adds a string that isn't there.
    pub fn insert(&mut self, hash: u64, string: &'a [u8]) {
        let index = self.strings.len() as u32;
        self.slots.insert_unique(hash, (hash, index), |slot| slot.0);
        self.strings.push(string);
    }

    pub fn len(&self) -> usize {
        self.strings.len()
    }

    /// Takes the strings out and keeps the memory.
    pub fn clear(&mut self) {
        self.slots.clear();
        self.strings.clear();
    }
}
