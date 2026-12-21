//! Things that are over: each has a key of its own and belongs to groups, and none changes again.
//!
//! They stay on disk, and only those that are asked for are read. So a document can have a long history, and a question
//! takes as long as what is still going on.

use std::marker::PhantomData;

use bytemuck::{Pod, Zeroable};
use serde::{Serialize, de::DeserializeOwned};

use crate::Table;
use crate::array::{Array, Part};

const NONE: u32 = u32::MAX;

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Entry {
    start: u64,
    /// How long the key is, and then the thing.
    key: u32,
    thing: u32,
    /// The entry before this one in each group.
    before: [u32; 3],
    /// Bit k means this key was the first member of an identically named group of kind k.
    /// The upper 29 bits point back to a byte-identical value, never to another link.
    flags: u32,
}

impl Entry {
    fn value_start(self) -> u64 {
        self.start + u64::from(self.key) - u64::from(self.flags >> 3)
    }
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Group {
    start: u64,
    length: u32,
    last: u32,
}

/// One serialized value, ready for an infallible append to a log of the same type.
pub struct Prepared<T>(Record, PhantomData<T>);

// A whole batch can be outstanding at once. Keep short receipts in the
// batch itself, spilling once without asking the serializer to run again.
const INLINE: usize = 30;
// Only the record being serialized gets extra room. Wait for the last
// field before allocating the exact size of a medium receipt.
const STAGING: usize = 126;

enum Record<const N: usize = INLINE> {
    Small { bytes: [u8; N], len: u8 },
    Large(Vec<u8>),
}

impl Record {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Small { bytes, len } => &bytes[..*len as usize],
            Self::Large(bytes) => bytes,
        }
    }
}

impl postcard::ser_flavors::Flavor for Record<STAGING> {
    type Output = Record;

    #[inline]
    fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
        self.try_extend(&[byte])
    }

    #[inline]
    fn try_extend(&mut self, input: &[u8]) -> postcard::Result<()> {
        match self {
            Self::Small { bytes, len } => {
                let start = *len as usize;
                if input.len() <= STAGING - start {
                    bytes[start..start + input.len()].copy_from_slice(input);
                    *len += input.len() as u8;
                } else {
                    let mut out = Vec::with_capacity(start + input.len());
                    out.extend_from_slice(&bytes[..start]);
                    out.extend_from_slice(input);
                    *self = Self::Large(out);
                }
            }
            Self::Large(bytes) => {
                // A long field can be followed by just a few flags. Keep
                // geometric growth without doubling the entire payload.
                if input.len() > bytes.capacity() - bytes.len() {
                    bytes.reserve_exact(input.len().max(bytes.len() / 2));
                }
                bytes.extend_from_slice(input);
            }
        }
        Ok(())
    }

    fn finalize(self) -> postcard::Result<Record> {
        Ok(match self {
            Self::Small { bytes, len } if len as usize <= INLINE => {
                Record::Small { bytes: bytes[..INLINE].try_into().unwrap(), len }
            }
            Self::Small { bytes, len } => Record::Large(bytes[..len as usize].to_vec()),
            Self::Large(bytes) => Record::Large(bytes),
        })
    }
}

/// What was already in a group before a commit. Only the second commit decodes a value.
#[derive(Debug, PartialEq)]
pub enum Prior<T> {
    Empty,
    One(T),
    Many,
}

type Candidates = [[(u16, u16); 4]; 256];

/// Things with a key and three groups.
pub struct Log<T> {
    bytes: Array<u8>,
    entries: Array<Entry>,
    keys: Table,
    /// For each of the three kinds of groups.
    groups: [(Array<Group>, Table); 3],
    // Scratch space is private to this log and is never part of a snapshot.
    scratch: Vec<u8>,
    recent: Option<Box<Candidates>>,
    period: u16,
    resume: u16,
    things: PhantomData<T>,
}

