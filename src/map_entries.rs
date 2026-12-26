use super::*;

impl Entry {
    pub(super) const OFFSET: u64 = (1 << 48) - 1;
    pub(super) const LONG: usize = 255;

    pub(super) fn at(self, offset: usize) -> Self {
        assert!(offset as u64 <= Self::OFFSET);
        Self((self.0 & !Self::OFFSET) | offset as u64)
    }

    pub(super) fn length(bytes: &mut Vec<u8>, start: usize) -> u64 {
        let len = bytes.len() - start;
        if len < Self::LONG {
            return len as u64;
        }
        bytes.extend_from_slice(&[0; 8]);
        bytes.copy_within(start..start + len, start + 8);
        bytes[start..start + 8].copy_from_slice(&(len as u64).to_le_bytes());
        Self::LONG as u64
    }

    pub(super) fn key(bytes: &mut Vec<u8>, start: usize, base: usize) -> Self {
        let offset = (base + start) as u64;
        assert!(offset <= Self::OFFSET);
        Self(offset | (Self::length(bytes, start) << 48))
    }

    #[inline]
    pub(super) fn range(self, bytes: &Array<u8>) -> std::ops::Range<usize> {
        Self::field(bytes, (self.0 & Self::OFFSET) as usize, (self.0 >> 48) as u8)
    }

    pub(super) fn field(bytes: &Array<u8>, start: usize, len: u8) -> std::ops::Range<usize> {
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

impl Entry {
    pub(super) const SHORT_OFFSET: u64 = (1 << 26) - 1;

    pub(super) fn fits(&self) -> bool {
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

    pub(super) fn short(self) -> u32 {
        debug_assert!(self.fits());
        ((self.0 & Self::SHORT_OFFSET) | (self.0 >> 48) << 26) as u32
    }

    pub(super) fn expand(word: u32) -> Self {
        Self((u64::from(word) & Self::SHORT_OFFSET) | (u64::from(word >> 26) << 48))
    }

    #[inline]
    pub(super) fn sparse_at(word: u32, long: &Array<[u32; 2]>) -> Self {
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
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Wide(a) => a.len(),
            Self::Short(a) | Self::Sparse(a, _) => a.len(),
        }
    }

    pub(super) fn get(&self, i: usize) -> Entry {
        match self {
            Self::Wide(a) => a[i],
            Self::Short(a) => Entry::expand(a[i]),
            Self::Sparse(a, long) => Entry::sparse_at(a[i], long),
        }
    }

    pub(super) fn partition_point(&self, before: impl Fn(Entry) -> bool) -> usize {
        match self {
            Self::Wide(a) => a.partition_point(|&e| before(e)),
            Self::Short(a) => a.partition_point(|&e| before(Entry::expand(e))),
            Self::Sparse(a, long) => a.partition_point(|&e| before(Entry::sparse_at(e, long))),
        }
    }

    pub(super) fn copy_range(&self, range: std::ops::Range<usize>, out: &mut Vec<Entry>) {
        match self {
            Self::Wide(a) => a.copy_range(range, out),
            Self::Short(a) => out.extend(range.map(|i| Entry::expand(a[i]))),
            Self::Sparse(a, long) => out.extend(range.map(|i| Entry::sparse_at(a[i], long))),
        }
    }

    pub(super) fn append_batch(&mut self, rows: Vec<Entry>) {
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

impl Snapshot {
    pub(super) fn live(&self, at: usize) -> bool {
        self.removed.is_empty() || self.removed.get(&(at / 64)).is_none_or(|bits| bits & (1 << (at % 64)) == 0)
    }

    pub(super) fn remove(&mut self, at: usize) {
        *self.removed.entry(at / 64).or_default() |= 1 << (at % 64);
    }

    pub(super) fn key(&self, entry: &Entry) -> &[u8] {
        self.bytes.slice(entry.range(&self.bytes))
    }

    pub(super) fn after_last(&self, key: &str) -> bool {
        self.entries.len() == 0 || self.key(&self.entries.get(self.entries.len() - 1)) < key.as_bytes()
    }

    pub(super) fn value(&self, at: usize) -> &[u8] {
        let entry = self.entries.get(at);
        let start = entry.range(&self.bytes).end;
        self.bytes.slice(Entry::field(&self.bytes, start, (entry.0 >> 56) as u8))
    }

    pub(super) fn read<V: DeserializeOwned>(&self, at: usize) -> V {
        postcard::from_bytes(self.value(at)).expect("only whole snapshots are opened")
    }

    pub(super) fn place(&self, key: &str) -> usize {
        if key.is_empty() {
            return 0;
        }
        self.entries.partition_point(|entry| self.key(&entry) < key.as_bytes())
    }

    pub(super) fn hinted(&self, key: &str, at: usize) -> Option<usize> {
        if at < self.entries.len() && self.key(&self.entries.get(at)) == key.as_bytes() {
            self.live(at).then_some(at)
        } else {
            self.at(key)
        }
    }

    pub(super) fn at(&self, key: &str) -> Option<usize> {
        if self.after_last(key) {
            return None;
        }
        let at = self.place(key);
        (at < self.entries.len() && self.key(&self.entries.get(at)) == key.as_bytes() && self.live(at)).then_some(at)
    }
}
