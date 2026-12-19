//! Arrays that are mostly on disk.
//!
//! A snapshot of all arrays of a document is a file that never changes once it is there. An
//! array has its piece of a private mapping of it: the system reads only the pages that are
//! used and can drop them again, and a page that is written to is copied for this process
//! alone. What is added after the snapshot is in memory. So processes share what is the same,
//! none sees what another does, and the memory in use depends on what is new, not on the document.

use std::fs::File;
use std::io::{Error, ErrorKind, Result, Write};
use std::ops::{Deref, DerefMut, Index, IndexMut, Range};
use std::sync::Arc;

use bytemuck::Pod;
use memmap2::{MmapOptions, MmapRaw};
use serde::{Serialize, de::DeserializeOwned};

/// Bytes of a snapshot that nobody else has: only [`open`] makes these, and no two of them overlap. (It takes much longer
/// to map each of them than to map the file once.)
pub struct Piece {
    map: Arc<MmapRaw>,
    bytes: Range<usize>,
}

impl Deref for Piece {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: The bytes are in the map, and only who has this piece can change them.
        unsafe { std::slice::from_raw_parts(self.map.as_ptr().add(self.bytes.start), self.bytes.len()) }
    }
}

impl DerefMut for Piece {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: As above, and the map is a private one that can be written to.
        unsafe { std::slice::from_raw_parts_mut(self.map.as_mut_ptr().add(self.bytes.start), self.bytes.len()) }
    }
}

/// Grows like a [`Vec`]. It is for types without pointers, since it is saved as it is.
pub struct Array<T> {
    /// What the snapshot had, and its length.
    old: Option<Piece>,
    count: usize,
    new: Vec<T>,
}

impl<T> Default for Array<T> {
    fn default() -> Self {
        Array { old: None, count: 0, new: Vec::new() }
    }
}

impl<T: Pod> Array<T> {
    pub fn filled(value: T, length: usize) -> Self {
        Array { new: vec![value; length], ..Array::default() }
    }

    pub fn len(&self) -> usize {
        self.count + self.new.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn push(&mut self, value: T) {
        self.new.push(value);
    }

    pub fn extend(&mut self, values: &[T]) {
        self.new.extend_from_slice(values);
    }

    fn old(&self) -> &[T] {
        self.old.as_ref().map_or(&[], |old| bytemuck::cast_slice(old))
    }

    /// The values in this range, which were added by one statement.
    pub fn slice(&self, range: Range<usize>) -> &[T] {
        match range.start.checked_sub(self.count) {
            Some(start) => &self.new[start..range.end - self.count],
            None => &self.old()[range],
        }
    }

    /// The number of values for which this holds, if those come before all others.
    pub fn partition_point(&self, holds: impl Fn(&T) -> bool) -> usize {
        match self.new.first() {
            Some(first) if holds(first) => self.count + self.new.partition_point(holds),
            _ => self.old().partition_point(holds),
        }
    }
}

impl<T: Pod> Index<usize> for Array<T> {
    type Output = T;

    fn index(&self, at: usize) -> &T {
        if at < self.count { &self.old()[at] } else { &self.new[at - self.count] }
    }
}

impl<T: Pod> IndexMut<usize> for Array<T> {
    fn index_mut(&mut self, at: usize) -> &mut T {
        match &mut self.old {
            Some(old) if at < self.count => &mut bytemuck::cast_slice_mut(old)[at],
            _ => &mut self.new[at - self.count],
        }
    }
}

/// An array, whatever is in it.
pub trait Part {
    fn save(&self, file: &mut dyn Write) -> Result<u64>;
    fn open(&mut self, piece: Piece) -> Result<()>;
}

impl<T: Pod> Part for Array<T> {
    fn save(&self, file: &mut dyn Write) -> Result<u64> {
        let (old, new): (&[u8], &[u8]) = (bytemuck::cast_slice(self.old()), bytemuck::cast_slice(&self.new));
        file.write_all(old)?;
        file.write_all(new)?;
        Ok((old.len() + new.len()) as u64)
    }

    fn open(&mut self, piece: Piece) -> Result<()> {
        if !piece.len().is_multiple_of(size_of::<T>()) {
            return Err(ErrorKind::InvalidData.into());
        }
        *self = Array { count: piece.len() / size_of::<T>(), old: Some(piece), new: Vec::new() };
        Ok(())
    }
}

/// Any state, which a snapshot holds as a whole. It is for what is much smaller than its document.
#[derive(Default)]
pub struct Whole<T>(T);

impl<T> Deref for Whole<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> DerefMut for Whole<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: Serialize + DeserializeOwned> Part for Whole<T> {
    fn save(&self, file: &mut dyn Write) -> Result<u64> {
        let bytes = postcard::to_stdvec(&self.0).map_err(Error::other)?;
        file.write_all(&bytes)?;
        Ok(bytes.len() as u64)
    }

    fn open(&mut self, piece: Piece) -> Result<()> {
        self.0 = postcard::from_bytes(&piece).map_err(Error::other)?;
        Ok(())
    }
}

/// Each part starts at a multiple of this many bytes, so that its values are aligned.
const ALIGNED: u64 = 64;

/// Writes the parts one after another, then where each of them ends.
pub fn save(parts: &mut [&mut dyn Part], file: &mut impl Write) -> Result<()> {
    let (mut at, mut table) = (0, Vec::new());
    for part in parts {
        let length = part.save(file)?;
        let gap = length.next_multiple_of(ALIGNED) - length;
        file.write_all(&vec![0; gap as usize])?;
        table.extend([at, at + length]);
        at += length + gap;
    }
    table.push(table.len() as u64);
    file.write_all(bytemuck::cast_slice(&table))
}

/// Opens as many parts as [`save`] wrote.
pub fn open(parts: &mut [&mut dyn Part], file: &File) -> Result<()> {
    use std::os::unix::fs::FileExt;
    let mut table = vec![0u64; parts.len() * 2 + 1];
    let size = size_of_val(&table[..]) as u64;
    let end = file.metadata()?.len().checked_sub(size).ok_or(ErrorKind::UnexpectedEof)?;
    file.read_exact_at(bytemuck::cast_slice_mut(&mut table), end)?;
    if table.pop() != Some(parts.len() as u64 * 2) {
        return Err(Error::new(ErrorKind::InvalidData, "another number of parts"));
    }
    // SAFETY: A mapped file must not be changed or cut short by others. Snapshots never are: a new one is another file,
    // which takes the old one's name.
    let map = Arc::new(MmapRaw::from(unsafe { MmapOptions::new().map_copy(file)? }));
    let mut last = 0;
    for (part, place) in parts.iter_mut().zip(table.chunks(2)) {
        if !place[0].is_multiple_of(ALIGNED) || place[0] < last || place[0] > place[1] || place[1] > end {
            return Err(ErrorKind::InvalidData.into());
        }
        last = place[1];
        part.open(Piece { map: map.clone(), bytes: place[0] as usize..place[1] as usize })?;
    }
    Ok(())
}
