//! A hash table without keys. It holds only the numbers of its entries; the caller
//! finds an entry's key in the document, and compares it when the hashes agree.

use std::hash::{DefaultHasher, Hasher};

use crate::array::{Array, Part};

#[derive(Default)]
pub struct Table {
    /// Zero or an entry number plus one with a hash tag in the unused high bits.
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
        let (main, tail) = self.sizes();
        let (mask, tag) = self.slot_bits(hash);
        let mut search = |start, len| {
            probe(hash, start, len)
                .map(|slot| self.slots[slot])
                .take_while(|&slot| slot != 0)
                .filter(|slot| slot & !mask == tag)
                .map(|slot| (slot & mask) - 1)
                .find(|entry| self.hashes[*entry as usize] == hash && has_key(*entry))
        };
        search(0, main).or_else(|| search(main, tail))
    }

    /// Adds an entry, which gets the next number. Its key has to be new.
    pub fn push(&mut self, key: &str) -> u32 {
        let entry = self.hashes.len();
        self.hashes.push(hash(key));
        let grow = self.hashes.len() * 4 > self.slots.len() * 3;
        if grow {
            self.slots = Array::filled(0, (self.slots.len() * 2).max(8));
        }
        let (main, tail) = self.sizes();
        if grow {
            for i in 0..entry {
                self.place(i, 0, main);
            }
        } else if tail > 0 && entry.is_multiple_of(tail / 2) {
            // Each resize occurs at a batch boundary. Fold the last half-full
            // batch into the main index before starting the next one.
            for i in entry - tail / 2..entry {
                self.place(i, 0, main);
            }
            for i in main..main + tail {
                self.slots[i] = 0;
            }
        }
        if tail == 0 {
            self.place(entry, 0, main);
        } else {
            self.place(entry, main, tail);
        }
        entry as u32
    }

    // Isolate random appends in one eighth of the existing slots so a snapshot
    // can reuse the rest. At most 11/16 of all slots are in the main index
    // when the next half-full tail would instead trigger a resize.
    fn sizes(&self) -> (usize, usize) {
        let len = self.slots.len();
        let tail = if len >= 65536 { len / 8 } else { 0 };
        (len - tail, tail)
    }

    // The total capacity is a power of two. High hash bits select a slot.
    // Store low hash bits above the entry number to skip unrelated hash pages.
    fn slot_bits(&self, hash: u32) -> (u32, u32) {
        let mask = self.slots.len().wrapping_sub(1) as u32;
        (mask, hash.rotate_left(mask.count_ones()) & !mask)
    }

    fn place(&mut self, entry: usize, start: usize, len: usize) {
        let hash = self.hashes[entry];
        let (_, tag) = self.slot_bits(hash);
        let free = probe(hash, start, len).find(|slot| self.slots[*slot] == 0);
        self.slots[free.expect("the index has room")] = tag | (entry as u32 + 1);
    }
}

fn probe(hash: u32, start: usize, len: usize) -> impl Iterator<Item = usize> {
    let first = ((u128::from(hash) * len as u128) >> 32) as usize;
    (start + first..start + len).chain(start..start + first)
}
