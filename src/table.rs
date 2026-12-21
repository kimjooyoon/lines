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
    // Lookups can visit every active region. New unique keys only touch the
    // regions filling during this batch. Never request more than 4 KiB per
    // expected probe or 16 MiB per table, even for a huge archive.
    fn batch_slots(&self, batch: usize, insert_only: bool) -> std::ops::Range<usize> {
        let (main, group) = self.sizes();
        let count = self.hashes.len();
        let mut start = 0;
        let mut end = main;
        while end < self.slots.len() && count.saturating_add(batch) > limit(end) {
            if insert_only && count >= limit(end) {
                start = end;
            }
            end += group;
        }
        if end - start > batch.min(4096) * 1024 { 0..0 } else { start..end }
    }

    pub(crate) fn prefetch(&self, batch: usize, insert_only: bool) {
        self.slots.prefetch(self.batch_slots(batch, insert_only));
    }

    /// For [`Document::parts`](crate::Document::parts).
    pub fn parts(&mut self) -> [&mut dyn Part; 2] {
        [&mut self.slots, &mut self.hashes]
    }

    /// The entry with this key, where `has_key` says whether a numbered entry has it.
    pub fn find(&self, key: &str, mut has_key: impl FnMut(u32) -> bool) -> Option<u32> {
        let hash = hash(key);
        let (main, group) = self.sizes();
        let (mask, tag) = self.slot_bits(hash);
        // Slots are replaced as a whole at a resize, never appended across a mapping.
        let slots = self.slots.slice(0..self.slots.len());
        let mut search = |start: usize, len: usize| {
            let (before, after) = slots[start..start + len].split_at(home(hash, len));
            for run in [after, before] {
                for &slot in run {
                    if slot == 0 {
                        return None;
                    }
                    if slot & !mask == tag {
                        let entry = (slot & mask) - 1;
                        if self.hashes[entry as usize] == hash && has_key(entry) {
                            return Some(entry);
                        }
                    }
                }
            }
            None
        };
        if let Some(entry) = search(0, main) {
            return Some(entry);
        }
        let mut start = main;
        while start < slots.len() && self.hashes.len() > limit(start) {
            if let Some(entry) = search(start, group) {
                return Some(entry);
            }
            start += group;
        }
        None
    }

    pub(crate) fn reserve(&mut self, batch: usize) {
        self.hashes.reserve(batch);
        // Skip intermediate rebuilds only. Do not eagerly copy a large mapped table.
        if self.slots.len() < 65536 && self.hashes.len() + batch > limit(self.slots.len() * 2) {
            let mut size = self.slots.len().max(8);
            while limit(size) < self.hashes.len() + batch {
                size *= 2;
            }
            self.resize(size);
        }
    }

    fn resize(&mut self, size: usize) {
        self.slots = Array::filled(0, size);
        let (main, _) = self.sizes();
        for i in 0..self.hashes.len() {
            self.place(i, 0, main);
        }
    }

    /// Adds an entry, which gets the next number. Its key has to be new.
    pub fn push(&mut self, key: &str) -> u32 {
        let entry = self.hashes.len();
        if entry == limit(self.slots.len()) {
            self.resize((self.slots.len() * 2).max(8));
        }
        self.hashes.push(hash(key));
        let (main, group) = self.sizes();
        if entry < limit(main) {
            self.place(entry, 0, main);
        } else {
            let index = (entry - limit(main)) / limit(group);
            self.place(entry, main + index * group, group);
        }
        entry as u32
    }

    // At a resize the old entries fill 3/4 of the first half. Each of the
    // four remaining regions then fills to 3/4 in turn. No entries move until
    // the next resize, and the count alone tells a reader which regions are live.
    fn sizes(&self) -> (usize, usize) {
        let len = self.slots.len();
        if len < 65536 { (len, 0) } else { (len / 2, len / 8) }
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

fn limit(slots: usize) -> usize {
    slots / 4 * 3
}

fn home(hash: u32, len: usize) -> usize {
    ((u128::from(hash) * len as u128) >> 32) as usize
}

fn probe(hash: u32, start: usize, len: usize) -> impl Iterator<Item = usize> {
    let first = home(hash, len);
    (start + first..start + len).chain(start..start + first)
}

#[test]
fn batch_hints_cover_region_boundaries_without_fetching_sparse_tables() {
    let mut table = Table::default();
    assert_eq!(table.batch_slots(usize::MAX, false), 0..0);
    for n in 0..30721 {
        table.push(&n.to_string());
    }
    assert_eq!(table.batch_slots(1, false), 0..0);
    assert_eq!(table.batch_slots(1024, false), 0..49152);
    assert_eq!(table.batch_slots(1024, true), 40960..49152);
    assert_eq!(table.batch_slots(6143, true), 40960..49152);
    assert_eq!(table.batch_slots(6144, true), 40960..57344);
    assert_eq!(table.batch_slots(usize::MAX, false), 0..65536);
}

#[test]
fn a_wrapped_search_checks_the_key_and_stops_at_the_first_gap() {
    let mut table = Table::default();
    assert_eq!(table.find("empty", |_| unreachable!()), None);
    let key = (0..).map(|n| n.to_string()).find(|k| home(hash(k), 8) == 7).unwrap();
    // Simulate different keys with identical stored hashes, including one
    // beyond the empty slot at 1 that must never be visited.
    table.slots = Array::filled(0, 8);
    table.hashes = Array::filled(hash(&key), 3);
    let (_, tag) = table.slot_bits(hash(&key));
    table.slots[7] = tag | 1;
    table.slots[0] = tag | 2;
    table.slots[2] = tag | 3;
    let mut visited = Vec::new();
    assert_eq!(
        table.find(&key, |id| {
            visited.push(id);
            id == 1
        }),
        Some(1)
    );
    assert_eq!(visited, [0, 1]);
    assert_eq!(table.find(&key, |id| id == 2), None);
}

#[test]
fn reserved_keys_survive_partial_batches_region_boundaries_and_later_growth() {
    let mut table = Table::default();
    let key = |n| format!("주문-{n}");
    for i in 0..3 {
        table.push(&key(i));
    }
    table.reserve(32768);
    assert_eq!(table.slots.len(), 65536);
    for i in 3..=49152 {
        if matches!(i, 3 | 1024 | 24576 | 30720 | 36864 | 43008 | 49152) {
            assert_eq!(table.find(&key(i), |at| at == i), None);
            for j in [0, 2, i - 1] {
                assert_eq!(table.find(&key(j), |at| at == j), Some(j));
            }
        }
        assert_eq!(table.push(&key(i)), i);
    }
    assert_eq!(table.slots.len(), 131072);
    for i in 0..=49152 {
        assert_eq!(table.find(&key(i), |at| at == i), Some(i));
    }
}
