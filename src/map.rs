use std::collections::{BTreeMap, btree_map::Entry as Pending};
use std::iter::from_fn;
use std::ops::Bound::{Included, Unbounded};
use std::sync::atomic::{AtomicU32, Ordering};

#[cfg(test)]
#[path = "map_costs.rs"]
mod costs;
#[cfg(test)]
#[path = "map_edit_tests.rs"]
mod edit_tests;
#[path = "map_entries.rs"]
mod entries;
#[cfg(test)]
#[path = "map_key_tests.rs"]
mod key_tests;
#[cfg(test)]
#[path = "map_offset_tests.rs"]
mod offset_tests;
#[path = "map_packing.rs"]
mod packing;
#[cfg(test)]
#[path = "map_view_tests.rs"]
mod view_tests;

use bytemuck::{Pod, Zeroable};
use compact_str::CompactString;
use serde::{Serialize, de::DeserializeOwned};

use crate::array::{Array, Part, Piece};

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(transparent)]
struct Entry(u64);

enum Entries {
    Wide(Array<Entry>),
    Short(Array<u32>),
    Sparse(Array<u32>, Array<[u32; 2]>),
}

const ESCAPE: u32 = 63 << 26;
const RARE: usize = 4;

struct Snapshot {
    bytes: Array<u8>,
    entries: Entries,
    removed: BTreeMap<usize, u64>,
}

pub struct Map<V> {
    saved: Snapshot,
    positions: [AtomicU32; 4],
    new: BTreeMap<CompactString, Option<V>>,
}

impl<V> Default for Map<V> {
    fn default() -> Self {
        Map {
            positions: Default::default(),
            saved: Snapshot {
                bytes: Array::default(),
                entries: Entries::Wide(Array::default()),
                removed: BTreeMap::new(),
            },
            new: BTreeMap::new(),
        }
    }
}

impl<V: Serialize + DeserializeOwned + Clone> Map<V> {
    pub fn is_empty(&self) -> bool {
        self.merged("").next().is_none()
    }

    pub fn prefix_len(&self, prefix: &str, limit: usize) -> usize {
        if limit == 0 {
            return 0;
        }
        let mut count = self.snapshot_prefix_len(prefix, limit.saturating_add(self.new.len()));
        if self.new.is_empty() || count.saturating_sub(self.new.len()) >= limit {
            return count.min(limit);
        }
        let changes =
            self.new.range::<str, _>((Included(prefix), Unbounded)).take_while(|(k, _)| k.starts_with(prefix));
        let probes = count.min(limit) / 16;
        if self.new.len() > probes && changes.clone().nth(probes).is_some() {
            return self.merged(prefix).take(limit).take_while(|(key, _)| key.starts_with(prefix.as_bytes())).count();
        }
        for (key, value) in changes {
            count -= usize::from(self.saved.at(key).is_some());
            count += usize::from(value.is_some());
        }
        count.min(limit)
    }

    fn snapshot_prefix_len(&self, prefix: &str, limit: usize) -> usize {
        let start = self.saved.place(prefix);
        let slack = self.saved.removed.len().saturating_mul(64);
        let count = self.raw_prefix_len(start, prefix, limit.saturating_add(slack));
        if count == 0 || slack == 0 {
            return count;
        }
        let end = start + count;
        let mut live = count;
        for (&word, &bits) in self.saved.removed.range(start / 64..=(end - 1) / 64) {
            let offset = word * 64;
            let mask = (u64::MAX << start.saturating_sub(offset)) & (u64::MAX >> (offset + 64).saturating_sub(end));
            live -= (bits & mask).count_ones() as usize;
        }
        live.min(limit)
    }

