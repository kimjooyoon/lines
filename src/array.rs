//! Arrays that are mostly on disk.
//!
//! A snapshot of all arrays of a document is a file that never changes once it is there. An
//! array has its piece of a private mapping of it: the system reads only the pages that are
//! used and can drop them again, and a page that is written to is copied for this process
//! alone. What is added after the snapshot is in memory. So processes share what is the same,
//! none sees what another does, and the memory in use depends on what is new, not on the document.

use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::ops::{Deref, DerefMut, Index, IndexMut, Range};
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use bytemuck::Pod;
use memmap2::{MmapOptions, MmapRaw};
use serde::{Serialize, de::DeserializeOwned};

/// Bytes of a snapshot that nobody else has: only [`open`] makes these, and no two of them overlap. (It takes much longer
/// to map each of them than to map the file once.)
pub struct Piece {
    map: Arc<MmapRaw>,
    source: Arc<File>,
    bytes: Range<usize>,
}

impl Piece {
    pub(crate) fn pop(&mut self) -> Option<u8> {
        let byte = *self.last()?;
        self.bytes.end -= 1;
        Some(byte)
    }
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
    /// Which blocks of the old values were written to since then.
    changed: Vec<bool>,
}

impl<T> Default for Array<T> {
    fn default() -> Self {
        Array { old: None, count: 0, new: Vec::new(), changed: Vec::new() }
    }
}

impl<T> From<Vec<T>> for Array<T> {
    fn from(new: Vec<T>) -> Self {
        Self { new, ..Self::default() }
    }
}

impl<T: Pod> Array<T> {
    /// How many values are written together.
    const BLOCK: usize = BLOCK / size_of::<T>();

    /// Hint only. Appended values are in memory already and the OS may ignore the advice.
    pub(crate) fn prefetch(&self, range: Range<usize>) {
        if let Some(old) = &self.old {
            let end = range.end.min(self.count);
            if range.start < end {
                let offset = old.bytes.start + range.start * size_of::<T>();
                let bytes = (end - range.start) * size_of::<T>();
                let _ = old.map.advise_range(memmap2::Advice::WillNeed, offset, bytes);
            }
        }
    }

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

    pub(crate) fn reserve(&mut self, additional: usize) {
        // Do not force a reallocation for every page in a long sequence of batches.
        if self.new.capacity() < additional {
            self.new.reserve_exact(additional);
        }
    }

    pub fn extend(&mut self, values: &[T]) {
        self.new.extend_from_slice(values);
    }

    /// Keep the first batch in its own allocation, including after a snapshot is opened.
    pub(crate) fn append_batch(&mut self, values: Vec<T>) {
        if self.new.is_empty() {
            self.new = values;
        } else {
            self.new.extend(values);
        }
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

    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> {
        self.old().iter().chain(&self.new)
    }

    /// A run of entries can cross the boundary between mapped and appended data.
    pub(crate) fn copy_range(&self, range: Range<usize>, out: &mut Vec<T>) {
        if range.start < self.count {
            out.extend_from_slice(&self.old()[range.start..range.end.min(self.count)]);
        }
        if range.end > self.count {
            out.extend_from_slice(&self.new[range.start.saturating_sub(self.count)..range.end - self.count]);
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
            Some(old) if at < self.count => {
                self.changed[at / Self::BLOCK] = true;
                &mut bytemuck::cast_slice_mut(old)[at]
            }
            _ => &mut self.new[at - self.count],
        }
    }
}

/// An array, whatever is in it.
pub trait Part {
    /// Minimum bytes in the snapshot. Unknown sizes are checked after writing.
    fn minimum_bytes(&self) -> u64 {
        0
    }

    /// Heap bytes that writing a private snapshot could move to disk.
    fn pending_bytes(&self) -> usize {
        usize::MAX
    }

    /// Writes it to this place of a file, which may have there what this was opened from. Returns where it ends.
    fn save(&self, file: &File, at: u64, is_there: bool) -> Result<u64>;
    fn open(&mut self, piece: Piece) -> Result<()>;
}

impl<T: Pod> Part for Array<T> {
    fn minimum_bytes(&self) -> u64 {
        self.len() as u64 * size_of::<T>() as u64
    }