impl<T> Default for Log<T> {
    fn default() -> Self {
        Log {
            bytes: Array::default(),
            entries: Array::default(),
            keys: Table::default(),
            groups: Default::default(),
            scratch: Vec::new(),
            recent: None,
            period: 3,
            resume: 33,
            things: PhantomData,
        }
    }
}

impl<T: Serialize + DeserializeOwned> Log<T> {
    /// Reserve the remaining key bytes and indexes of a large append.
    /// Hints are unverified and must not determine which entries are accepted.
    pub fn reserve_appends(&mut self, batch: usize, key_bytes: usize) {
        let batch = batch.min(32768);
        if batch >= 1023 {
            self.bytes.reserve(key_bytes.min(1 << 20) + 1024);
            self.entries.reserve(batch);
            self.keys.reserve(batch);
        }
    }

    /// Hint which mapped indexes a large batch of new keys will probe.
    pub fn prefetch_appends(&self, batch: usize) {
        if batch < 1024 {
            return;
        }
        self.keys.prefetch(batch, true);
        for (groups, names) in &self.groups {
            names.prefetch(batch, false);
            if groups.len() <= batch.min(65536) {
                groups.prefetch(0..groups.len());
            }
        }
    }

    /// For [`Document::parts`](crate::Document::parts).
    pub fn parts(&mut self) -> Vec<&mut dyn Part> {
        let mut parts: Vec<&mut dyn Part> = vec![&mut self.bytes, &mut self.entries];
        parts.extend(self.keys.parts());
        for (groups, names) in &mut self.groups {
            parts.push(groups);
            parts.extend(names.parts());
        }
        parts
    }

    fn write(&mut self, bytes: &[u8]) -> u64 {
        let start = self.bytes.len() as u64;
        self.bytes.extend(bytes);
        start
    }

    fn read(&self, start: u64, length: u32) -> &[u8] {
        self.bytes.slice(start as usize..start as usize + length as usize)
    }

    /// The key has to be new.
    pub fn push(&mut self, key: &str, groups: [&str; 3], thing: &T) -> Result<(), String> {
        let prepared = self.prepare_next(thing)?;
        self.commit(key, groups, prepared);
        Ok(())
    }

    /// Prepare every value in a batch before changing its indexes.
    pub fn prepare(thing: &T) -> Result<Prepared<T>, String> {
        postcard::serialize_with_flavor(thing, Record::Small { bytes: [0; STAGING], len: 0 })
            .map(|bytes| Prepared(bytes, PhantomData))
            .map_err(|e| e.to_string())
    }

    /// Like prepare, but reuse storage from an earlier commit. Each outstanding
    /// value owns its bytes until it is committed or dropped.
    pub fn prepare_next(&mut self, thing: &T) -> Result<Prepared<T>, String> {
        postcard::to_io(thing, std::mem::take(&mut self.scratch))
            .map(|bytes| Prepared(Record::Large(bytes), PhantomData))
            .map_err(|e| e.to_string())
    }

    /// The key has to be new, as for push.
    pub fn commit(&mut self, key: &str, groups: [&str; 3], prepared: Prepared<T>) {
        self.append(key, groups, prepared);
    }

    /// Commit and inspect the previous group links without looking up the group again.
    pub fn commit_with_history(
        &mut self,
        key: &str,
        groups: [&str; 3],
        prepared: Prepared<T>,
        kind: usize,
    ) -> Prior<T> {
        assert!(kind < groups.len());
        let previous = self.append(key, groups, prepared)[kind];
        if previous == NONE {
            return Prior::Empty;
        }
        let entry = self.entries[previous as usize];
        if entry.before[kind] != NONE {
            return Prior::Many;
        }
        Prior::One(self.value(entry).expect("a prepared log value"))
    }

