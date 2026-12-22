use std::collections::{BTreeMap, btree_map::Entry as Pending};
use std::iter::from_fn;
use std::ops::Bound::{Included, Unbounded};
use std::sync::atomic::{AtomicU32, Ordering};

use bytemuck::{Pod, Zeroable};
use compact_str::CompactString;
use serde::{Serialize, de::DeserializeOwned};

use crate::array::{Array, Part, Piece};

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(transparent)]
struct Entry(u64);

impl Entry {
    const OFFSET: u64 = (1 << 48) - 1;
    const LONG: usize = 255;

    fn at(self, offset: usize) -> Self {
        assert!(offset as u64 <= Self::OFFSET);
        Self((self.0 & !Self::OFFSET) | offset as u64)
    }

    fn length(bytes: &mut Vec<u8>, start: usize) -> u64 {
        let len = bytes.len() - start;
        if len < Self::LONG {
            return len as u64;
        }
        bytes.extend_from_slice(&[0; 8]);
        bytes.copy_within(start..start + len, start + 8);
        bytes[start..start + 8].copy_from_slice(&(len as u64).to_le_bytes());
        Self::LONG as u64
    }

    fn key(bytes: &mut Vec<u8>, start: usize, base: usize) -> Self {
        let offset = (base + start) as u64;
        assert!(offset <= Self::OFFSET);
        Self(offset | (Self::length(bytes, start) << 48))
    }

    #[inline]
    fn range(self, bytes: &Array<u8>) -> std::ops::Range<usize> {
        Self::field(bytes, (self.0 & Self::OFFSET) as usize, (self.0 >> 48) as u8)
    }

    fn field(bytes: &Array<u8>, start: usize, len: u8) -> std::ops::Range<usize> {
        if (len as usize) < Self::LONG {
            return start..start + len as usize;
        }
        Self::long_range(bytes, start)
    }

    fn end(text: &[u8], start: usize, len: u8) -> Option<usize> {
        let end = if (len as usize) < Self::LONG {
            start.checked_add(len as usize)?
        } else {
            let long = u64::from_le_bytes(*text.get(start..)?.first_chunk()?);
            start.checked_add(8)?.checked_add(usize::try_from(long).ok()?)?
        };
        (end <= text.len()).then_some(end)
    }

    #[cold]
    fn long_range(bytes: &Array<u8>, start: usize) -> std::ops::Range<usize> {
        let len = u64::from_le_bytes(bytes.slice(start..start + 8).try_into().unwrap()) as usize;
        start + 8..start + 8 + len
    }
}

enum Entries {
    Wide(Array<Entry>),
    Short(Array<u32>),
    Sparse(Array<u32>, Array<[u32; 2]>),
}

const ESCAPE: u32 = 63 << 26;
const RARE: usize = 4;

impl Entry {
    const SHORT_OFFSET: u64 = (1 << 26) - 1;

    fn fits(&self) -> bool {
        self.0 & !(Self::SHORT_OFFSET | (63 << 48)) == 0
    }

    fn unescaped(&self) -> bool {
        self.fits() && self.0 >> 48 < 63
    }

    fn sparse(self, long: &mut Vec<[u32; 2]>, before: usize) -> u32 {
        if self.unescaped() {
            return self.short();
        }
        long.push([self.0 as u32, (self.0 >> 32) as u32]);
        ESCAPE + (before + long.len() - 1) as u32
    }

    fn short(self) -> u32 {
        debug_assert!(self.fits());
        ((self.0 & Self::SHORT_OFFSET) | (self.0 >> 48) << 26) as u32
    }

    fn expand(word: u32) -> Self {
        Self((u64::from(word) & Self::SHORT_OFFSET) | (u64::from(word >> 26) << 48))
    }

    #[inline]
    fn sparse_at(word: u32, long: &Array<[u32; 2]>) -> Self {
        if word < ESCAPE {
            return Self::expand(word);
        }
        let [low, high] = long[(word - ESCAPE) as usize];
        Self(u64::from(low) | u64::from(high) << 32)
    }
}

impl From<Vec<Entry>> for Entries {
    fn from(rows: Vec<Entry>) -> Self {
        if rows.len() >= 1024 {
            if rows.iter().all(Entry::fits) {
                return Self::Short(rows.into_iter().map(Entry::short).collect::<Vec<_>>().into());
            }
            let escaped = rows.iter().filter(|row| !row.unescaped()).count();
            if escaped <= rows.len() / RARE && escaped <= 1 << 26 {
                let mut long = Vec::with_capacity(escaped);
                let words: Vec<_> = rows.into_iter().map(|row| row.sparse(&mut long, 0)).collect();
                return Self::Sparse(words.into(), long.into());
            }
        }
        Self::Wide(rows.into())
    }
}

impl Entries {
    fn len(&self) -> usize {
        match self {
            Self::Wide(a) => a.len(),
            Self::Short(a) | Self::Sparse(a, _) => a.len(),
        }
    }

    fn get(&self, i: usize) -> Entry {
        match self {
            Self::Wide(a) => a[i],
            Self::Short(a) => Entry::expand(a[i]),
            Self::Sparse(a, long) => Entry::sparse_at(a[i], long),
        }
    }

    fn partition_point(&self, before: impl Fn(Entry) -> bool) -> usize {
        match self {
            Self::Wide(a) => a.partition_point(|&e| before(e)),
            Self::Short(a) => a.partition_point(|&e| before(Entry::expand(e))),
            Self::Sparse(a, long) => a.partition_point(|&e| before(Entry::sparse_at(e, long))),
        }
    }

    fn copy_range(&self, range: std::ops::Range<usize>, out: &mut Vec<Entry>) {
        match self {
            Self::Wide(a) => a.copy_range(range, out),
            Self::Short(a) => out.extend(range.map(|i| Entry::expand(a[i]))),
            Self::Sparse(a, long) => out.extend(range.map(|i| Entry::sparse_at(a[i], long))),
        }
    }

    fn append_batch(&mut self, rows: Vec<Entry>) {
        match self {
            Self::Wide(a) => return a.append_batch(rows),
            Self::Short(a) if rows.iter().all(Entry::fits) => {
                return a.append_batch(rows.into_iter().map(Entry::short).collect());
            }
            Self::Sparse(a, long) => {
                let escaped = long.len() + rows.iter().filter(|row| !row.unescaped()).count();
                if escaped <= (a.len() + rows.len()) / RARE && escaped <= 1 << 26 {
                    let mut more = Vec::new();
                    a.append_batch(rows.into_iter().map(|row| row.sparse(&mut more, long.len())).collect());
                    return long.append_batch(more);
                }
            }
            Self::Short(_) => {}
        }
        let mut all = Vec::with_capacity(self.len() + rows.len());
        self.copy_range(0..self.len(), &mut all);
        all.extend(rows);
        *self = all.into();
    }
}

impl Part for Entries {
    fn minimum_bytes(&self) -> u64 {
        match self {
            Self::Wide(a) => a.minimum_bytes(),
            Self::Short(a) => a.minimum_bytes() + 1,
            Self::Sparse(a, long) => a.minimum_bytes() + long.minimum_bytes() + 5,
        }
    }

    fn pending_bytes(&self) -> usize {
        match self {
            Self::Wide(a) => a.pending_bytes(),
            Self::Short(a) => a.pending_bytes(),
            Self::Sparse(a, long) => a.pending_bytes() + long.pending_bytes(),
        }
    }

    fn save(&self, file: &std::fs::File, at: u64, is_there: bool) -> std::io::Result<u64> {
        use std::os::unix::fs::FileExt;
        match self {
            Self::Wide(a) => a.save(file, at, is_there),
            Self::Short(a) => {
                let end = a.save(file, at, is_there)?;
                file.write_all_at(&[4], end)?;
                Ok(end + 1)
            }
            Self::Sparse(a, long) => {
                let end = a.save(file, at, is_there)?;
                let end = long.save(file, end, false)?;
                let mut tail = [5; 5];
                tail[..4].copy_from_slice(&(long.len() as u32).to_le_bytes());
                file.write_all_at(&tail, end)?;
                Ok(end + 5)
            }
        }
    }