    fn raw_prefix_len(&self, start: usize, prefix: &str, limit: usize) -> usize {
        let matches = |at| self.saved.key(&self.saved.entries.get(at)).starts_with(prefix.as_bytes());
        let mut hi = limit.min(self.saved.entries.len() - start);
        if hi == 0 || !matches(start) {
            return 0;
        }
        if matches(start + hi - 1) {
            return hi;
        }
        let mut lo = 1;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if matches(start + mid) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    pub fn view<'a, T: serde::Deserialize<'a>>(
        &'a self,
        key: &str,
        pending: impl FnOnce(&'a V) -> T,
    ) -> Result<Option<T>, postcard::Error> {
        self.read_view(key, pending, || self.saved.at(key))
    }

    pub fn views<'a, T: serde::Deserialize<'a>>(
        &'a self,
        pending: impl Fn(&'a V) -> T,
    ) -> impl FnMut(&str) -> Result<Option<T>, postcard::Error> {
        let saved = &self.saved;
        let (mut last, mut next) = (usize::MAX, usize::MAX);
        move |key| {
            self.read_view(key, &pending, || {
                let at = saved.hinted(key, next)?;
                next = if at.abs_diff(last) == 1 {
                    if at > last { at + 1 } else { at.wrapping_sub(1) }
                } else {
                    usize::MAX
                };
                last = at;
                Some(at)
            })
        }
    }

    fn read_view<'a, T: serde::Deserialize<'a>>(
        &'a self,
        key: &str,
        pending: impl FnOnce(&'a V) -> T,
        locate: impl FnOnce() -> Option<usize>,
    ) -> Result<Option<T>, postcard::Error> {
        if let Some(value) = self.new.get(key) {
            return Ok(value.as_ref().map(pending));
        }
        let Some(at) = locate() else { return Ok(None) };
        self.saved_view(at).map(Some)
    }

    fn saved_view<'a, T: serde::Deserialize<'a>>(&'a self, at: usize) -> Result<T, postcard::Error> {
        let (value, rest) = postcard::take_from_bytes(self.saved.value(at))?;
        if !rest.is_empty() {
            return Err(postcard::Error::DeserializeBadEncoding);
        }
        Ok(value)
    }

    pub fn scan_bound(&self) -> usize {
        self.saved.entries.len() + self.new.len()
    }

    pub fn value_views<'a, T: serde::Deserialize<'a>>(
        &'a self,
        pending: impl Fn(&'a V) -> T + 'a,
    ) -> impl Iterator<Item = Result<T, postcard::Error>> + 'a {
        self.raw_views(pending).map(|(_, value)| value)
    }

    pub fn entry_views<'a, T: serde::Deserialize<'a>>(
        &'a self,
        pending: impl Fn(&'a V) -> T + 'a,
    ) -> impl Iterator<Item = (&'a str, Result<T, postcard::Error>)> + 'a {
        self.raw_views(pending).map(|(key, value)| (std::str::from_utf8(key).expect("keys are text"), value))
    }

    fn raw_views<'a, T: serde::Deserialize<'a>>(
        &'a self,
        pending: impl Fn(&'a V) -> T + 'a,
    ) -> impl Iterator<Item = (&'a [u8], Result<T, postcard::Error>)> + 'a {
        self.merged("").map(move |(key, entry)| {
            (
                key,
                match entry {
                    Ok(at) => self.saved_view(at),
                    Err(v) => Ok(pending(v)),
                },
            )
        })
    }

    fn slot(key: &str) -> usize {
        let prefix = u32::from(key.as_bytes().first().copied().unwrap_or_default());
        (prefix.wrapping_mul(0x9e37_79b9) >> 30) as usize
    }

    fn locate(&self, key: &str) -> Option<usize> {
        let slot = &self.positions[Self::slot(key)];
        let word = slot.load(Ordering::Relaxed);
        let last = (word >> 8) as usize;
        let step = word as i8;
        let at = if step == 0 {
            self.saved.at(key)?
        } else {
            self.saved.hinted(key, last.wrapping_add_signed(step as isize))?
        };
        let delta = i8::try_from(at.wrapping_sub(last) as isize).unwrap_or_default();
        slot.store((at as u32) << 8 | u32::from(delta as u8), Ordering::Relaxed);
        Some(at)
    }

    pub fn get(&self, key: &str) -> Option<V> {
        if let Some(pending) = self.new.get(key) {
            return pending.clone();
        }
        self.locate(key).map(|at| self.saved.read(at))
    }

    pub fn update(&mut self, key: CompactString, change: impl FnOnce(&mut Option<V>)) {
        match self.new.entry(key) {
            Pending::Occupied(mut e) => {
                change(e.get_mut());
                if e.get().is_none() {
                    if let Some(at) = self.saved.at(e.key()) {
                        self.saved.remove(at);
                    }
                    e.remove();
                }
            }
            Pending::Vacant(e) => {
                let last = (*self.positions[Self::slot(e.key())].get_mut() >> 8) as usize;
                let at = self.saved.hinted(e.key(), last);
                let mut value = at.map(|i| self.saved.read(i));
                change(&mut value);
                if value.is_some() {
                    e.insert(value);
                } else if let Some(at) = at {
                    self.saved.remove(at);
                }
            }
        }
    }

    pub fn has(&self, key: &str) -> bool {
        if self.new.is_empty() {
            return self.saved.at(key).is_some();
        }
        self.new.get(key).map_or_else(|| self.saved.at(key).is_some(), Option::is_some)
    }

    pub fn insert(&mut self, key: CompactString, value: V) {
        self.new.insert(key, Some(value));
    }

    pub fn remove(&mut self, key: &str) {
        self.new.remove(key);
        if let Some(at) = self.locate(key) {
            self.saved.remove(at);
        }
    }

    pub fn remove_owned(&mut self, key: CompactString) {
        self.remove(&key);
    }

    fn merged<'a>(&'a self, from: &str) -> impl Iterator<Item = (&'a [u8], Result<usize, &'a V>)> + use<'a, V> {
        let name = |at| self.saved.key(&self.saved.entries.get(at));
        let mut old = (self.saved.place(from)..self.saved.entries.len())
            .filter(|&at| self.saved.live(at))
            .map(move |at| (name(at), at))
            .peekable();
        let mut new = self.new.range::<str, _>((Included(from), Unbounded)).peekable();
        from_fn(move || {
            loop {
                let next = new.peek().map(|(key, _)| key.as_bytes());
                if let Some((key, at)) = old.next_if(|(key, _)| next.is_none_or(|next| *key < next)) {
                    return Some((key, Ok(at)));
                }
                let (key, value) = new.next()?;
                old.next_if(|(old, _)| *old == key.as_bytes());
                if let Some(value) = value {
                    return Some((key.as_bytes(), Err(value)));
                }
            }
        })
    }

    pub fn sample_keys(&self, limit: usize) -> Vec<&str> {
        if limit == 0 {
            return Vec::new();
        }
        let step = (self.saved.entries.len() + self.new.len()).div_ceil(limit).max(1);
        let text = |key| std::str::from_utf8(key).expect("keys are text");
        if self.new.is_empty() && self.saved.removed.is_empty() {
            (0..self.saved.entries.len())
                .step_by(step)
                .map(|i| text(self.saved.key(&self.saved.entries.get(i))))
                .collect()
        } else {
            self.merged("").step_by(step).map(|(key, _)| text(key)).collect()
        }
    }

    pub fn common_prefix(&self) -> &str {
        let (first, last) = if self.new.is_empty() && self.saved.removed.is_empty() {
            if self.saved.entries.len() == 0 {
                return "";
            }
            (
                self.saved.key(&self.saved.entries.get(0)),
                self.saved.key(&self.saved.entries.get(self.saved.entries.len() - 1)),
            )
        } else {
            let mut keys = self.merged("").map(|(key, _)| key);
            let Some(first) = keys.next() else {
                return "";
            };
            (first, keys.last().unwrap_or(first))
        };
        let len = first.iter().zip(last).take_while(|(a, b)| a == b).count();
        let key = std::str::from_utf8(first).expect("keys are text");
        &key[..key.floor_char_boundary(len)]
    }

    pub fn from<'a>(&'a self, key: &str) -> impl Iterator<Item = (&'a str, V)> + use<'a, V> {
        self.merged(key).map(|(key, value)| {
            (std::str::from_utf8(key).expect("keys are text"), value.map_or_else(V::clone, |at| self.saved.read(at)))
        })
    }
}