    fn append(&mut self, key: &str, groups: [&str; 3], Prepared(record, _): Prepared<T>) -> [u32; 3] {
        let (number, mut before) = (self.entries.len() as u32, [NONE; 3]);
        let start = self.write(key.as_bytes());
        let thing = record.bytes();
        let mut flags = self.shared_value(thing);
        if flags == 0 {
            self.write(thing);
        }
        for (kind, name) in groups.into_iter().enumerate() {
            if let Some(group) = self.group(kind, name) {
                before[kind] = std::mem::replace(&mut self.groups[kind].0[group as usize].last, number);
            } else if name == key {
                // The key index already locates this group until a second member arrives.
                flags |= 1 << kind;
            } else {
                // If every earlier entry created a group, none can still be implicit.
                if self.groups[kind].0.len() < self.entries.len() {
                    before[kind] = self.singleton(kind, name).unwrap_or(NONE);
                }
                let at = if key.starts_with(name) { start } else { self.write(name.as_bytes()) };
                let (groups, names) = &mut self.groups[kind];
                groups.push(Group { start: at, length: name.len() as u32, last: number });
                names.push(name);
            }
        }
        self.keys.push(key);
        self.entries.push(Entry { start, key: key.len() as u32, thing: thing.len() as u32, before, flags });
        // A single large record must not pin its allocation for the life of the log.
        if let Record::Large(mut thing) = record
            && thing.capacity() <= 4096
            && thing.capacity() > self.scratch.capacity()
        {
            thing.clear();
            self.scratch = thing;
        }
        before
    }

