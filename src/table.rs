//! A hash table without keys. It holds only the numbers of its entries; the caller
//! finds an entry's key in the document, and compares it when the hashes agree.

use std::hash::{DefaultHasher, Hasher};

use crate::array::{Array, Part};

#[derive(Default)]
pub struct Table {
    /// An entry's number plus one, or 0. The length is a power of two.
    slots: Array<u32>,
    /// Part of each entry's hash.
    hashes: Array<u32>,
}

fn hash(key: &str) -> u32 {
    let mut hasher = DefaultHasher::new();
    hasher.write(key.as_bytes());
    hasher.finish() as u32
}

impl Table {
    /// For [`Document::parts`](crate::Document::parts).
    pub fn parts(&mut self) -> [&mut dyn Part; 2] {
        [&mut self.slots, &mut self.hashes]
    }

    /// The entry with this key, where `has_key` says whether a numbered entry has it.
    pub fn find(&self, key: &str, mut has_key: impl FnMut(u32) -> bool) -> Option<u32> {
        let hash = hash(key);
        self.probe(hash)
            .map_while(|slot| self.slots[slot].checked_sub(1))
            .find(|entry| self.hashes[*entry as usize] == hash && has_key(*entry))
    }

    /// Adds an entry, which gets the next number. Its key has to be new.
    pub fn push(&mut self, key: &str) -> u32 {
        let entry = self.hashes.len() as u32;
        self.hashes.push(hash(key));
        if self.hashes.len() * 4 > self.slots.len() * 3 {
            self.slots = Array::filled(0, (self.slots.len() * 2).max(8));
            (0..entry).for_each(|entry| self.place(entry));
        }
        self.place(entry);
        entry
    }

    fn place(&mut self, entry: u32) {
        let free = self.probe(self.hashes[entry as usize]).find(|slot| self.slots[*slot] == 0);
        self.slots[free.expect("a quarter of the slots is free")] = entry + 1;
    }

    /// The slots where an entry with this hash may be, in order.
    fn probe(&self, hash: u32) -> impl Iterator<Item = usize> + use<> {
        let count = self.slots.len();
        (0..count).map(move |step| (hash as usize + step) & (count - 1))
    }
}
