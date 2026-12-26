use super::*;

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

impl Record {
    pub(super) fn bytes(&self) -> &[u8] {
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

impl<T: Serialize + DeserializeOwned> Log<T> {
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
}