    // Probe runs and alternating receipts first. On a miss, try just one
    // longer period. Alternate short periods with successive blocks of 32.
    // Keep a hit and reset the next long sweep when it breaks.
    fn shared_value(&mut self, bytes: &[u8]) -> u32 {
        if bytes.len() < INLINE {
            return 0;
        }
        let len = self.entries.len();
        let extra = usize::from(self.period);
        for offset in [1, 2, extra] {
            if offset > len || (offset == extra && bytes.len() > 4096) {
                return 0;
            }
            let link = self.identical(len - offset, bytes);
            if link != 0 {
                if offset == extra {
                    self.resume = 33;
                }
                return link;
            }
        }
        self.period = match self.period {
            32 => {
                let start = self.resume;
                self.resume = start.checked_add(32).unwrap_or(33);
                start
            }
            u16::MAX => 3,
            n if n.is_multiple_of(32) => 3,
            n => n + 1,
        };

        // Irregular repeats get four candidates in a lazy 4 KiB cache.
        // These are untrusted hints, even after a snapshot replacement.
        if len < 64 {
            return 0;
        }
        // Fold three samples into a table hint. Only identical() can authorize reuse.
        let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let sample = word(0) ^ word(bytes.len() / 2).rotate_left(21) ^ word(bytes.len() - 8).rotate_left(42);
        let tag = ((sample ^ (sample >> 32)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 48) as u16;
        let slot = tag as u8 as usize;
        if let Some(recent) = &self.recent {
            for &(seen, row) in &recent[slot] {
                if seen != tag {
                    continue;
                }
                // A wrapped row number can only cause an extra comparison.
                let age = usize::from((len as u16).wrapping_sub(row));
                if age != 0 && age <= len {
                    let link = self.identical(len - age, bytes);
                    if link != 0 {
                        return link;
                    }
                }
            }
        }
        let bucket = &mut self.recent.get_or_insert_with(|| Box::new([[(0, 0); 4]; 256]))[slot];
        bucket.rotate_right(1);
        bucket[0] = (tag, len as u16);
        0
    }

    fn identical(&self, index: usize, bytes: &[u8]) -> u32 {
        let e = self.entries[index];
        if e.thing as usize == bytes.len() {
            let at = e.value_start();
            let distance = self.bytes.len() as u64 - at;
            if distance > u64::from(u32::MAX >> 3) {
                return 0;
            }
            let prior = self.read(at, e.thing);
            if prior.last_chunk::<8>() == bytes.last_chunk::<8>() && prior == bytes {
                return (distance as u32) << 3;
            }
        }
        0
    }

    fn singleton(&self, kind: usize, name: &str) -> Option<u32> {
        self.find(name).filter(|at| self.entries[*at as usize].flags & (1 << kind) != 0)
    }

    #[inline]
    fn group(&self, kind: usize, name: &str) -> Option<u32> {
        let (groups, names) = &self.groups[kind];
        let matches = |group: u32| {
            let Group { start, length, .. } = groups[group as usize];
            self.read(start, length) == name.as_bytes()
        };
        // A few adjacent descriptors cost less to check than hashing every name.
        if groups.len() <= 4 {
            return (0..groups.len() as u32).find(|&group| matches(group));
        }
        names.find(name, matches)
    }

    fn find(&self, key: &str) -> Option<u32> {
        self.keys.find(key, |entry| {
            let entry = self.entries[entry as usize];
            self.read(entry.start, entry.key) == key.as_bytes()
        })
    }

    pub fn has(&self, key: &str) -> bool {
        self.find(key).is_some()
    }

    pub fn get(&self, key: &str) -> Option<T> {
        self.value(self.entries[self.find(key)? as usize])
    }

    fn value<'a, V: serde::Deserialize<'a>>(&'a self, entry: Entry) -> Option<V> {
        postcard::from_bytes(self.read(entry.value_start(), entry.thing)).ok()
    }

    /// Read a sequence using a borrowed value with the same serialized layout as T.
    /// Check the next append position first when scanning consecutive entries.
    pub fn views<'a, V: serde::Deserialize<'a>>(&'a self) -> impl FnMut(&str) -> Option<V> + 'a {
        let mut next = usize::MAX;
        move |key| {
            let index = if next < self.entries.len() && {
                let entry = self.entries[next];
                self.read(entry.start, entry.key) == key.as_bytes()
            } {
                next
            } else {
                self.find(key)? as usize
            };
            next = index + 1;
            self.value(self.entries[index])
        }
    }

    /// Stable position of the next append, for secondary indexes in the same snapshot.
    pub fn next_number(&self) -> u32 {
        self.entries.len() as u32
    }

    /// Read an archived key and value by zero-based append position.
    pub fn entry(&self, number: u32) -> Option<(String, T)> {
        self.entry_view(number).map(|(name, value)| (name.to_owned(), value))
    }

    /// Borrow the key and decode a compatible view directly from an archived row.
    pub fn entry_view<'a, V: serde::Deserialize<'a>>(&'a self, number: u32) -> Option<(&'a str, V)> {
        if number >= self.next_number() {
            return None;
        }
        let entry = self.entries[number as usize];
        let name = std::str::from_utf8(self.read(entry.start, entry.key)).ok()?;
        Some((name, self.value(entry)?))
    }

    /// Everything, in the order in which it came.
    pub fn all(&self) -> impl Iterator<Item = (String, T)> {
        (0..self.entries.len() as u32).filter_map(|number| self.entry(number))
    }

    /// What is in the group of this kind and name, the last one first.
    pub fn of<'a>(&'a self, kind: usize, name: &str) -> impl Iterator<Item = (String, T)> + use<'a, T> {
        let last = self.group(kind, name).map_or_else(
            || self.singleton(kind, name).unwrap_or(NONE),
            |group| self.groups[kind].0[group as usize].last,
        );
        let is_one = |number: &u32| *number != NONE;
        let before = move |number: &u32| Some(self.entries[*number as usize].before[kind]).filter(is_one);
        std::iter::successors(Some(last).filter(is_one), before).filter_map(|number| self.entry(number))
    }
}

