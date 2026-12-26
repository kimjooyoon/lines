use std::marker::PhantomData;

#[cfg(test)]
#[path = "log_batch_tests.rs"]
mod batch_tests;
#[cfg(test)]
#[path = "log_history_tests.rs"]
mod history_tests;
#[path = "log_preparation.rs"]
mod preparation;
#[cfg(test)]
#[path = "log_sharing_tests.rs"]
mod sharing_tests;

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

const INLINE: usize = 30;
const STAGING: usize = 126;

enum Record<const N: usize = INLINE> {
    Small { bytes: [u8; N], len: u8 },
    Large(Vec<u8>),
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
