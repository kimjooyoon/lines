use super::*;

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
}