#[cfg(test)]
#[test]
fn history_is_per_group_across_snapshot_reopens_and_prefixes() {
    let path = std::env::temp_dir().join(format!("prior-{}", std::process::id()));
    for kind in 0..3 {
        let mut log = Log::<u64>::default();
        for (i, prefix) in ["가", "가나", "", "가나", "가", "가나", ""].into_iter().enumerate() {
            let mut groups = ["other"; 3];
            groups[kind] = prefix;
            let key = format!("{prefix}.{i}");
            let previous = log.commit_with_history(&key, groups, Log::prepare(&(i as u64)).unwrap(), kind);
            let expected =
                [Prior::Empty, Prior::Empty, Prior::Empty, Prior::One(1), Prior::One(0), Prior::Many, Prior::One(2)];
            assert_eq!(previous, expected[i]);
            crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
            log = Log::default();
            crate::array::open(&mut log.parts(), std::fs::File::open(&path).unwrap()).unwrap();
            std::fs::remove_file(&path).unwrap();
            assert_eq!(log.get(&key), Some(i as u64));
            assert_eq!(log.next_number(), i as u32 + 1);
            assert_eq!(log.entry(i as u32), Some((key, i as u64)));
            assert_eq!(log.entry(log.next_number()), None);
            assert_eq!(log.entry(u32::MAX), None);
        }
        assert!(log.of(kind, "가나").map(|(_, n)| n).eq([5, 3, 1]));
        assert!(log.of(kind, "가").map(|(_, n)| n).eq([4, 0]));
        assert!(log.of(kind, "").map(|(_, n)| n).eq([6, 2]));
    }
}