    fn pending_bytes(&self) -> usize {
        self.new.capacity() * size_of::<T>()
    }

    fn save(&self, file: &File, at: u64, is_there: bool) -> Result<u64> {
        let (old, new): (&[u8], &[u8]) = (bytemuck::cast_slice(self.old()), bytemuck::cast_slice(&self.new));
        let mut scratch = Vec::new();
        let mut block = 0;
        for blocks in self.changed.chunk_by(|one, next| *one == *next) {
            let bytes = block * Self::BLOCK * size_of::<T>()..(block + blocks.len()) * Self::BLOCK * size_of::<T>();
            let end = bytes.end.min(old.len());
            if !blocks[0] && !is_there && end - bytes.start >= 1 << 20 {
                // Stream clean pages from the immutable snapshot without faulting
                // the entire archive into the process during a full rewrite.
                let piece = self.old.as_ref().unwrap();
                scratch.resize(256 << 10, 0);
                for pos in (bytes.start..end).step_by(scratch.len()) {
                    let len = (end - pos).min(scratch.len());
                    let buf = &mut scratch[..len];
                    piece.source.read_exact_at(buf, (piece.bytes.start + pos) as u64)?;
                    file.write_all_at(buf, at + pos as u64)?;
                }
            } else if blocks[0] || !is_there {
                file.write_all_at(&old[bytes.start..end], at + bytes.start as u64)?;
            }
            block += blocks.len();
        }
        let end = at + old.len() as u64;
        file.write_all_at(new, end)?;
        Ok(end + new.len() as u64)
    }

    fn open(&mut self, piece: Piece) -> Result<()> {
        if !piece.len().is_multiple_of(size_of::<T>()) {
            return Err(ErrorKind::InvalidData.into());
        }
        let count = piece.len() / size_of::<T>();
        *self = Array { count, old: Some(piece), new: Vec::new(), changed: vec![false; count.div_ceil(Self::BLOCK)] };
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
    fn pending_bytes(&self) -> usize {
        // Whole values remain on the heap even after a snapshot is opened.
        0
    }

    fn save(&self, file: &File, at: u64, _: bool) -> Result<u64> {
        let bytes = postcard::to_stdvec(&self.0).map_err(Error::other)?;
        file.write_all_at(&bytes, at)?;
        Ok(at + bytes.len() as u64)
    }

    fn open(&mut self, piece: Piece) -> Result<()> {
        self.0 = postcard::from_bytes(&piece).map_err(Error::other)?;
        Ok(())
    }
}

/// Parts and what is written of them start at multiples of this many bytes, the blocks of most file systems.
const BLOCK: usize = 1 << 12;

/// A file of arrays, and where each of them starts and ends there.
pub struct Saved {
    pub file: Arc<File>,
    pub places: Vec<[u64; 2]>,
}

impl Saved {
    // Reuse a large archive even if a smaller index after it must move.
    // Avoid copying a large tail for the sake of a short prefix.
    fn keep_prefix(&self, start: u64) -> bool {
        start >= 1 << 20 && self.places.last().is_some_and(|last| start >= last[1].div_ceil(2))
    }

