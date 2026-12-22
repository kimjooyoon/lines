use std::marker::PhantomData;

use bytemuck::{Pod, Zeroable};
use serde::{Serialize, de::DeserializeOwned};

use crate::Table;
use crate::array::{Array, Part};

const NONE: u32 = u32::MAX;

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Location {
    start: u64,
    key: u32,
    thing: u32,
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct History {
    before: [u32; 3],
    flags: u32,
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(transparent)]
struct Entry(u32);

impl Entry {
    const BLOCK: usize = 32;
    const START: u64 = (1 << 14) - 1;
    const KEY: u32 = (1 << 9) - 2;
    const THING: u32 = (1 << 8) - 1;
    const SHARED: u32 = 1 << 31;
    const WIDE: u32 = (Self::KEY + 1) << 14;

    fn new(at: Location, flags: u32, [start, first]: [u64; 2], wide: &mut Array<Location>) -> Self {
        let delta = at.start - start;
        let bits = if delta <= Self::START && at.key <= Self::KEY && at.thing <= Self::THING {
            delta as u32 | (at.key << 14) | (at.thing << 23)
        } else {
            let index = wide.len() - first as usize;
            wide.push(at);
            Self::WIDE | index as u32
        };
        Self(if flags >> 3 == 0 { bits } else { bits | Self::SHARED })
    }

    #[inline]
    fn location(self, [start, first]: [u64; 2], wide: &Array<Location>) -> Location {
        if self.0 & Self::WIDE == Self::WIDE {
            return wide[first as usize + (self.0 as usize & Self::START as usize)];
        }
        Location {
            start: start + (u64::from(self.0) & Self::START),
            key: (self.0 & Self::WIDE) >> 14,
            thing: (self.0 >> 23) & Self::THING,
        }
    }
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Group {
    start: u64,
    length: u32,
    last: u32,
}

pub struct Prepared<T>(Record, PhantomData<T>);

pub struct Batch<T> {
    bytes: Vec<u8>,
    ends: Vec<usize>,
    failed: bool,
    things: PhantomData<T>,
}

pub struct Ready<T> {
    bytes: Vec<u8>,
    ends: Vec<usize>,
    next: usize,
    things: PhantomData<T>,
}

impl<T> Default for Batch<T> {
    fn default() -> Self {
        Batch { bytes: Vec::new(), ends: Vec::new(), failed: false, things: PhantomData }
    }
}

impl<T: Serialize> Batch<T> {
    pub fn with_capacity(things: usize) -> Self {
        Batch { ends: Vec::with_capacity(things), ..Batch::default() }
    }

    pub fn push(&mut self, thing: &T) -> Result<(), String> {
        if self.failed {
            return Err("this batch failed before".into());
        }
        if let Err(error) = postcard::to_io(thing, &mut self.bytes) {
            *self = Batch { failed: true, ..Batch::default() };
            return Err(error.to_string());
        }
        self.ends.push(self.bytes.len());
        Ok(())
    }

    pub fn ready(self, things: usize) -> Result<Ready<T>, String> {
        let Batch { bytes, ends, failed, .. } = self;
        if failed || ends.len() != things || ends.last().copied().unwrap_or(0) != bytes.len() {
            return Err("the batch is not whole".into());
        }
        Ok(Ready { bytes, ends, next: 0, things: PhantomData })
    }
}

impl<T> Ready<T> {
    pub fn left(&self) -> usize {
        self.ends.len() - self.next
    }

    fn take(&mut self) -> &[u8] {
        let start = self.next.checked_sub(1).map_or(0, |before| self.ends[before]);
        let end = self.ends[self.next];
        self.next += 1;
        &self.bytes[start..end]
    }
}

const INLINE: usize = 30;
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

#[derive(Debug, PartialEq)]
pub enum Prior<T> {
    Empty,
    One(T),
    Many,
}

type Candidates = [[(u16, u16); 4]; 256];

pub struct Log<T> {
    bytes: Array<u8>,
    entries: Array<Entry>,
    bases: Array<[u64; 2]>,
    history: Array<History>,
    wide: Array<Location>,
    keys: Table,
    groups: [(Array<Group>, Table); 3],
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
            bases: Array::default(),
            history: Array::default(),
            wide: Array::default(),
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
    pub fn reserve_appends(&mut self, batch: usize, key_bytes: usize) {
        let batch = batch.min(32768);
        if batch >= 1023 {
            self.bytes.reserve(key_bytes.min(1 << 20) + 1024);
            self.entries.reserve(batch);
            self.history.reserve(batch);
            self.keys.reserve(batch);
        }
    }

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

    pub fn parts(&mut self) -> Vec<&mut dyn Part> {
        let mut parts: Vec<&mut dyn Part> =
            vec![&mut self.bytes, &mut self.entries, &mut self.bases, &mut self.history, &mut self.wide];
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

    pub fn push(&mut self, key: &str, groups: [&str; 3], thing: &T) -> Result<(), String> {
        let prepared = self.prepare_next(thing)?;
        self.commit(key, groups, prepared);
        Ok(())
    }

    pub fn prepare(thing: &T) -> Result<Prepared<T>, String> {
        postcard::serialize_with_flavor(thing, Record::Small { bytes: [0; STAGING], len: 0 })
            .map(|bytes| Prepared(bytes, PhantomData))
            .map_err(|e| e.to_string())
    }

    pub fn prepare_next(&mut self, thing: &T) -> Result<Prepared<T>, String> {
        postcard::to_io(thing, std::mem::take(&mut self.scratch))
            .map(|bytes| Prepared(Record::Large(bytes), PhantomData))
            .map_err(|e| e.to_string())
    }

    pub fn commit(&mut self, key: &str, groups: [&str; 3], Prepared(record, _): Prepared<T>) {
        self.append(key, groups, record.bytes());
        self.reuse(record);
    }

    pub fn commit_next(&mut self, key: &str, groups: [&str; 3], ready: &mut Ready<T>) {
        self.append(key, groups, ready.take());
    }

    pub fn commit_with_history(
        &mut self,
        key: &str,
        groups: [&str; 3],
        Prepared(record, _): Prepared<T>,
        kind: usize,
    ) -> Prior<T> {
        assert!(kind < groups.len());
        let previous = self.append(key, groups, record.bytes())[kind];
        self.reuse(record);
        self.prior(previous, kind)
    }

    pub fn commit_next_with_history(
        &mut self,
        key: &str,
        groups: [&str; 3],
        ready: &mut Ready<T>,
        kind: usize,
    ) -> Prior<T> {
        assert!(kind < groups.len());
        let previous = self.append(key, groups, ready.take())[kind];
        self.prior(previous, kind)
    }

    fn prior(&self, previous: u32, kind: usize) -> Prior<T> {
        if previous == NONE {
            return Prior::Empty;
        }
        let index = previous as usize;
        if self.history[index].before[kind] != NONE {
            return Prior::Many;
        }
        Prior::One(self.value(index, self.location(index)).expect("a prepared log value"))
    }

    fn reuse(&mut self, record: Record) {
        if let Record::Large(mut thing) = record
            && thing.capacity() <= 4096
            && thing.capacity() > self.scratch.capacity()
        {
            thing.clear();
            self.scratch = thing;
        }
    }

    fn append(&mut self, key: &str, groups: [&str; 3], thing: &[u8]) -> [u32; 3] {
        let (number, mut before) = (self.entries.len() as u32, [NONE; 3]);
        let start = self.write(key.as_bytes());
        let mut flags = self.shared_value(thing);
        if flags == 0 {
            self.write(thing);
        }
        for (kind, name) in groups.into_iter().enumerate() {
            if let Some(group) = self.group(kind, name) {
                before[kind] = std::mem::replace(&mut self.groups[kind].0[group as usize].last, number);
            } else if name == key {
                flags |= 1 << kind;
            } else {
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
        let at = Location { start, key: key.len() as u32, thing: thing.len() as u32 };
        let row = self.entries.len();
        if row.is_multiple_of(Entry::BLOCK) {
            self.bases.push([start, self.wide.len() as u64]);
        }
        self.entries.push(Entry::new(at, flags, self.bases[row / Entry::BLOCK], &mut self.wide));
        self.history.push(History { before, flags });
        before
    }

    #[inline]
    fn location(&self, row: usize) -> Location {
        self.entries[row].location(self.bases[row / Entry::BLOCK], &self.wide)
    }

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

        if len < 64 {
            return 0;
        }
        let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let sample = word(0) ^ word(bytes.len() / 2).rotate_left(21) ^ word(bytes.len() - 8).rotate_left(42);
        let tag = ((sample ^ (sample >> 32)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 48) as u16;
        let slot = tag as u8 as usize;
        if let Some(recent) = &self.recent {
            for &(seen, row) in &recent[slot] {
                if seen != tag {
                    continue;
                }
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
        let e = self.location(index);
        if e.thing as usize == bytes.len() {
            let at = self.value_start(index, e);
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
        self.find(name).filter(|at| self.history[*at as usize].flags & (1 << kind) != 0)
    }

    #[inline]
    fn group(&self, kind: usize, name: &str) -> Option<u32> {
        let (groups, names) = &self.groups[kind];
        let matches = |group: u32| {
            let Group { start, length, .. } = groups[group as usize];
            self.read(start, length) == name.as_bytes()
        };
        if groups.len() <= 4 {
            return (0..groups.len() as u32).find(|&group| matches(group));
        }
        names.find(name, matches)
    }

    fn find(&self, key: &str) -> Option<u32> {
        self.keys.find(key, |entry| {
            let entry = self.location(entry as usize);
            self.read(entry.start, entry.key) == key.as_bytes()
        })
    }

    pub fn has(&self, key: &str) -> bool {
        self.find(key).is_some()
    }

    pub fn get(&self, key: &str) -> Option<T> {
        let row = self.find(key)? as usize;
        self.value(row, self.location(row))
    }

    fn value_start(&self, index: usize, at: Location) -> u64 {
        let end = at.start + u64::from(at.key);
        if self.entries[index].0 & Entry::SHARED == 0 { end } else { end - u64::from(self.history[index].flags >> 3) }
    }

    fn value<'a, V: serde::Deserialize<'a>>(&'a self, index: usize, at: Location) -> Option<V> {
        postcard::from_bytes(self.read(self.value_start(index, at), at.thing)).ok()
    }

    pub fn views<'a, V: serde::Deserialize<'a>>(&'a self) -> impl FnMut(&str) -> Option<V> + 'a {
        let mut next = usize::MAX;
        move |key| {
            if next < self.entries.len() {
                let entry = self.location(next);
                if self.read(entry.start, entry.key) == key.as_bytes() {
                    next += 1;
                    return self.value(next - 1, entry);
                }
            }
            let index = self.find(key)? as usize;
            next = index + 1;
            self.value(index, self.location(index))
        }
    }

    pub fn next_number(&self) -> u32 {
        self.entries.len() as u32
    }

    pub fn entry(&self, number: u32) -> Option<(String, T)> {
        self.entry_view(number).map(|(name, value)| (name.to_owned(), value))
    }

    pub fn entry_view<'a, V: serde::Deserialize<'a>>(&'a self, number: u32) -> Option<(&'a str, V)> {
        if number >= self.next_number() {
            return None;
        }
        let entry = self.location(number as usize);
        let name = std::str::from_utf8(self.read(entry.start, entry.key)).ok()?;
        Some((name, self.value(number as usize, entry)?))
    }

    pub fn all(&self) -> impl Iterator<Item = (String, T)> {
        (0..self.entries.len() as u32).filter_map(|number| self.entry(number))
    }

    pub fn of<'a>(&'a self, kind: usize, name: &str) -> impl Iterator<Item = (String, T)> + use<'a, T> {
        self.rows_of(kind, name).filter_map(|number| self.entry(number))
    }

    pub fn rows_of<'a>(&'a self, kind: usize, name: &str) -> impl Iterator<Item = u32> + use<'a, T> {
        let last = self.group(kind, name).map_or_else(
            || self.singleton(kind, name).unwrap_or(NONE),
            |group| self.groups[kind].0[group as usize].last,
        );
        let is_one = |number: &u32| *number != NONE;
        let before = move |number: &u32| Some(self.history[*number as usize].before[kind]).filter(is_one);
        std::iter::successors(Some(last).filter(is_one), before)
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
        assert!(log.rows_of(kind, "가나").eq([5, 3, 1]));
        assert!(log.rows_of(kind, "absent").next().is_none());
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
            let start = |n: usize| log.value_start(n, log.location(n));
            assert_eq!(start(i), start(i % 2));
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
            assert_eq!(log.location(i).thing as usize, size);
            expected.push((key, value));
        }
        assert!(log.all().eq(expected));
    }
}

#[test]
fn compact_locations_preserve_every_boundary_and_shared_flag() {
    assert_eq!((size_of::<Entry>(), size_of::<History>()), (4, 16));
    let mut wide = Array::default();
    for start in [0, Entry::START, Entry::START + 1, u64::MAX] {
        for key in [0, Entry::KEY, Entry::KEY + 1, u32::MAX] {
            for thing in [0, Entry::THING, Entry::THING + 1, u32::MAX] {
                for flags in [0, 7, 8, u32::MAX] {
                    let len = wide.len();
                    let entry = Entry::new(Location { start, key, thing }, flags, [0, 0], &mut wide);
                    let at = entry.location([0, 0], &wide);
                    assert_eq!((at.start, at.key, at.thing), (start, key, thing));
                    assert_eq!(entry.0 & Entry::SHARED != 0, flags > 7);
                    let large = start > Entry::START || key > Entry::KEY || thing > Entry::THING;
                    assert_eq!(wide.len(), len + usize::from(large));
                }
            }
        }
    }
}

#[test]
fn compact_and_wide_rows_share_history_after_snapshot_append() {
    let path = std::env::temp_dir().join(format!("log-wide-{}", std::process::id()));
    let mut log = Log::<String>::default();
    let mut rows = Vec::new();
    for batch in 0..3 {
        for i in 0..67 {
            let key = format!("{}.{batch}.{i}", "한".repeat(if i % 2 == 0 { 350 } else { 1 }));
            let value = "v".repeat(match i % 6 {
                0 | 1 => 4094,
                2 | 3 => 4093,
                _ => 125,
            });
            log.push(&key, ["g", &key, "z"], &value).unwrap();
            rows.push((key, value));
        }
        assert!(!log.wide.is_empty() && log.wide.len() < log.next_number() as usize);
        assert!(log.entries.iter().any(|e| e.0 & Entry::SHARED != 0 && e.0 & Entry::WIDE == Entry::WIDE));
        crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        log = Log::default();
        crate::array::open(&mut log.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(log.all().eq(rows.iter().cloned()));
        assert!(log.of(0, "g").eq(rows.iter().rev().cloned()));
        let mut read = log.views::<&str>();
        for (key, value) in &rows {
            assert_eq!(read(key), Some(value.as_str()));
            assert_eq!(log.of(1, key).next(), Some((key.clone(), value.clone())));
        }
    }
}

#[test]
fn compact_blocks_restart_after_large_offsets_and_bound_dense_storage() {
    let mut log = Log::<String>::default();
    for i in 0..1024 {
        let id = format!("id{i}");
        log.push(&id, ["a", "b", "c"], &id).unwrap();
    }
    assert_eq!(log.bases.len(), 32);
    assert!(log.wide.is_empty());
    assert_eq!(log.entries.len() * size_of::<Entry>() + log.bases.len() * size_of::<[u64; 2]>(), 4608);
    let large = "a".repeat(16384);
    log.push("large", ["a", "b", "c"], &large).unwrap();
    for i in 1..=Entry::BLOCK {
        let id = format!("other{i}");
        log.push(&id, ["a", "b", "c"], &id).unwrap();
        assert_eq!(log.get(&id), Some(id));
    }
    assert_eq!(log.wide.len(), Entry::BLOCK);
    assert_eq!(log.get("large"), Some(large));
    assert_eq!(log.get("id1023").as_deref(), Some("id1023"));
    let mut read = log.views::<&str>();
    for i in [31, 32, 5, 4, 31, 1023, 0] {
        let id = format!("id{i}");
        assert_eq!(read(&id), Some(id.as_str()));
        assert_eq!(read("missing"), None);
    }
}

#[test]
fn long_keys_and_large_unique_values_use_their_exact_storage_paths() {
    for (width, length, wide) in [
        (500, 8, false),
        (510, 8, false),
        (511, 8, true),
        (12, 126, false),
        (12, 127, false),
        (12, 253, false),
        (12, 254, true),
        (12, 4093, true),
    ] {
        let mut log = Log::<String>::default();
        for i in 0..96 {
            let key = format!("{i:0width$}");
            let value = format!("{i:0length$}");
            log.push(&key, ["p", "m", "s"], &value).unwrap();
            assert_eq!(log.entry(i), Some((key, value)));
        }
        assert_eq!(log.wide.len(), if wide { 96 } else { 0 });
        assert_eq!(
            log.entries.len() * size_of::<Entry>()
                + log.bases.len() * size_of::<[u64; 2]>()
                + log.wide.len() * size_of::<Location>(),
            if wide { 1968 } else { 432 }
        );
    }
}

#[cfg(test)]
struct Text(Option<String>);

#[cfg(test)]
impl Serialize for Text {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        let text = self.0.as_ref().ok_or_else(|| serde::ser::Error::custom("no text"))?;
        text.serialize(to)
    }
}

#[cfg(test)]
impl<'a> serde::Deserialize<'a> for Text {
    fn deserialize<D: serde::Deserializer<'a>>(from: D) -> Result<Self, D::Error> {
        String::deserialize(from).map(|text| Text(Some(text)))
    }
}

#[test]
fn a_shared_batch_leaves_the_bytes_and_history_of_single_preparations() {
    let path = std::env::temp_dir().join(format!("batch-{}", std::process::id()));
    let saved = |log: &mut Log<Text>| {
        crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        bytes
    };
    let sizes = [0, 1, 28, 29, 30, 31, 125, 126, 127, 128, 4095, 4096, 4097, 20_000];
    let things: Vec<Text> =
        (0..200).map(|i| Text(Some(format!("{}", i % 3).repeat(sizes[i * 5 % sizes.len()])))).collect();
    let groups = |i: usize| ["payer", ["a", "b"][i % 2], if i.is_multiple_of(7) { "p" } else { "q" }];
    let (mut one, mut shared) = (Log::<Text>::default(), Log::<Text>::default());
    let mut batch = Batch::with_capacity(things.len());
    things.iter().for_each(|thing| batch.push(thing).unwrap());
    let mut ready = batch.ready(things.len()).unwrap();
    for (i, thing) in things.iter().enumerate() {
        let key = format!("k{i}");
        assert_eq!(ready.left(), things.len() - i);
        if i.is_multiple_of(2) {
            one.commit(&key, groups(i), Log::prepare(thing).unwrap());
            shared.commit_next(&key, groups(i), &mut ready);
        } else {
            let kind = i / 2 % 3;
            let before = one.commit_with_history(&key, groups(i), Log::prepare(thing).unwrap(), kind);
            let now = shared.commit_next_with_history(&key, groups(i), &mut ready, kind);
            assert_eq!(std::mem::discriminant(&before), std::mem::discriminant(&now), "{i}");
            assert!(match (before, now) {
                (Prior::One(before), Prior::One(now)) => before.0 == now.0,
                _ => true,
            });
        }
    }
    assert_eq!(ready.left(), 0);
    assert_eq!(saved(&mut one), saved(&mut shared));
    for (i, thing) in things.iter().enumerate() {
        assert_eq!(shared.get(&format!("k{i}")).unwrap().0, thing.0);
    }
    assert!(shared.all().map(|(key, _)| key).eq((0..things.len()).map(|i| format!("k{i}"))));
    for (kind, name) in [(0, "payer"), (1, "a"), (1, "b"), (2, "p"), (2, "q")] {
        let newest_first = (0..things.len()).rev().filter(|&i| groups(i)[kind] == name);
        assert!(shared.of(kind, name).map(|(key, _)| key).eq(newest_first.map(|i| format!("k{i}"))));
    }
}

#[test]
fn a_batch_that_fails_or_is_short_gives_nothing() {
    for fails in [0, 2, 4] {
        let mut batch = Batch::<Text>::default();
        let mut pushed = (0..5).map(|i| batch.push(&Text((i != fails).then(|| "x".repeat(40)))).is_ok());
        assert!((0..5).all(|i| pushed.next() == Some(i < fails)), "{fails}");
        assert!(batch.ready(fails).is_err());
    }
    let mut short = Batch::<Text>::default();
    short.push(&Text(Some("x".into()))).unwrap();
    assert!(short.ready(2).is_err());
    assert_eq!(Batch::<Text>::default().ready(0).unwrap().left(), 0);
    let mut nothing = Batch::<()>::default();
    let mut log = Log::<()>::default();
    (0..3).for_each(|_| nothing.push(&()).unwrap());
    let mut ready = nothing.ready(3).unwrap();
    for key in ["a", "b", "c"] {
        log.commit_next(key, ["g", "g", "g"], &mut ready);
    }
    assert_eq!((ready.left(), log.get("c"), log.of(0, "g").count()), (0, Some(()), 3));
}