#[cfg(test)]
#[test]
fn a_key_can_start_its_own_groups_or_join_an_older_one() {
    let mut log = Log::<u64>::default();
    let path = std::env::temp_dir().join(format!("implicit-{}", std::process::id()));
    let reopen = |log: &mut Log<u64>| {
        crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        *log = Log::default();
        crate::array::open(&mut log.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
    };
    log.push("root.a", ["root.a", "root", "root.a"], &1).unwrap();
    log.push("root", ["root", "root", "unrelated"], &2).unwrap();
    assert_eq!(log.groups[0].0.len(), 0);
    reopen(&mut log);
    assert!(log.of(0, "root").map(|(_, v)| v).eq([2]));
    assert!(log.of(1, "root").map(|(_, v)| v).eq([2, 1]));
    assert!(log.of(2, "root").next().is_none());
    assert_eq!(
        log.commit_with_history("root.b", ["root", "root", "root"], Log::prepare(&3).unwrap(), 0),
        Prior::One(2)
    );
    assert_eq!(
        log.commit_with_history("root.c", ["root", "root", "root.a"], Log::prepare(&4).unwrap(), 2),
        Prior::One(1)
    );
    reopen(&mut log);
    assert!(log.of(0, "root").map(|(_, v)| v).eq([4, 3, 2]));
    assert!(log.of(1, "root").map(|(_, v)| v).eq([4, 3, 2, 1]));
    assert!(log.of(2, "root").map(|(_, v)| v).eq([3]));
    assert!(log.of(2, "root.a").map(|(_, v)| v).eq([4, 1]));
    assert_eq!(log.get("root.a"), Some(1));
}

#[test]
fn prepared_records_keep_their_bytes_and_only_small_allocations_are_reused() {
    let mut log = Log::<String>::default();
    let first = "한글".repeat(50);
    let small = "x".to_owned();
    let large = "a".repeat(8192);
    let groups = ["payer", "project", "maker"];
    log.push("a", groups, &first).unwrap();
    let buffer = log.scratch.as_ptr();
    let b = log.prepare_next(&small).unwrap();
    assert_eq!(b.0.bytes().as_ptr(), buffer);
    assert_eq!(b.0.bytes(), Log::prepare(&small).unwrap().0.bytes());
    let c = log.prepare_next(&large).unwrap();
    assert_eq!(c.0.bytes(), Log::prepare(&large).unwrap().0.bytes());
    log.commit("c", groups, c);
    assert_eq!(log.scratch.capacity(), 0);
    log.commit("b", groups, b);
    assert_eq!(log.scratch.as_ptr(), buffer);
    let d = log.prepare_next(&first).unwrap();
    assert_eq!(d.0.bytes(), Log::prepare(&first).unwrap().0.bytes());
    log.commit("d", groups, d);
    assert_eq!(log.get("a"), Some(first.clone()));
    assert_eq!(log.get("b"), Some(small));
    assert_eq!(log.get("c"), Some(large));
    assert_eq!(log.get("d"), Some(first));
}

#[test]
fn borrowed_log_views_verify_adjacent_keys_across_reopen_and_append() {
    let path = std::env::temp_dir().join(format!("log-views-{}", std::process::id()));
    let mut log = Log::<(String, u64)>::default();
    let keys = ["a", "ab", "가", "가나", "z"];
    for (i, key) in keys.into_iter().enumerate() {
        if i == 3 {
            crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
            log = Log::default();
            crate::array::open(&mut log.parts(), std::fs::File::open(&path).unwrap()).unwrap();
            std::fs::remove_file(&path).unwrap();
        }
        log.push(key, ["", "", ""], &(key.repeat(80), i as u64)).unwrap();
    }
    let mut read = log.views::<(&str, u64)>();
    for key in ["a", "ab", "없는", "가", "가나", "z", "a", "가나", "가", "ab", "ab", "a", ""] {
        let owned = log.get(key);
        assert_eq!(read(key), owned.as_ref().map(|(v, n)| (v.as_str(), *n)));
    }
    for (i, key) in keys.into_iter().enumerate() {
        let (id, (text, n)) = log.entry_view::<(&str, u64)>(i as u32).unwrap();
        assert_eq!((id, n), (key, i as u64));
        assert_eq!(text, key.repeat(80));
    }
    assert!(log.entry_view::<(&str, u64)>(u32::MAX).is_none());
}

#[test]
fn prepared_batch_preserves_postcard_bytes_at_the_inline_boundary() {
    let mut log = Log::<String>::default();
    let mut batch = Vec::new();
    for size in [0, INLINE - 2, INLINE - 1, INLINE, INLINE + 1, 127, 128, 4096] {
        let text = "a".repeat(size);
        let expected = postcard::to_stdvec(&text).unwrap();
        let prepared = Log::prepare(&text).unwrap();
        assert_eq!(prepared.0.bytes(), expected);
        assert_eq!(matches!(prepared.0, Record::Small { .. }), expected.len() <= INLINE);
        batch.push((size.to_string(), text, prepared));
    }
    for (id, text, record) in batch.into_iter().rev() {
        log.commit(&id, ["p", "topic", "m"], record);
        assert_eq!(log.get(&id), Some(text));
    }
    let value = ("한글".repeat(8), 42u64, "b".repeat(100), u64::MAX);
    assert_eq!(Log::prepare(&value).unwrap().0.bytes(), postcard::to_stdvec(&value).unwrap());
}

#[test]
fn staged_receipts_allocate_after_the_last_field_and_survive_spills() {
    let mut log = Log::default();
    for size in (0..=STAGING + 2).chain([255, 4096]) {
        let value = ("x".repeat(size), [1u8; 12]);
        let expected = postcard::to_stdvec(&value).unwrap();
        let prepared = Log::prepare(&value).unwrap();
        assert_eq!(prepared.0.bytes(), expected);
        match &prepared.0 {
            Record::Small { .. } => assert!(expected.len() <= INLINE),
            Record::Large(bytes) if expected.len() <= STAGING => assert_eq!(bytes.capacity(), expected.len()),
            Record::Large(bytes) => assert!(bytes.capacity() <= expected.len() * 3 / 2),
        }
        let key = size.to_string();
        log.commit(&key, ["p", "topic", "m"], prepared);
        assert_eq!(log.get(&key), Some(value));
    }
    let many = vec![u64::MAX; 1024];
    assert_eq!(Log::prepare(&many).unwrap().0.bytes(), postcard::to_stdvec(&many).unwrap());
}

#[test]
fn group_history_crosses_the_small_scan_limit_on_mapped_and_new_rows() {
    let path = std::env::temp_dir().join(format!("log-groups-{}", std::process::id()));
    let mut log = Log::<u64>::default();
    let mut rows = std::collections::BTreeMap::<&str, Vec<u64>>::new();
    for (i, name) in
        ["own", "", "가", "가나", "ab", "own", "abc", "d", "e", "f", "g", "가", "own", ""].into_iter().enumerate()
    {
        let key = if i == 0 { "own".to_string() } else { format!("key{i}") };
        let group = rows.entry(name).or_default();
        let expected = match group.as_slice() {
            [] => Prior::Empty,
            [v] => Prior::One(*v),
            _ => Prior::Many,
        };
        let prepared = Log::prepare(&(i as u64)).unwrap();
        assert_eq!(log.commit_with_history(&key, [name; 3], prepared, i % 3), expected);
        group.push(i as u64);
        if matches!(i, 0 | 2 | 4 | 6 | 10) {
            crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
            log = Log::default();
            crate::array::open(&mut log.parts(), std::fs::File::open(&path).unwrap()).unwrap();
            std::fs::remove_file(&path).unwrap();
        }
        for kind in 0..3 {
            assert!(log.of(kind, "missing").next().is_none());
            for (&k, want) in &rows {
                assert!(log.of(kind, k).map(|(_, v)| v).eq(want.iter().rev().copied()));
            }
        }
    }
}

#[test]
fn repeated_values_keep_keys_and_group_links_across_reopens() {
    let path = std::env::temp_dir().join(format!("repeated-values-{}", std::process::id()));
    let mut log = Log::<String>::default();
    let values = ["가".repeat(48), "가".repeat(47) + "나"];
    let key = |i| format!("작업.{i:04}");
    let reopen = |log: &mut Log<String>| {
        crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        *log = Log::default();
        crate::array::open(&mut log.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
    };
    for i in 0..4096 {
        let id = key(i);
        let at = log.bytes.len();
        let value = &values[i % 2];
        log.push(&id, [&id, &id, &id], value).unwrap();
        if i >= 2 {
            assert_eq!(log.bytes.len(), at + id.len());
            assert_eq!(log.entries[i].value_start(), log.entries[i % 2].value_start());
        }
        if matches!(i, 1 | 2 | 2048 | 4095) {
            reopen(&mut log);
        }
    }
    {
        let mut read = log.views::<&str>();
        assert_eq!(log.all().count(), 4096);
        for (i, (id, value)) in log.all().enumerate() {
            assert_eq!(id, key(i));
            assert_eq!(value, values[i % 2]);
            assert_eq!(read(&id), Some(value.as_str()));
            assert_eq!(log.entry_view::<&str>(i as u32), Some((id.as_str(), value.as_str())));
        }
    }
    for kind in 0..3 {
        let id = key(4095 - kind);
        let next = format!("more{kind}");
        let previous = log.commit_with_history(&next, [&id; 3], Log::prepare(&values[1 - kind % 2]).unwrap(), kind);
        assert_eq!(previous, Prior::One(values[1 - kind % 2].clone()));
        reopen(&mut log);
        for group in 0..3 {
            assert!(log.of(group, &id).map(|(k, _)| k).eq([next.as_str(), id.as_str()]));
        }
    }
    assert_eq!(log.next_number(), 4099);
    assert_eq!(log.get(&key(4094)), Some(values[0].clone()));
}

#[test]
fn reservation_limits_untrusted_hints_and_does_not_create_receipts() {
    let mut log = Log::<u64>::default();
    log.reserve_appends(usize::MAX, usize::MAX);
    assert_eq!(log.next_number(), 0);
    assert!(log.bytes.pending_bytes() <= (1 << 20) + 1024);
    assert!(log.entries.pending_bytes() <= 32768 * size_of::<Entry>());
    assert!(log.parts().iter().map(|part| part.pending_bytes()).sum::<usize>() < 3 << 20);
    log.push("한", ["한"; 3], &7).unwrap();
    assert_eq!(log.entry(0), Some(("한".into(), 7)));
    assert_eq!(log.entry(1), None);
}

#[test]
fn periodic_receipts_relearn_after_reopen_and_never_alias_a_different_value() {
    let path = std::env::temp_dir().join(format!("receipt-period-{}", std::process::id()));
    let mut log = Log::<String>::default();
    let mut expected = Vec::new();
    for period in [3, 4, 5, 16, 32, 33, 64, 65, 257, 7, 3] {
        for i in 0..(4 * period + 128) {
            let id = format!("k{}", expected.len());
            let value = format!("{}.{:02}.{:02}", "가".repeat(40), period, i % period);
            let before = log.bytes.len();
            log.push(&id, ["p", "work", "m"], &value).unwrap();
            if i >= 4 * period + 64 {
                assert_eq!(log.bytes.len(), before + id.len());
            }
            expected.push((id, value));
        }
        crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        log = Log::default();
        crate::array::open(&mut log.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(log.all().eq(expected.iter().cloned()));
    }
    for (key, value) in expected {
        assert_eq!(log.get(&key), Some(value));
    }
}

#[test]
fn short_period_returns_after_unrelated_receipts() {
    let mut log = Log::<String>::default();
    for i in 0..4096 {
        let id = format!("k{i}");
        log.push(&id, ["p", "work", "m"], &format!("{i:040}")).unwrap();
    }
    for i in 0..128 {
        let id = format!("r{i}");
        let value = format!("r{:039}", i % 7);
        let before = log.bytes.len();
        log.push(&id, ["p", "work", "m"], &value).unwrap();
        if i >= 72 {
            assert_eq!(log.bytes.len(), before + id.len());
        }
        assert_eq!(log.get(&id), Some(value));
    }
}

#[test]
fn scattered_receipts_share_only_exact_bodies_even_with_stale_candidates() {
    let mut log = Log::<String>::default();
    let mut expected = Vec::new();
    let mut state = 7_u32;
    let mut shared = 0;
    for i in 0..4096 {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        let key = format!("r{i}");
        let value = format!("{}-{:03}", "영수증".repeat(8), state >> 25);
        if i == 64 {
            assert!(log.recent.is_none());
        }
        if i == 512 {
            // Simulate candidates left over from a different, longer snapshot.
            log.recent.as_mut().unwrap().fill([(0, 65535), (1, 1), (2, 2), (3, 3)]);
        }
        let before = log.bytes.len();
        log.push(&key, ["p", "work", "m"], &value).unwrap();
        if log.bytes.len() == before + key.len() {
            shared += 1;
        }
        expected.push((key, value));
    }
    assert!(shared > 3500);
    assert!(log.all().eq(expected));
}

#[test]
fn equal_samples_never_merge_different_receipts_across_row_wrap() {
    let mut log = Log::<String>::default();
    let mut expected = Vec::new();
    for i in 0..65600 {
        let key = format!("id{i}");
        let value = if i < 65500 {
            String::from("short")
        } else {
            // All three sampled words match. Only the unsampled digits vary.
            format!("{}{:02}{}", "a".repeat(16), (i * 7) % 13, "b".repeat(64))
        };
        log.push(&key, ["p", "work", "m"], &value).unwrap();
        expected.push((key, value));
    }
    assert!(log.all().eq(expected));
}

#[test]
fn receipt_candidates_compare_unsampled_bytes_and_size_boundaries() {
    for size in [INLINE - 1, INLINE, INLINE + 1, 127, 128, 130, 4095, 4096, 4097] {
        let mut log = Log::<String>::default();
        let mut expected = Vec::new();
        for i in 0..160 {
            let key = format!("r{i}");
            let mut body = vec![b'a'; size - if size < 129 { 1 } else { 2 }];
            if i % 2 == 0 {
                body[9] = b'b';
            }
            if i % 5 == 0 {
                *body.last_mut().unwrap() = b'c';
            }
            let value = String::from_utf8(body).unwrap();
            log.push(&key, ["p", "work", "m"], &value).unwrap();
            assert_eq!(log.entries[i].thing as usize, size);
            expected.push((key, value));
        }
        assert!(log.all().eq(expected));
    }
}