    pub fn can_reuse(&self, parts: &[&mut dyn Part]) -> bool {
        self.places.len() == parts.len()
            && self.places.windows(2).zip(parts).all(|(pair, part)| {
                let start = pair[0][0];
                self.keep_prefix(start)
                    || pair[1][0].checked_sub(start).is_some_and(|room| part.minimum_bytes() <= room)
            })
    }
}

// Gaps can occupy real disk blocks. Small parts can double, then aim for
// half a part. Keep growth geometric even past the 8 MiB allowance.
fn growth_room(size: u64) -> u64 {
    let room = (size / 2).clamp(512 << 10, 8 << 20);
    room.clamp(size / 8, size)
}

#[test]
fn growth_stays_proportional_for_large_parts() {
    assert_eq!(growth_room(0), 0);
    assert_eq!(growth_room(16 << 20), 8 << 20);
    assert_eq!(growth_room(32 << 20), 8 << 20);
    assert_eq!(growth_room(128 << 20), 16 << 20);
}

/// Write the parts with aligned space for appends.
/// In a copy, write only changes until an array outgrows its gap. Repack the tail from the original mapping.
pub fn save(parts: &mut [&mut dyn Part], file: &File, copied: Option<&Saved>) -> Result<()> {
    write_parts(parts, file, copied, growth_room)
}

// The first published snapshot may never grow. Keep small appends cheap
// and use the normal growth policy once a part outgrows this layout.
pub fn save_initial(parts: &mut [&mut dyn Part], file: &File) -> Result<()> {
    write_parts(parts, file, None, |size| size.min(512 << 10))
}

fn write_parts(
    parts: &mut [&mut dyn Part],
    file: &File,
    mut copied: Option<&Saved>,
    room: fn(u64) -> u64,
) -> Result<()> {
    let (mut at, mut places) = (BLOCK as u64, Vec::new());
    for (number, part) in parts.iter().enumerate() {
        let start = copied.map_or(at, |saved| saved.places[number][0]);
        let end = part.save(file, start, copied.is_some())?;
        if let Some(saved) = copied
            && saved.places.get(number + 1).is_some_and(|next| end > next[0])
        {
            if !saved.keep_prefix(start) {
                return Err(ErrorKind::StorageFull.into());
            }
            file.set_len(end)?;
            copied = None;
        }
        places.push([start, end]);
        at = (end + room(end - start)).next_multiple_of(BLOCK as u64);
    }
    file.write_all_at(bytemuck::cast_slice(&places), 0)?;
    file.set_len(places.last().map_or(0, |last| last[1]))
}

/// Opens as many parts as [`save`] wrote.
pub fn open(parts: &mut [&mut dyn Part], file: File) -> Result<Saved> {
    let file = Arc::new(file);
    let mut places = vec![[0u64; 2]; parts.len()];
    file.read_exact_at(bytemuck::cast_slice_mut(&mut places), 0)?;
    let size = file.metadata()?.len();
    // SAFETY: A mapped file must not be changed or cut short by others. Snapshots never are: a new one is another file,
    // which takes the old one's name.
    let map = Arc::new(MmapRaw::from(unsafe { MmapOptions::new().map_copy(file.as_ref())? }));
    let mut last = BLOCK as u64;
    for (part, [start, end]) in parts.iter_mut().zip(&places) {
        if !start.is_multiple_of(BLOCK as u64) || *start < last || start > end || *end > size {
            return Err(ErrorKind::InvalidData.into());
        }
        last = *end;
        part.open(Piece { map: map.clone(), source: file.clone(), bytes: *start as usize..*end as usize })?;
    }
    if last != size {
        return Err(Error::new(ErrorKind::InvalidData, "another number of parts"));
    }
    Ok(Saved { file, places })
}

#[test]
fn rewriting_streams_clean_ranges_around_modified_blocks_and_appends() {
    let empty = || {
        let path = std::env::temp_dir().join(format!("rewrite-{}", std::process::id()));
        let file = File::options().read(true).write(true).create_new(true).open(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        file
    };
    let mut expected: Vec<u8> = (0..3 * (1 << 20) + 17).map(|i| (i % 251) as u8).collect();
    let mut data = Array::from(expected.clone());
    let mut prefix = Array::from(vec![1u8; 16]);
    let source = empty();
    save(&mut [&mut prefix, &mut data], &source, None).unwrap();
    open(&mut [&mut prefix, &mut data], source).unwrap();
    for at in [1 << 20, (1 << 20) + BLOCK - 1, (1 << 20) + BLOCK] {
        expected[at] ^= 1;
        data[at] ^= 1;
    }
    data.extend(b"tail");
    expected.extend(b"tail");
    prefix.extend(&[0; BLOCK * 3]);
    let dest = empty();
    save_initial(&mut [&mut prefix, &mut data], &dest).unwrap();
    open(&mut [&mut prefix, &mut data], dest).unwrap();
    assert_eq!(data.slice(0..data.len()), expected);
}