    fn check(&self, text: &[u8]) -> std::io::Result<()> {
        let Self::Sparse(words, long) = self else { return Ok(()) };
        let mut next = 0;
        let any = |block: &&[u32]| block.iter().fold(false, |any, &word| any | (word >= ESCAPE));
        for &word in words.slice(0..words.len()).chunks(64).filter(any).flatten().filter(|&&word| word >= ESCAPE) {
            if (word - ESCAPE) as usize != next || next >= long.len() {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            let entry = Entry::sparse_at(word, long).0;
            let start = (entry & Entry::OFFSET) as usize;
            Entry::end(text, start, (entry >> 48) as u8)
                .and_then(|end| Entry::end(text, end, (entry >> 56) as u8))
                .ok_or(std::io::ErrorKind::InvalidData)?;
            next += 1;
        }
        if next != long.len() {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    fn open(&mut self, mut piece: Piece) -> std::io::Result<()> {
        let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
        if piece.len().is_multiple_of(2) {
            let mut a = Array::default();
            a.open(piece)?;
            *self = Self::Wide(a);
            return Ok(());
        }
        let mut words = Array::default();
        *self = match piece.pop() {
            Some(4) => {
                words.open(piece)?;
                Self::Short(words)
            }
            Some(5) => {
                let count = *piece.last_chunk::<4>().ok_or_else(invalid)?;
                piece.split_off(piece.len() - 4).ok_or_else(invalid)?;
                let bytes = (u32::from_le_bytes(count) as usize).checked_mul(8).ok_or_else(invalid)?;
                let tail = piece.split_off(piece.len().checked_sub(bytes).ok_or_else(invalid)?).ok_or_else(invalid)?;
                let mut long = Array::default();
                long.open(tail)?;
                words.open(piece)?;
                Self::Sparse(words, long)
            }
            _ => return Err(invalid()),
        };
        Ok(())
    }
}

struct Snapshot {
    bytes: Array<u8>,
    entries: Entries,
    removed: BTreeMap<usize, u64>,
}

impl Snapshot {
    fn live(&self, at: usize) -> bool {
        self.removed.is_empty() || self.removed.get(&(at / 64)).is_none_or(|bits| bits & (1 << (at % 64)) == 0)
    }

    fn remove(&mut self, at: usize) {
        *self.removed.entry(at / 64).or_default() |= 1 << (at % 64);
    }

    fn key(&self, entry: &Entry) -> &[u8] {
        self.bytes.slice(entry.range(&self.bytes))
    }

    fn after_last(&self, key: &str) -> bool {
        self.entries.len() == 0 || self.key(&self.entries.get(self.entries.len() - 1)) < key.as_bytes()
    }

    fn value(&self, at: usize) -> &[u8] {
        let entry = self.entries.get(at);
        let start = entry.range(&self.bytes).end;
        self.bytes.slice(Entry::field(&self.bytes, start, (entry.0 >> 56) as u8))
    }

    fn read<V: DeserializeOwned>(&self, at: usize) -> V {
        postcard::from_bytes(self.value(at)).expect("only whole snapshots are opened")
    }

    fn place(&self, key: &str) -> usize {
        if key.is_empty() {
            return 0;
        }
        self.entries.partition_point(|entry| self.key(&entry) < key.as_bytes())
    }

    fn hinted(&self, key: &str, at: usize) -> Option<usize> {
        if at < self.entries.len() && self.key(&self.entries.get(at)) == key.as_bytes() {
            self.live(at).then_some(at)
        } else {
            self.at(key)
        }
    }

    fn at(&self, key: &str) -> Option<usize> {
        if self.after_last(key) {
            return None;
        }
        let at = self.place(key);
        (at < self.entries.len() && self.key(&self.entries.get(at)) == key.as_bytes() && self.live(at)).then_some(at)
    }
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

impl Map<()> {
    #[cfg(test)]
    pub fn from_keys(keys: impl Iterator<Item = CompactString>) -> Self {
        Self::build_set(keys.size_hint().0, |add| {
            for key in keys {
                add(format_args!("{key}"));
            }
        })
    }

    pub fn build_set(expected: usize, fill: impl FnOnce(&mut dyn FnMut(std::fmt::Arguments<'_>))) -> Self {
        use std::io::Write;
        let short_hint = expected.min(2 << 20);
        let expected = expected.min(1 << 20);
        let mut text = Vec::new();
        let mut short = Vec::<u32>::with_capacity(expected.min(128));
        let mut wide = Vec::new();
        fill(&mut |key| {
            if short.len() + wide.len() == 128 && expected > 128 {
                text.reserve(((short_hint - 128) * text.len().div_ceil(128).min(64)).min(64 << 20));
                if wide.is_empty() {
                    short.reserve_exact(short_hint - 128);
                } else {
                    wide.reserve_exact(expected - 128);
                }
            }
            let start = text.len();
            text.write_fmt(key).expect("keys are text");
            let entry = Entry::key(&mut text, start, 0);
            if wide.is_empty() && entry.fits() {
                short.push(entry.short());
            } else {
                if wide.is_empty() {
                    wide.extend(std::mem::take(&mut short).into_iter().map(Entry::expand));
                }
                wide.push(entry);
            }
        });
        fn trim<T>(items: &mut Vec<T>) {
            if items.capacity() - items.len() > items.capacity() / 4 {
                items.shrink_to_fit();
            }
        }
        fn sorted<T: Copy>(mut rows: Vec<T>, key: impl Fn(T) -> std::ops::Range<usize>, text: &[u8]) -> Vec<T> {
            rows.sort_unstable_by(|a, b| text[key(*a)].cmp(&text[key(*b)]));
            rows.dedup_by(|a, b| text[key(*a)] == text[key(*b)]);
            trim(&mut rows);
            rows
        }
        trim(&mut text);
        let bytes: Array<u8> = text.into();
        let text = bytes.slice(0..bytes.len());
        let entries = if wide.is_empty() {
            Entries::Short(
                sorted(
                    short,
                    |word| {
                        let start = (word as usize) & (Entry::SHORT_OFFSET as usize);
                        start..start + (word >> 26) as usize
                    },
                    text,
                )
                .into(),
            )
        } else {
            sorted(wide, |e| e.range(&bytes), text).into()
        };
        Self {
            positions: Default::default(),
            saved: Snapshot { bytes, entries, removed: BTreeMap::new() },
            new: BTreeMap::new(),
        }
    }
}

#[derive(PartialEq)]
enum Pack {
    Append,
    Interleave,
    Compact,
}

impl<V: Serialize + DeserializeOwned + Clone> Map<V> {
    pub fn is_empty(&self) -> bool {
        self.merged("").next().is_none()
    }

    pub fn parts(&mut self) -> [&mut dyn Part; 2] {
        let half = self.saved.entries.len().div_ceil(2);
        if half != 0
            && self.saved.removed.len() >= half.div_ceil(64)
            && self.saved.removed.values().map(|bits| bits.count_ones() as usize).sum::<usize>() >= half
        {
            self.retain_keys(|_| true);
        } else if !self.saved.removed.is_empty() && self.new.is_empty() {
            self.retain_rows(|_| true, self.saved.entries.len(), self.saved.bytes.len());
        } else if !self.new.is_empty() {
            let append = self.new.first_key_value().is_some_and(|(first, _)| self.saved.after_last(first));
            if !self.saved.removed.is_empty() || !self.pack(if append { Pack::Append } else { Pack::Interleave }) {
                self.pack(Pack::Compact);
            }
            self.saved.removed.clear();
            self.new.clear();
        }
        [&mut self.saved.bytes, &mut self.saved.entries]
    }

    pub fn retain_keys(&mut self, keep: impl FnMut(&[u8]) -> bool) {
        self.retain_rows(keep, 0, 0);
    }

    fn retain_rows(&mut self, mut keep: impl FnMut(&[u8]) -> bool, rows: usize, size: usize) {
        let mut bytes = Vec::with_capacity(size);
        let mut entries = Vec::with_capacity(rows);
        if self.new.is_empty() {
            let mut run = 0..0;
            let mut visit = |entry: Entry| {
                if keep(self.saved.key(&entry)) {
                    let record = self.record(entry);
                    if run.end != record.start {
                        self.saved.bytes.copy_range(run.clone(), &mut bytes);
                        run.start = record.start;
                    }
                    entries.push(entry.at(bytes.len() + (record.start - run.start)));
                    run.end = record.end;
                }
            };
            if self.saved.removed.is_empty() {
                match &self.saved.entries {
                    Entries::Wide(a) => a.iter().copied().for_each(visit),
                    Entries::Short(a) => a.iter().map(|&v| Entry::expand(v)).for_each(visit),
                    Entries::Sparse(a, long) => a.iter().map(|&v| Entry::sparse_at(v, long)).for_each(visit),
                }
            } else {
                let mut visit = |i| visit(self.saved.entries.get(i));
                let mut start = 0;
                let count = self.saved.entries.len();
                for (&word, &removed) in &self.saved.removed {
                    let base = word * 64;
                    (start..base).for_each(&mut visit);
                    start = (base + 64).min(count);
                    let mut live = !removed & (u64::MAX >> (base + 64 - start));
                    while live != 0 {
                        visit(base + live.trailing_zeros() as usize);
                        live &= live - 1;
                    }
                }
                (start..count).for_each(visit);
            }
            self.saved.bytes.copy_range(run, &mut bytes);
        } else {
            for (key, row) in self.merged("") {
                if keep(key) {
                    entries.push(match row {
                        Ok(at) => self.copy_record(self.saved.entries.get(at), &mut bytes),
                        Err(value) => Self::write_record(key, value, &mut bytes, 0),
                    });
                }
            }
        }
        bytes.shrink_to_fit();
        entries.shrink_to_fit();
        self.saved.entries = entries.into();
        self.saved.bytes = bytes.into();
        self.saved.removed.clear();
        self.new.clear();
    }

    fn write_record(key: &[u8], value: &V, bytes: &mut Vec<u8>, base: usize) -> Entry {
        let start = bytes.len();
        bytes.extend_from_slice(key);
        let mut entry = Entry::key(bytes, start, base);
        let value_start = bytes.len();
        *bytes = postcard::to_extend(value, std::mem::take(bytes)).expect("values are plain data");
        entry.0 |= Entry::length(bytes, value_start) << 56;
        entry
    }

    fn record(&self, entry: Entry) -> std::ops::Range<usize> {
        let start = (entry.0 & Entry::OFFSET) as usize;
        let end = Entry::field(&self.saved.bytes, entry.range(&self.saved.bytes).end, (entry.0 >> 56) as u8).end;
        start..end
    }

    fn copy_record(&self, entry: Entry, bytes: &mut Vec<u8>) -> Entry {
        let moved = entry.at(bytes.len());
        bytes.extend_from_slice(self.saved.bytes.slice(self.record(entry)));
        moved
    }

    fn before(&self, mut lo: usize, key: &[u8]) -> usize {
        let mut step = 1;
        let mut hi = self.saved.entries.len();
        while lo < hi {
            let at = (lo + step).min(hi) - 1;
            if self.saved.key(&self.saved.entries.get(at)) >= key {
                hi = at;
                break;
            }
            lo = at + 1;
            step *= 2;
        }
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.saved.key(&self.saved.entries.get(mid)) < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn pack(&mut self, mode: Pack) -> bool {
        let ordered = mode == Pack::Append;
        let reuse = mode != Pack::Compact;
        let base = if reuse { self.saved.bytes.len() } else { 0 };
        let mut bytes = Vec::with_capacity(self.saved.bytes.len() - base);
        let mut entries = Vec::with_capacity(self.new.len() + if ordered { 0 } else { self.saved.entries.len() });
        let mut old = if ordered { self.saved.entries.len() } else { 0 };
        let copy = |range: std::ops::Range<usize>, entries: &mut Vec<Entry>, bytes: &mut Vec<u8>| {
            if reuse {
                self.saved.entries.copy_range(range, entries);
            } else {
                entries.extend(
                    range.filter(|&i| self.saved.live(i)).map(|i| self.copy_record(self.saved.entries.get(i), bytes)),
                );
            }
        };
        for (key, value) in &self.new {
            let key = key.as_bytes();
            if old < self.saved.entries.len() {
                let at = self.before(old, key);
                let replace = at < self.saved.entries.len() && self.saved.key(&self.saved.entries.get(at)) == key;
                if replace && reuse {
                    return false;
                }
                copy(old..at, &mut entries, &mut bytes);
                old = at + usize::from(replace);
            }
            let Some(value) = value else { continue };
            entries.push(Self::write_record(key, value, &mut bytes, base));
        }
        copy(old..self.saved.entries.len(), &mut entries, &mut bytes);
        if reuse {
            self.saved.bytes.append_batch(bytes);
        } else {
            self.saved.bytes = bytes.into();
        }
        if ordered {
            self.saved.entries.append_batch(entries);
        } else {
            self.saved.entries = entries.into();
        }
        true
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

#[cfg(test)]
#[test]
fn keys_are_in_the_order_of_their_texts() {
    let mut texts =
        ["", "a", "a\0", "b", "é", "0123456789abcdef", "0123456789abcdeg", "0123456789abcdef0", "0123456789abcde"];
    let mut map = Map::default();
    texts.iter().for_each(|text| map.insert((*text).into(), ()));
    texts.sort();
    for _ in ["new", "old"] {
        assert!(map.from("").map(|(key, ())| key).eq(texts));
        assert!(texts.iter().all(|text| map.has(text)) && !map.has("0123456789abcdef1"));
        map.parts();
    }
}

#[cfg(test)]
#[test]
fn cancelled_edits_only_need_a_marker_for_snapshot_keys() {
    let mut map = Map::<u64>::default();
    for n in 0..2000 {
        let id = format!("job{n}");
        map.update(id.as_str().into(), |v| assert!(v.take().is_none()));
        map.insert(id.as_str().into(), n);
        map.update(id.as_str().into(), |v| assert_eq!(v.take(), Some(n)));
        map.remove(&id);
    }
    assert!(map.new.is_empty());
    map.insert("old".into(), 12);
    map.parts();
    map.update("absent".into(), |v| assert!(v.is_none()));
    assert!(map.new.is_empty());
    for n in 0..2000 {
        let id = format!("new-{n:0500}");
        map.insert(id.as_str().into(), n);
        if n % 2 == 0 {
            map.remove(&id);
        } else {
            map.update(id.as_str().into(), |v| assert_eq!(v.take(), Some(n)));
        }
    }
    assert!(map.new.is_empty());
    assert_eq!(map.get("old"), Some(12));
    map.insert("old".into(), 13);
    map.update("old".into(), |v| assert_eq!(v.take(), Some(13)));
    assert!(map.is_empty());
    assert_eq!(map.get("old"), None);
    map.parts();
    assert!(map.is_empty());
}

#[cfg(test)]
#[test]
fn packed_keys_survive_reopen_and_new_edits() {
    let keys = ["z", "한글", "a\0", "ab", "", "a", "a", "한글", "abcdefghijklmnopqrstuvwxyz", "aa"];
    let mut map = Map::from_keys(keys.into_iter().map(Into::into));
    let mut expected = std::collections::BTreeSet::from(keys);
    let path = std::env::temp_dir().join(format!("packed-map-{}", std::process::id()));
    for from in ["", "a", "aa", "zz", "한글"] {
        assert!(map.from(from).map(|(key, ())| key).eq(expected.range(from..).copied()));
    }
    for remove in ["a", "한글", "new"] {
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(map.from("").map(|(key, ())| key).eq(expected.iter().copied()));
        map.insert("new".into(), ());
        expected.insert("new");
        map.remove(remove);
        expected.remove(remove);
        assert!(map.from("").map(|(key, ())| key).eq(expected.iter().copied()));
    }
}

#[cfg(test)]
#[test]
fn packed_values_keep_their_boundaries_across_edits() {
    let mut map = Map::<String>::default();
    let mut expected = BTreeMap::new();
    for round in 0..3 {
        for (i, len) in [0, 1, 127, 128, 4095, 4096, 16383, 16384].into_iter().enumerate() {
            let key = format!("long-shared-prefix-한글-{i}");
            if round == 1 && i % 2 == 0 {
                map.remove(&key);
                expected.remove(&key);
            } else if round == 0 || i % 3 == 0 {
                let value = "x".repeat(len + round);
                map.insert(key.as_str().into(), value.clone());
                expected.insert(key, value);
            }
        }
        map.parts();
        assert!(map.from("").eq(expected.iter().map(|(k, v)| (k.as_str(), v.clone()))));
        for (at, (key, value)) in expected.iter().enumerate() {
            assert_eq!(map.get(key), Some(value.clone()));
            assert_eq!(map.saved.value(at), postcard::to_stdvec(value).unwrap());
        }
    }
}

#[cfg(test)]
#[test]
fn capped_prefix_counts_match_the_live_keys_across_snapshots() {
    let mut map = Map::<u64>::default();
    let mut expected = BTreeMap::new();
    let verify = |map: &Map<u64>, expected: &BTreeMap<String, u64>| {
        for prefix in ["", "a", "a\0", "p", "proof ", "proof 01", "proof 127", "proof 128", "q", "한", "한글", "힣"]
        {
            let n = expected.keys().filter(|k| k.starts_with(prefix)).count();
            for cap in [0, 1, 2, 15, 16, 127, 128, 129, 255, 256, 257, usize::MAX] {
                assert_eq!(map.prefix_len(prefix, cap), n.min(cap), "{prefix:?} up to {cap}");
            }
        }
    };
    verify(&map, &expected);
    for key in
        (0..257).map(|i| format!("proof {i:03}")).chain(["a", "a\0", "한글", "한강", "proof", "q"].map(String::from))
    {
        map.insert(key.as_str().into(), 1);
        expected.insert(key, 1);
    }
    verify(&map, &expected);
    map.parts();
    verify(&map, &expected);
    for key in ["a", "missing", "proof 000", "proof 128", "proof 256", "한글"] {
        map.remove(key);
        expected.remove(key);
        verify(&map, &expected);
    }
    for key in ["proof 128", "proof 129", "proof 257", "한글"] {
        map.insert(key.into(), 2);
        expected.insert(key.into(), 2);
        verify(&map, &expected);
    }
    map.parts();
    verify(&map, &expected);
}

#[cfg(test)]
#[test]
fn sparse_edits_and_merge_agree_at_the_probe_and_result_limits() {
    let mut map = Map::from_keys((0..1024).map(|i| format!("proof {i:04}").into()));
    let verify = |map: &Map<()>| {
        let n = map.from("proof ").take_while(|(key, _)| key.starts_with("proof ")).count();
        for cap in [0, 1, 63, 64, 65, 128, 959, 960, 961, 1023, 1024, 1025, usize::MAX] {
            assert_eq!(map.prefix_len("proof ", cap), n.min(cap), "count {n} cap {cap}");
        }
    };
    for i in 0..65 {
        map.remove(&format!("proof {i:04}"));
        verify(&map);
    }
    map.parts();
    map.remove("proof missing");
    map.insert("proof 1000".into(), ());
    map.remove("proof 1001");
    map.insert("proof 1001".into(), ());
    map.insert("proof 9999".into(), ());
    map.insert("proof 9998".into(), ());
    map.remove("proof 9998");
    verify(&map);
    for i in 0..200 {
        map.insert(format!("other {i}").into(), ());
    }
    verify(&map);
    map.parts();
    verify(&map);
}

#[cfg(test)]
#[test]
fn formatted_sets_keep_byte_boundaries_when_the_estimate_is_wrong() {
    for expected in [0, 128, 129, 4096] {
        let mut keys = std::collections::BTreeSet::new();
        let mut map = Map::build_set(expected, |add| {
            for i in 0..300 {
                let prefix = if i < 128 { "긴이름".repeat(20) } else { String::new() };
                add(format_args!("{prefix} {i:03}한글"));
                keys.insert(format!("{prefix} {i:03}한글"));
                add(format_args!(""));
            }
        });
        keys.insert(String::new());
        map.remove("");
        keys.remove("");
        map.parts();
        assert!(map.from("").map(|(key, ())| key).eq(keys.iter()));
    }
    assert!(Map::build_set(usize::MAX, |_| {}).is_empty());
}

#[cfg(test)]
#[test]
fn packed_offsets_preserve_sentinel_keys_and_adjacent_values() {
    assert_eq!(size_of::<Entry>(), 8);
    let mut map = Map::<Vec<u8>>::default();
    let mut expected = BTreeMap::new();
    for (i, length) in [0, 1, Entry::LONG - 1, Entry::LONG, Entry::LONG + 1, 65536].into_iter().enumerate() {
        let key = "a".repeat(length);
        let value = vec![i as u8; i * 12345];
        map.insert(key.as_str().into(), value.clone());
        expected.insert(key, value);
    }
    let path = std::env::temp_dir().join(format!("packed-entry-{}", std::process::id()));
    for i in 0..2 {
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(map.from("").eq(expected.iter().map(|(k, v)| (k.as_str(), v.clone()))));
        for (k, v) in &expected {
            assert_eq!(map.get(k).as_ref(), Some(v));
        }
        if i == 0 {
            let removed = "a".repeat(Entry::LONG);
            map.remove(&removed);
            expected.remove(&removed);
            map.insert("가".into(), vec![1]);
            expected.insert("가".to_string(), vec![1]);
        }
    }
}

#[cfg(test)]
#[test]
fn packed_sets_sort_scrambled_duplicates_and_long_text_without_values() {
    let mut keys: Vec<String> = (0..6000).rev().map(|i| format!("가{} {i:04}", i % 9)).collect();
    keys.extend(["한".repeat(12000), "a".repeat(Entry::LONG), "가".into(), "".into(), "a\0".into(), "가".into()]);
    let mut map = Map::from_keys(keys.iter().map(|s| s.as_str().into()));
    keys.sort();
    keys.dedup();
    for pass in 0..2 {
        assert!(map.from("").map(|(k, ())| k).eq(keys.iter()));
        if pass == 0 {
            map.remove("");
            keys.remove(0);
            map.parts();
        }
    }
}

#[cfg(test)]
#[test]
fn ordered_batches_cross_the_mapping_then_merge_edits_and_deletions() {
    let mut map = Map::<String>::default();
    let path = std::env::temp_dir().join(format!("map-batches-{}", std::process::id()));
    let mut expected = BTreeMap::new();
    let long = "가".repeat(12000);
    for (batch, keys) in
        [vec!["", "a", "ab"], vec!["ac", "b", "z"], vec![long.as_str(), "한글"], vec!["ab", "한글", "힣"]]
            .into_iter()
            .enumerate()
    {
        for key in keys {
            let value = format!("{batch}-{key}");
            expected.insert(key, value.clone());
            map.insert(key.into(), value);
        }
        if batch == 1 {
            map.remove("zz");
        }
        if batch == 3 {
            map.remove("a");
            expected.remove("a");
        }
        map.parts();
        if batch == 0 || batch == 3 {
            crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
            map = Map::default();
            crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
            std::fs::remove_file(&path).unwrap();
        }
        assert!(map.from("").eq(expected.iter().map(|(&k, v)| (k, v.clone()))));
        for (&key, value) in &expected {
            assert_eq!(map.get(key).as_ref(), Some(value));
            assert!(map.has(key));
        }
        assert_eq!(map.prefix_len("a", 10), expected.keys().filter(|k| k.starts_with('a')).count());
    }
}

#[cfg(test)]
#[test]
fn interleaved_records_keep_their_values_until_edits_reclaim_them() {
    let mut map = Map::<Vec<u8>>::default();
    let mut expected = BTreeMap::new();
    let path = std::env::temp_dir().join(format!("interleaved-{}", std::process::id()));
    for batch in [2usize, 0, 1] {
        for i in 0..120 {
            let k = format!("{:04}-{}", i * 3 + batch, "x".repeat(249 + i % 3));
            let v = vec![batch as u8; 252 + i % 3];
            map.insert(k.as_str().into(), v.clone());
            expected.insert(k, v);
        }
        let prior = map.saved.bytes.slice(0..map.saved.bytes.len()).to_vec();
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(map.saved.bytes.slice(0..prior.len()), prior);
        assert!(map.from("").eq(expected.iter().map(|(k, v)| (k.as_str(), v.clone()))));
    }
    let initial = map.saved.bytes.len();
    let last = expected.last_key_value().unwrap().0.clone();
    map.insert(last.as_str().into(), vec![42]);
    expected.insert(last, vec![42]);
    map.parts();
    assert!(map.saved.bytes.len() < initial);
    map.remove(expected.first_key_value().unwrap().0);
    expected.pop_first();
    map.parts();
    assert!(map.from("").eq(expected.iter().map(|(k, v)| (k.as_str(), v.clone()))));
}

#[cfg(test)]
#[test]
fn mixed_width_keys_keep_prefix_order_through_repeated_merges() {
    let mut map = Map::default();
    let mut expected = BTreeMap::new();
    for batch in 0..5 {
        for prefix in ["", "a", "a\0", "가", "가나", "가😀", "é", "e\u{301}"] {
            for n in (batch..200).step_by(5) {
                let key = format!("{prefix}{n:03}");
                map.insert(key.as_str().into(), n);
                expected.insert(key, n);
            }
        }
        map.remove("가나000");
        expected.remove("가나000");
        for pass in 0..2 {
            if pass == 1 {
                map.parts();
            }
            for from in ["", "a\0", "가", "가나", "가😀", "한", "e"] {
                let want = expected.iter().filter(|(k, _)| k.as_str() >= from).map(|(k, v)| (k.as_str(), *v));
                assert!(map.from(from).eq(want));
                let count = expected.keys().filter(|k| k.starts_with(from)).count();
                for limit in [1, 100, usize::MAX] {
                    assert_eq!(map.prefix_len(from, limit), count.min(limit));
                }
            }
        }
    }
}

#[test]
fn keeping_keys_copies_whole_mapped_and_appended_records() {
    let long = "한".repeat(85);
    let mut map = Map::<String>::default();
    for key in ["", "a", "b", &long] {
        map.insert(key.into(), key.repeat(512));
    }
    let path = std::env::temp_dir().join(format!("retain-{}", std::process::id()));
    let reopen = |map: &mut Map<String>| {
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        *map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
    };
    reopen(&mut map);
    map.insert("aa".into(), "z".repeat(254));
    map.insert("힣".into(), "v".repeat(255));
    map.retain_keys(|key| key != b"a");
    reopen(&mut map);
    assert_eq!(map.get(&long), Some(long.repeat(512)));
    assert_eq!(map.get(""), Some(String::new()));
    assert_eq!(map.get("a"), None);
    assert_eq!(map.get("aa"), Some("z".repeat(254)));
    assert_eq!(map.get("힣"), Some("v".repeat(255)));
    map.remove("b");
    map.insert("aa".into(), "new".into());
    map.retain_keys(|key| key.starts_with(b"a"));
    assert_eq!(map.from("").collect::<Vec<_>>(), [("aa", "new".to_string())]);
    map.retain_keys(|_| false);
    assert!(map.is_empty() && map.saved.bytes.is_empty());
}

#[test]
fn shared_prefix_uses_live_endpoints_and_whole_characters() {
    let mut map = Map::default();
    assert_eq!(map.common_prefix(), "");
    map.insert("주문가".into(), 7);
    assert_eq!(map.common_prefix(), "주문가");
    map.insert("주문각".into(), 4);
    assert_eq!(map.common_prefix(), "주문");
    map.parts();
    assert_eq!(map.common_prefix(), "주문");
    map.insert("a".into(), 1);
    assert_eq!(map.common_prefix(), "");
    map.remove("a");
    map.remove("주문각");
    assert_eq!(map.common_prefix(), "주문가");
    map.remove("주문가");
    assert_eq!(map.common_prefix(), "");
}

#[test]
fn key_samples_skip_tombstones_and_include_unpacked_inserts() {
    let mut map = Map::default();
    assert!(map.sample_keys(1).is_empty());
    for key in ["a", "b", "c", "d", "e", "f", "가", "나"] {
        map.insert(key.into(), ());
    }
    for _ in 0..2 {
        assert!(map.sample_keys(0).is_empty());
        assert_eq!(map.sample_keys(4), ["a", "c", "e", "가"]);
        assert_eq!(map.sample_keys(1), ["a"]);
        map.parts();
    }
    map.remove("a");
    map.remove("나");
    map.insert("aa".into(), ());
    map.insert("e".into(), ());
    assert_eq!(map.sample_keys(usize::MAX), ["aa", "b", "c", "d", "e", "f", "가"]);
    for limit in 1..16 {
        let keys = map.sample_keys(limit);
        assert!(keys.len() <= limit && keys.windows(2).all(|win| win[0] < win[1]));
        assert!(keys.iter().all(|k| map.has(k)));
    }
}

#[test]
fn sparse_runs_cross_mapped_and_appended_entries_before_compaction() {
    let mut map = Map::<Vec<u8>>::default();
    let mut expected = BTreeMap::new();
    let path = std::env::temp_dir().join(format!("map-runs-{}", std::process::id()));
    let reopen = |map: &mut Map<Vec<u8>>| {
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        *map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
    };
    let key = |i: usize| format!("{i:05}{}", "가".repeat(if i.is_multiple_of(31) { 84 } else { 0 }));
    for (round, range) in [(0, 0..4096), (1, 4096..8192), (2, 8192..8256)] {
        for i in range.step_by(2) {
            let value = vec![i as u8; if i % 11 == 0 { 255 } else { i % 23 }];
            map.insert(key(i).into(), value.clone());
            expected.insert(key(i), value);
        }
        if round == 0 {
            reopen(&mut map);
        } else {
            map.parts();
        }
    }
    for round in 0..8 {
        for i in [1, 3, 31, 63, 127, 1023, 2047, 8191, 8255] {
            let k = key(i + round);
            if round % 3 == 1 {
                map.remove(&k);
                expected.remove(&k);
            } else {
                let v = vec![round as u8; 254 + round];
                map.insert(k.as_str().into(), v.clone());
                expected.insert(k, v);
            }
        }
        map.remove("00001x");
        if round % 2 == 1 {
            reopen(&mut map);
        } else {
            map.parts();
        }
        assert!(map.from("").eq(expected.iter().map(|(k, v)| (k.as_str(), v.clone()))));
        for i in [0, 1, 63, 4095, 4096, 4097, 8192, 8256, 9999] {
            assert_eq!(map.get(&key(i)).as_ref(), expected.get(&key(i)));
        }
    }
}

#[test]
fn pending_edits_see_each_previous_value_once() {
    let mut map = Map::<u64>::default();
    map.insert("a".into(), 1);
    map.insert("c".into(), 3);
    map.parts();
    for (key, prior, next) in [
        ("a", Some(1), None),
        ("a", None, Some(4)),
        ("b", None, Some(5)),
        ("b", Some(5), None),
        ("a", Some(4), Some(6)),
    ] {
        let mut calls = 0;
        map.update(key.into(), |value| {
            calls += 1;
            assert_eq!(*value, prior);
            *value = next;
        });
        assert_eq!(calls, 1);
        assert_eq!(map.get(key), next);
    }
    assert_eq!(map.new.len(), 1);
    map.remove("a");
    map.remove("a");
    map.remove("c");
    map.update("c".into(), |value| assert_eq!(value.replace(7), None));
    for _ in 0..2 {
        assert_eq!(map.from("").collect::<Vec<_>>(), [("c", 7)]);
        map.parts();
    }
}

#[test]
fn borrowed_deletions_keep_only_snapshot_markers() {
    let id = "訂單".repeat(100);
    let mut map = Map::default();
    map.insert(id.as_str().into(), 1u64);
    map.parts();
    for n in 0..1024 {
        let other = format!("{id}{n}");
        map.remove(&other);
        map.insert(other.as_str().into(), n);
        map.remove(&other);
    }
    assert!(map.new.is_empty());
    map.remove(&id);
    map.remove(&id);
    assert_eq!(map.get(&id), None);
    map.insert(id.as_str().into(), 2);
    map.remove_owned(id.as_str().into());
    assert_eq!(map.get(&id), None);
    map.parts();
    assert!(map.is_empty());
}

#[test]
fn removed_words_clip_prefixes_and_never_revive_saved_values() {
    let mut map = Map::default();
    let mut expected = BTreeMap::new();
    for i in 0..260 {
        let group = match i {
            0..63 => 'a',
            63..129 => 'b',
            129..192 => 'c',
            _ => 'd',
        };
        let key = format!("{group}{i:03}");
        map.insert(key.as_str().into(), i);
        expected.insert(key, i);
    }
    map.parts();
    let keys: Vec<_> = expected.keys().cloned().collect();
    for i in [0, 62, 63, 64, 65, 126, 127, 128, 129, 190, 191, 192, 255, 259] {
        let k = &keys[i];
        if i % 2 == 0 {
            map.remove(k);
        } else {
            map.update(k.as_str().into(), |v| {
                assert_eq!(v.take(), Some(i));
            });
        }
        expected.remove(k);
        map.remove(k);
        assert!(!map.has(k));
    }
    assert!(map.new.is_empty());
    assert_eq!(map.saved.removed.len(), 5);
    for i in [63, 128, 191] {
        let k = &keys[i];
        map.update(k.as_str().into(), |v| assert_eq!(v.replace(i + 300), None));
        expected.insert(k.clone(), i + 300);
    }
    for _ in 0..2 {
        for prefix in ["", "a", "b", "b0", "b1", "c", "d", "d259", "e"] {
            let count = expected.keys().filter(|k| k.starts_with(prefix)).count();
            for limit in [0, 1, 2, 31, 62, 63, 64, 65, usize::MAX] {
                assert_eq!(map.prefix_len(prefix, limit), count.min(limit));
            }
        }
        assert!(map.from("").eq(expected.iter().map(|(k, v)| (k.as_str(), *v))));
        map.parts();
        assert!(map.saved.removed.is_empty());
    }
    for k in expected.keys() {
        map.remove(k);
    }
    assert!(map.is_empty());
    assert!(map.sample_keys(4).is_empty());
    assert_eq!(map.common_prefix(), "");
    map.parts();
    assert!(map.is_empty() && map.saved.bytes.is_empty());
}

#[test]
fn views_borrow_from_the_latest_live_value() {
    let mut map = Map::default();
    let read = |map: &Map<String>| map.view("id", String::as_str).unwrap().map(str::to_owned);
    assert_eq!(read(&map), None);
    map.insert("id".into(), "원본".repeat(64));
    assert_eq!(read(&map), map.get("id"));
    map.parts();
    let saved = map.view("id", String::as_str).unwrap().unwrap();
    assert!(map.saved.value(0).as_ptr_range().contains(&saved.as_ptr()));
    assert_eq!(read(&map), map.get("id"));
    assert!(map.view("id", |_| ()).is_err());
    map.insert("id".into(), "수정".repeat(64));
    assert_eq!(read(&map), map.get("id"));
    map.remove("id");
    assert_eq!(read(&map), None);
    map.parts();
    assert_eq!(read(&map), None);
}

#[test]
fn nearby_views_follow_live_keys_in_any_order() {
    let mut map = Map::default();
    for i in 0..260 {
        map.insert(format!("주문{i:03}").into(), format!("old-{i}"));
    }
    map.parts();
    for i in [0, 63, 64, 128, 258] {
        map.remove(&format!("주문{i:03}"));
    }
    for i in [1, 65, 128, 129, 260] {
        map.insert(format!("주문{i:03}").into(), format!("new-{i}"));
    }
    for _ in 0..2 {
        {
            let mut read = map.views(String::as_str);
            let held = read("주문002").unwrap().unwrap();
            for i in (0..262).chain((0..262).rev()).chain((0..524).map(|i| i * 79 % 262)) {
                let key = format!("주문{i:03}");
                assert_eq!(read(&key).unwrap(), map.get(&key).as_deref());
            }
            assert_eq!(held, "old-2");
        }
        let values = map.value_views(String::as_str).collect::<Result<Vec<_>, _>>().unwrap();
        assert!(values.len() <= map.scan_bound());
        assert!(map.entry_views(String::as_str).map(|(k, v)| (k, v.unwrap().to_owned())).eq(map.from("")));
        assert!(values.into_iter().eq(map.from("").map(|(_, v)| v)));
        assert!(map.value_views(|_| ()).any(|v| v.is_err()));
        map.parts();
    }
}

#[cfg(test)]
#[test]
fn interleaved_sets_match_sorted_full_keys_across_prefix_and_length_boundaries() {
    let mut keys = Vec::new();
    for i in (0..2048).map(|i| (i * 997) % 2048) {
        for prefix in ["", "\0", "\0\0", "a", "a\0", "a ", "of ", "가", "각", "🧭", "🧮"] {
            keys.push(format!("{prefix}{i:04}"));
            keys.push(prefix.to_owned());
        }
    }
    for b in 0u8..=127 {
        for second in ['\0', ' ', '!', '~', '각'] {
            keys.push(format!("{}{second}", char::from(b)));
        }
    }
    for len in [254, 255, 256, 1024] {
        keys.push("x".repeat(len));
    }
    let mut map = Map::build_set(1, |add| {
        for k in &keys {
            add(format_args!("{k}"));
        }
    });
    let mut expected = keys.into_iter().collect::<std::collections::BTreeSet<_>>();
    let verify = |map: &Map<()>, want: &std::collections::BTreeSet<String>| {
        assert!(map.from("").map(|(k, ())| k).eq(want.iter()));
        for prefix in ["", "\0", "a", "a\0", "가", "🧮", "x"] {
            assert_eq!(map.prefix_len(prefix, usize::MAX), want.iter().filter(|key| key.starts_with(prefix)).count());
        }
    };
    verify(&map, &expected);
    for k in ["", "a\0", "각", "🧭0001"] {
        map.remove(k);
        expected.remove(k);
    }
    for k in ["a\0z", "new", "한글"] {
        map.insert(k.into(), ());
        expected.insert(k.to_owned());
    }
    verify(&map, &expected);
    map.parts();
    verify(&map, &expected);
}

#[cfg(test)]
#[test]
fn short_offsets_reopen_merge_and_widen_without_losing_a_key() {
    let edge = Entry(Entry::SHORT_OFFSET | (63 << 48));
    assert_eq!(Entry::expand(edge.short()).0, edge.0);
    assert!(!Entry(1 << 26).fits());
    assert!(!Entry(64 << 48).fits());
    assert!(!Entry(1 << 56).fits());
    let path = std::env::temp_dir().join(format!("lines-small-{}", std::process::id()));
    let mut set = Map::from_keys((0..4096).map(|i| format!("p{i:05}").into()));
    let mut expected = (0..4096).map(|i| format!("p{i:05}")).collect::<std::collections::BTreeSet<_>>();
    for round in 0..6 {
        let parts = set.parts();
        let n = expected.len() as u64;
        assert_eq!(parts[1].minimum_bytes(), if round == 4 { 4 * n + 21 } else { 4 * n + 1 });
        crate::array::save(&mut set.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        set = Map::default();
        crate::array::open(&mut set.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(set.from("").map(|(key, ())| key).eq(expected.iter()));
        assert_eq!(set.prefix_len("p", usize::MAX), expected.iter().filter(|k| k.starts_with('p')).count());
        let key = match round {
            0 => "x".repeat(63),
            1 => "p00001a".into(),
            2 => {
                set.remove("p00100");
                expected.remove("p00100");
                "y".into()
            }
            3 => "z".repeat(64),
            4 => {
                set.retain_keys(|k| k.len() < 64);
                expected.retain(|k| k.len() < 64);
                "b".into()
            }
            _ => break,
        };
        set.insert(key.as_str().into(), ());
        expected.insert(key);
    }
}

#[test]
fn bulk_removals_release_capacity_and_merge_pending_replacements_once() {
    for explicit_filter in [false, true] {
        let mut map = Map::<String>::default();
        for i in 0..8192 {
            map.insert(format!("row{i:04}").into(), "x".repeat(256));
        }
        map.parts();
        for i in 0..8190 {
            map.remove(&format!("row{i:04}"));
        }
        map.insert("row0000".into(), "back".into());
        map.insert("row8190".into(), "변경".into());
        map.insert("row8192".into(), "new".into());
        if explicit_filter {
            let mut seen = Vec::new();
            map.retain_keys(|k| {
                seen.push(k.to_vec());
                k != b"row8192"
            });
            assert_eq!(seen, [b"row0000", b"row8190", b"row8191", b"row8192"]);
        }
        let used: usize = map.parts().iter().map(|p| p.pending_bytes()).sum();
        assert!(used < 512, "still holding {used} bytes");
        assert_eq!(map.get("row0000").as_deref(), Some("back"));
        assert_eq!(map.get("row8190").as_deref(), Some("변경"));
        assert_eq!(map.get("row8191"), Some("x".repeat(256)));
        assert_eq!(map.has("row8192"), !explicit_filter);
        assert_eq!(map.prefix_len("row", usize::MAX), if explicit_filter { 3 } else { 4 });
        map.retain_keys(|_| false);
        assert_eq!(map.parts().iter().map(|p| p.pending_bytes()).sum::<usize>(), 0);
    }
}

#[test]
fn retaining_keys_skips_removed_words_and_stops_at_partial_tails() {
    for n in [1, 63, 64, 65, 127, 128, 129, 319, 320, 321, 1025] {
        for step in [1, 2, 3, 64, 65] {
            let mut map = Map::<u64>::default();
            let ids: Vec<_> = (0..n).map(|i| format!("row{i:04}")).collect();
            for (i, k) in ids.iter().enumerate() {
                map.insert(k.as_str().into(), i as u64);
            }
            map.parts();
            let mut expected = Vec::new();
            for (i, k) in ids.iter().enumerate() {
                if i % step == 0 || (64..128).contains(&i) || i == n - 1 {
                    map.remove(k);
                } else {
                    expected.push((k.as_str(), i as u64));
                }
            }
            let mut seen = expected.iter();
            map.retain_keys(|k| {
                let (id, v) = seen.next().unwrap();
                assert_eq!(k, id.as_bytes());
                v % 5 != 0
            });
            assert!(seen.next().is_none());
            expected.retain(|(_, v)| v % 5 != 0);
            assert_eq!(map.from("").collect::<Vec<_>>(), expected);
        }
    }
}

#[test]
fn retaining_runs_crosses_the_mapping_and_rebases_out_of_order_records() {
    for interleave in [false, true] {
        let path = std::env::temp_dir().join(format!("retain-runs-{}", std::process::id()));
        let mut map = Map::<String>::default();
        let mut expected = BTreeMap::new();
        for i in [0, 2, 4, 6] {
            let key = format!("k{i}");
            let value = key.repeat(128);
            map.insert(key.as_str().into(), value.clone());
            expected.insert(key, value);
        }
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(path).unwrap();
        for i in if interleave { [1, 3, 5] } else { [7, 8, 9] } {
            let key = format!("k{i}");
            let value = key.repeat(127);
            map.insert(key.as_str().into(), value.clone());
            expected.insert(key, value);
        }
        map.parts();
        map.retain_keys(|key| key != b"k2");
        expected.remove("k2");
        assert_eq!(
            map.from("").map(|(k, v)| (k.to_owned(), v)).collect::<Vec<_>>(),
            expected.into_iter().collect::<Vec<_>>()
        );
    }
}

#[test]
fn formatted_sets_release_overestimated_text_and_deduplicated_offsets() {
    for width in [8, 80] {
        let mut set = Map::build_set(16384, |add| {
            for i in 0..1024 {
                add(format_args!("{i:0width$}"));
                add(format_args!("{i:0width$}"));
            }
        });
        let entries: &dyn Part = match &set.saved.entries {
            Entries::Short(words) => words,
            other => other,
        };
        for part in [entries, &set.saved.bytes] {
            assert_eq!(part.pending_bytes() as u64, part.minimum_bytes());
        }
        assert_eq!(set.prefix_len("", usize::MAX), 1024);
        set.insert("z".into(), ());
        set.parts();
        assert!(set.has("z"));
    }
}

#[test]
fn validation_reads_never_override_updates_removals_or_repacking() {
    let mut map = Map::default();
    for i in 0..130 {
        map.insert(format!("job{i:03}").into(), i);
    }
    map.parts();
    assert_eq!(map.get("job064"), Some(64));
    map.remove("job064");
    map.update("job064".into(), |v| assert!(v.is_none()));
    map.update("job064".into(), |v| *v = Some(164));
    map.update("job064".into(), |v| assert_eq!(v.take(), Some(164)));

    assert_eq!(map.get("job065"), Some(65));
    map.insert("job065".into(), 165);
    map.update("job065".into(), |v| assert_eq!(v.take(), Some(165)));
    assert_eq!(map.get("job065"), None);

    assert_eq!(map.get("job127"), Some(127));
    map.parts();
    map.update("job127".into(), |v| assert_eq!(v.take(), Some(127)));
    assert_eq!(map.get("job129"), Some(129));
    map.retain_keys(|id| id < b"job010".as_slice());
    map.update("job009".into(), |v| assert_eq!(v.take(), Some(9)));
    map.update("job129".into(), |v| assert!(v.is_none()));
    assert_eq!(map.prefix_len("", 130), 9);
}

#[test]
fn sparse_deletions_pack_mapped_and_interleaved_values_without_reviving_keys() {
    let mut map = Map::<String>::default();
    let path = std::env::temp_dir().join(format!("sparse-pack-{}", std::process::id()));
    let key = |i| format!("k{i:04}");
    for start in [0, 1] {
        for i in (start..2051).step_by(2) {
            map.insert(key(i).into(), key(i).repeat(1 + i % 65));
        }
        if start == 0 {
            crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
            map = Map::default();
            crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
            std::fs::remove_file(&path).unwrap();
        }
    }
    map.parts();
    let removed = [0, 63, 64, 65, 2049, 2050];
    for i in removed {
        map.remove(&key(i));
    }
    map.parts();
    for i in 0..2051 {
        assert_eq!(map.get(&key(i)), (!removed.contains(&i)).then(|| key(i).repeat(1 + i % 65)));
    }
}

#[test]
fn position_hints_survive_collisions_removals_and_repacking() {
    let mut map = Map::<usize>::default();
    let mut expected = BTreeMap::new();
    for prefix in ["", "a", "v", "가", "나"] {
        for i in 0..257 {
            let key = format!("{prefix}{i:03}");
            let value = expected.len();
            map.insert(key.as_str().into(), value);
            expected.insert(key, value);
        }
    }
    map.insert("".into(), 9000);
    expected.insert(String::new(), 9000);
    map.parts();
    let keys: Vec<_> = expected.keys().cloned().collect();
    for (round, step) in [1, 2, 127, 128, 257, 509].into_iter().enumerate() {
        for i in (0..keys.len()).step_by(step).rev() {
            let key = &keys[i];
            assert_eq!(map.get(key), expected.get(key).copied());
            if (i + round) % 5 == 0 {
                map.remove(key);
                map.remove(key);
                expected.remove(key);
            } else if (i + round) % 7 == 0 {
                map.insert(key.as_str().into(), i);
                expected.insert(key.clone(), i);
            }
        }
        map.parts();
        for key in &keys {
            assert_eq!(map.get(key), expected.get(key).copied());
        }
    }
}

#[test]
fn readers_can_share_position_hints_without_sharing_results() {
    let mut map = Map::<u32>::default();
    for i in 0..512 {
        map.insert(format!("key{i:03}").into(), i);
    }
    map.parts();
    map.remove("key127");
    map.insert("key128".into(), 700);
    std::thread::scope(|scope| {
        for step in [1, 3, 127, 511] {
            let shared = &map;
            scope.spawn(move || {
                for n in 0..2048 {
                    let i = n * step % 512;
                    let value = match i {
                        127 => None,
                        128 => Some(700),
                        _ => Some(i),
                    };
                    assert_eq!(shared.get(&format!("key{i:03}")), value);
                }
            });
        }
    });
}

#[cfg(test)]
#[test]
#[ignore = "a measurement"]
fn table_cost() {
    for (name, every) in KINDS {
        let keys: Vec<String> = (0..KEYS).map(|i| long_every(i, every)).collect();
        let mut built = Map::default();
        let mut took = Vec::new();
        for _ in 0..21 {
            let started = std::time::Instant::now();
            built = Map::build_set(KEYS, |add| keys.iter().for_each(|key| add(format_args!("{key}"))));
            took.push(started.elapsed().as_nanos() as f64 / 1000.0);
        }
        let mut map = built;
        middle_and_high(&format!("table.{name}.build"), took, "us");
        println!("measured table.{name}.bytes {} bytes", map.parts()[1].minimum_bytes());
        let mut rows = Vec::new();
        map.saved.entries.copy_range(0..KEYS, &mut rows);
        let segmented = Segmented::new(&rows);
        println!("measured table.{name}.segment.bytes {} bytes", segmented.bytes());
        let wide = Entries::Wide(rows.into());
        let text = &map.saved;
        search_cost(&format!("table.{name}.search.now"), &keys, |at| text.key(&text.entries.get(at)));
        search_cost(&format!("table.{name}.search.wide"), &keys, |at| text.key(&wide.get(at)));
        search_cost(&format!("table.{name}.search.segment"), &keys, |at| text.key(&segmented.get(at)));
        let path = std::env::temp_dir().join(format!("table-cost-{}", std::process::id()));
        for (way, entries) in [("now", None), ("wide", Some(wide))] {
            if let Some(entries) = entries {
                map.saved.entries = entries;
            }
            crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
            println!("measured table.{name}.{way}.file_bytes {} bytes", path.metadata().unwrap().len());
            let mut took = Vec::new();
            for _ in 0..200 {
                let started = std::time::Instant::now();
                let mut again = Map::<()>::default();
                crate::array::open(&mut again.parts(), std::fs::File::open(&path).unwrap()).unwrap();
                assert!(again.has(&keys[KEYS / 2]));
                took.push(started.elapsed().as_nanos() as f64 / 1000.0);
            }
            middle_and_high(&format!("table.{name}.{way}.reopen"), took, "us");
            peak_of(&format!("table.{name}.{way}.reopen"), "open", KEYS, every, &path);
        }
        peak_of(&format!("table.{name}.build"), "build", KEYS, every, &path);
        std::fs::remove_file(path).unwrap();
    }
    peak_of("table.empty", "empty", 0, 0, std::path::Path::new("none"));
}

#[cfg(test)]
const KEYS: usize = 1 << 17;

#[cfg(test)]
const KINDS: [(&str, usize); 4] = [("none", 0), ("one", KEYS), ("percent", 100), ("all", 1)];

#[cfg(test)]
const TABLE_CHILD: &str = "LINES_TABLE_CHILD";

#[cfg(test)]
const EDGE_KEYS: usize = usize::MAX;

#[cfg(test)]
fn table_key(i: usize, every: usize) -> String {
    if every == EDGE_KEYS { format!("{i:07}{:x<55}", "") } else { long_every(i, every) }
}

#[cfg(test)]
fn long_every(i: usize, every: usize) -> String {
    let long = every != 0 && i % every == every / 2;
    format!("id-{i:07}{:x<1$}", "", if long { 290 } else { 0 })
}

#[cfg(test)]
fn middle_and_high(name: &str, mut took: Vec<f64>, unit: &str) {
    took.sort_by(f64::total_cmp);
    println!("measured {name}.median_{unit} {} {unit}", took[took.len() / 2]);
    println!("measured {name}.p95_{unit} {} {unit}", took[took.len() * 95 / 100]);
}

#[cfg(test)]
fn search_cost<'a>(name: &str, keys: &[String], key: impl Fn(usize) -> &'a [u8]) {
    const BATCH: usize = 64;
    let mut best = vec![f64::MAX; keys.len() / BATCH];
    for _ in 0..9 {
        for (batch, best) in best.iter_mut().enumerate() {
            let started = std::time::Instant::now();
            for i in batch * BATCH..(batch + 1) * BATCH {
                let wanted = std::hint::black_box(keys[i * 40_503 % keys.len()].as_bytes());
                let (mut low, mut high) = (0, keys.len());
                while low < high {
                    let middle = low + (high - low) / 2;
                    if key(middle) < wanted { low = middle + 1 } else { high = middle }
                }
                assert!(key(low) == wanted);
            }
            *best = best.min(started.elapsed().as_nanos() as f64 / BATCH as f64);
        }
    }
    middle_and_high(name, best, "ns");
}

#[cfg(test)]
struct Segmented {
    blocks: Vec<(u64, usize, bool)>,
    words: Vec<u32>,
    wide: Vec<Entry>,
}

#[cfg(test)]
impl Segmented {
    const BLOCK: usize = 4096;

    fn new(rows: &[Entry]) -> Self {
        let mut all = Segmented { blocks: Vec::new(), words: Vec::new(), wide: Vec::new() };
        for block in rows.chunks(Self::BLOCK) {
            let base = block.iter().map(|row| row.0 & Entry::OFFSET).min().unwrap();
            let near = |row: &Entry| row.0 >> 48 < 64 && (row.0 & Entry::OFFSET) - base <= Entry::SHORT_OFFSET;
            if block.iter().all(near) {
                all.blocks.push((base, all.words.len(), true));
                all.words.extend(block.iter().map(|row| Entry(row.0 - base).short()));
            } else {
                all.blocks.push((base, all.wide.len(), false));
                all.wide.extend_from_slice(block);
            }
        }
        all
    }

    fn get(&self, at: usize) -> Entry {
        let (base, start, narrow) = self.blocks[at / Self::BLOCK];
        let at = start + at % Self::BLOCK;
        if narrow { Entry(Entry::expand(self.words[at]).0 + base) } else { self.wide[at] }
    }

    fn bytes(&self) -> usize {
        16 * self.blocks.len() + 4 * self.words.len() + 8 * self.wide.len()
    }
}

#[cfg(test)]
fn peak_of(name: &str, way: &str, count: usize, every: usize, path: &std::path::Path) {
    let mut peaks: Vec<u64> = (0..5)
        .map(|_| {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["map::table_child", "--exact", "--nocapture", "--test-threads=1"])
                .env(TABLE_CHILD, format!("{way} {count} {every} {}", path.display()))
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let said = String::from_utf8(output.stderr).unwrap();
            said.lines().find_map(|line| line.strip_prefix("peak ")).unwrap().parse().unwrap()
        })
        .collect();
    peaks.sort();
    println!("measured {name}.rss_bytes {} bytes", peaks[2]);
}

#[cfg(test)]
#[test]
fn table_child() {
    let Ok(case) = std::env::var(TABLE_CHILD) else { return };
    let mut words = case.splitn(4, ' ');
    let mut word = || words.next().unwrap();
    let (way, count, every, path) = (word(), word().parse().unwrap(), word().parse().unwrap(), word());
    let mut map = Map::<()>::default();
    if way == "build" {
        map = Map::build_set(count, |add| (0..count).for_each(|i| add(format_args!("{}", table_key(i, every)))));
    }
    if way == "open" {
        crate::array::open(&mut map.parts(), std::fs::File::open(path).unwrap()).unwrap();
    }
    if way != "empty" {
        assert!((0..count).all(|i| map.has(&table_key(i, every))));
    }
    eprintln!("peak {}", crate::tests::peak());
}

#[cfg(test)]
#[test]
#[ignore = "a measurement"]
fn table_over_64mib_cost() {
    const EDGE: usize = 1 << 26;
    let key = |i: usize| table_key(i, EDGE_KEYS);
    let path = std::env::temp_dir().join(format!("table-edge-{}", std::process::id()));
    for (name, count) in [("just_over", 1_100_000), ("far_over", 1_600_000)] {
        let mut map = Map::build_set(count, |add| (0..count).for_each(|i| add(format_args!("{}", key(i)))));
        let same = |map: &Map<()>, keep: fn(usize) -> bool| {
            let mut all = map.from("").map(|(key, ())| key);
            (0..count).filter(|&i| keep(i)).all(|i| {
                let key = key(i);
                map.has(&key) && all.next().is_some_and(|found| *found == *key)
            }) && all.next().is_none()
        };
        assert!(map.saved.bytes.len() > EDGE && same(&map, |_| true));
        assert_eq!(matches!(map.saved.entries, Entries::Sparse(..)), name == "just_over");
        println!("measured table.{name}.text_bytes {} bytes", map.saved.bytes.len());
        println!("measured table.{name}.bytes {} bytes", map.parts()[1].minimum_bytes());
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        println!("measured table.{name}.file_bytes {} bytes", path.metadata().unwrap().len());
        map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        assert!(same(&map, |_| true));
        for i in (0..count).step_by(2) {
            map.remove(&key(i));
        }
        map.retain_keys(|_| true);
        assert!(matches!(map.saved.entries, Entries::Short(_)) && same(&map, |i| i % 2 == 1));
        peak_of(&format!("table.{name}.build"), "build", count, EDGE_KEYS, &path);
        map = Map::build_set(count, |add| (0..count).for_each(|i| add(format_args!("{}", key(i)))));
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        peak_of(&format!("table.{name}.reopen"), "open", count, EDGE_KEYS, &path);
        std::fs::remove_file(&path).unwrap();
    }
}

#[cfg(test)]
#[test]
fn only_the_keys_that_do_not_fit_a_word_take_more() {
    let path = std::env::temp_dir().join(format!("sparse-{}", std::process::id()));
    let reopen = |map: &mut Map<()>| {
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        *map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
    };
    let bytes = |map: &mut Map<()>| map.parts()[1].minimum_bytes();
    for (rows, long, size) in [
        (1022, 64, 8 * 1023),
        (1023, 62, 4 * 1024 + 1),
        (1023, 63, 4 * 1024 + 1),
        (1023, 64, 4 * 1024 + 13),
        (1023, 254, 4 * 1024 + 13),
        (1023, 255, 4 * 1024 + 13),
        (4095, 300, 4 * 4096 + 13),
    ] {
        for odd in ["\0", "k00030", "m", "힣"] {
            let odd = odd.repeat(long / odd.len()) + &"~".repeat(long % odd.len());
            let mut expected: std::collections::BTreeSet<String> = (0..rows).map(|i| format!("k{i:06}")).collect();
            expected.insert(odd.clone());
            let mut map = Map::from_keys(expected.iter().map(|key| key.as_str().into()));
            assert_eq!(bytes(&mut map), size, "{rows} {long}");
            reopen(&mut map);
            assert!(map.from("").map(|(key, ())| key).eq(expected.iter()) && map.has(&odd));
            map.remove(&odd);
            map.retain_keys(|_| true);
            assert_eq!(bytes(&mut map), if rows < 1024 { 8 * rows as u64 } else { 4 * rows as u64 + 1 });
        }
    }
}

#[cfg(test)]
#[test]
fn offsets_past_a_word_and_too_many_long_keys() {
    let short = |rows: &[u64]| {
        let rows: Vec<_> = rows.iter().map(|&offset| Entry(offset | 3 << 48)).collect();
        let entries = Entries::from(rows.clone());
        assert!(rows.iter().enumerate().all(|(at, row)| entries.get(at).0 == row.0));
        entries
    };
    let mut rows: Vec<u64> = (0..1024).collect();
    rows[0] = Entry::SHORT_OFFSET;
    assert!(matches!(short(&rows), Entries::Short(_)));
    for at in [0, 512, 1023] {
        let mut rows = rows.clone();
        rows[at] = Entry::SHORT_OFFSET + 1;
        assert_eq!(short(&rows).minimum_bytes(), 4 * 1024 + 13);
    }
    rows.iter_mut().take(256).for_each(|row| *row |= 1 << 30);
    let mut entries = short(&rows);
    assert!(matches!(entries, Entries::Sparse(..)));
    entries.append_batch(vec![Entry(1 << 30)]);
    assert!(matches!(entries, Entries::Wide(_)) && entries.len() == 1025 && entries.get(1024).0 == 1 << 30);
}

#[cfg(test)]
#[test]
fn seeded_sets_of_mixed_key_lengths_agree_with_a_tree() {
    let [sparse] = crate::dice::rounds(48, |round, dice| {
        let path = std::env::temp_dir().join(format!("seeded-{}-{round}", std::process::id()));
        let rare = [2, 8, 64, 1024][round as usize % 4];
        let mut id = 0;
        let mut key = |dice: &mut crate::dice::Dice| {
            id += 1;
            let length = if dice.roll(rare) == 0 { [62, 63, 64, 254, 255, 300][dice.roll(6) as usize] } else { 8 };
            let start = format!("{}{id}", ["", "a", "가", "~"][dice.roll(4) as usize]);
            format!("{start:x<length$}")
        };
        let mut expected: std::collections::BTreeSet<String> = (0..1100 + dice.roll(600)).map(|_| key(dice)).collect();
        let mut map = Map::from_keys(expected.iter().map(|key| key.as_str().into()));
        let mut sparse = 0;
        for _ in 0..12 {
            for _ in 0..dice.roll(80) {
                let new = if dice.roll(2) == 0 { key(dice) } else { format!("\u{10ffff}{}", key(dice)) };
                map.insert(new.as_str().into(), ());
                expected.insert(new);
            }
            for _ in 0..[0, 3, 200][dice.roll(3) as usize] {
                if let Some(old) = expected.iter().nth(dice.roll(expected.len() as u64 + 1) as usize).cloned() {
                    map.remove(&old);
                    expected.remove(&old);
                }
            }
            map.parts();
            sparse += u64::from(matches!(map.saved.entries, Entries::Sparse(..)));
            if dice.roll(2) == 0 {
                crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
                map = Map::default();
                crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
                std::fs::remove_file(&path).unwrap();
            }
            assert!(map.from("").map(|(key, ())| key).eq(expected.iter()));
            assert!(expected.iter().all(|key| map.has(key)));
            assert_eq!(map.prefix_len("a", usize::MAX), expected.iter().filter(|k| k.starts_with('a')).count());
        }
        [sparse]
    });
    assert!(sparse > 100, "{sparse}");
}

#[cfg(test)]
#[test]
fn a_damaged_table_of_escapes_is_refused_when_opened() {
    let path = std::env::temp_dir().join(format!("damaged-{}", std::process::id()));
    let long = "k000500".to_string() + &"x".repeat(300);
    let mut map =
        Map::from_keys((0..2048).map(|i| format!("k{i:06}").into()).chain([long.into(), "~".repeat(70).into()]));
    crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
    let whole = std::fs::read(&path).unwrap();
    let place = |at: usize| u64::from_le_bytes(*whole[at..].first_chunk().unwrap()) as usize;
    let (text, start, end) = (place(0), place(16), place(24));
    let words = (end - start - 5 - 16) / 4;
    let escaped: Vec<usize> = (0..words)
        .map(|i| start + 4 * i)
        .filter(|&at| u32::from_le_bytes(*whole[at..].first_chunk().unwrap()) >= ESCAPE)
        .collect();
    let [first, second] = escaped[..] else { panic!("{escaped:?}") };
    let (entries, count) = (start + 4 * words, end - 5);
    let prefix = text + (place(entries) & Entry::OFFSET as usize);
    let open = |damage: &[(usize, &[u8])]| {
        let mut bytes = whole.clone();
        for (at, new) in damage {
            bytes[*at..*at + new.len()].copy_from_slice(new);
        }
        std::fs::write(&path, bytes).unwrap();
        let mut map = Map::<()>::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).map(|_| ()).map_err(|e| e.kind())
    };
    assert_eq!(open(&[]), Ok(()));
    let word = |at: u32| (ESCAPE + at).to_le_bytes();
    let damages: [&[(usize, &[u8])]; 13] = [
        &[(end - 1, &[6])],
        &[(count, &0u32.to_le_bytes())],
        &[(count, &1u32.to_le_bytes())],
        &[(count, &3u32.to_le_bytes())],
        &[(count, &u32::MAX.to_le_bytes())],
        &[(first, &word(2))],
        &[(second, &word(0))],
        &[(second, &u32::MAX.to_le_bytes())],
        &[(first, &0u32.to_le_bytes())],
        &[(entries, &u32::MAX.to_le_bytes())],
        &[(entries + 4, &0x0000_ffffu32.to_le_bytes())],
        &[(entries + 12, &0xff00_0000u32.to_le_bytes())],
        &[(prefix, &u64::MAX.to_le_bytes())],
    ];
    for (at, damage) in damages.into_iter().enumerate() {
        assert_eq!(open(damage), Err(std::io::ErrorKind::InvalidData), "{at}");
    }
    std::fs::remove_file(path).unwrap();
}
