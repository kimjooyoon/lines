//! A map in the order of its keys, mostly on disk: only what is asked for is read, and what changed after the snapshot
//! is in memory.

use std::collections::BTreeMap;
use std::iter::from_fn;

use bytemuck::{Pod, Zeroable};
use compact_str::CompactString;
use serde::{Serialize, de::DeserializeOwned};

use crate::array::{Array, Part};

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Entry {
    start: u64,
    /// How long the key is, and then the value.
    key: u32,
    value: u32,
}

/// A key after its start as a number, in the order of the texts: most comparisons need only the number. It is kept, since to
/// work it out each time took longer than it saved.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Key(u128, CompactString);

impl From<CompactString> for Key {
    fn from(text: CompactString) -> Self {
        let mut start = [0; 16];
        start.iter_mut().zip(text.as_bytes()).for_each(|(to, from)| *to = *from);
        Key(u128::from_be_bytes(start), text)
    }
}

impl From<&str> for Key {
    fn from(text: &str) -> Self {
        CompactString::from(text).into()
    }
}

pub struct Map<V> {
    bytes: Array<u8>,
    entries: Array<Entry>,
    /// What is new since then, and what is gone.
    new: BTreeMap<Key, Option<V>>,
}

impl<V> Default for Map<V> {
    fn default() -> Self {
        Map { bytes: Array::default(), entries: Array::default(), new: BTreeMap::new() }
    }
}

impl<V: Serialize + DeserializeOwned + Clone> Map<V> {
    /// For [`Document::parts`](crate::Document::parts). What is new goes to its place among the others.
    pub fn parts(&mut self) -> [&mut dyn Part; 2] {
        if !self.new.is_empty() {
            let (mut bytes, mut entries) = (Array::default(), Array::default());
            for (key, value) in self.merged("") {
                let start = bytes.len() as u64;
                let value = match value {
                    Ok(at) => self.value(at).to_vec(),
                    Err(value) => postcard::to_stdvec(value).expect("values are plain data"),
                };
                bytes.extend(key.as_bytes());
                bytes.extend(&value);
                entries.push(Entry { start, key: key.len() as u32, value: value.len() as u32 });
            }
            *self = Map { bytes, entries, new: BTreeMap::new() };
        }
        [&mut self.bytes, &mut self.entries]
    }

    fn key(&self, entry: &Entry) -> &[u8] {
        let start = entry.start as usize;
        self.bytes.slice(start..start + entry.key as usize)
    }

    fn value(&self, at: usize) -> &[u8] {
        let Entry { start, key, value } = self.entries[at];
        let start = start as usize + key as usize;
        self.bytes.slice(start..start + value as usize)
    }

    fn read(&self, at: usize) -> V {
        postcard::from_bytes(self.value(at)).expect("only whole snapshots are opened")
    }

    /// The first entry that isn't before this key.
    fn place(&self, key: &str) -> usize {
        self.entries.partition_point(|entry| self.key(entry) < key.as_bytes())
    }

    pub fn get(&self, key: &str) -> Option<V> {
        self.new.get(&Key::from(key)).cloned().unwrap_or_else(|| self.old(key))
    }

    /// Changes what is there, if anything is: faster than to get it and to insert it.
    pub fn update(&mut self, key: CompactString, change: impl FnOnce(&mut Option<V>)) {
        let key = Key::from(key);
        if let Some(value) = self.new.get_mut(&key) {
            return change(value);
        }
        let mut value = self.old(&key.1);
        change(&mut value);
        self.new.insert(key, value);
    }

    /// The entry with this key, whatever became of it since.
    fn at(&self, key: &str) -> Option<usize> {
        let at = self.place(key);
        (at < self.entries.len() && self.key(&self.entries[at]) == key.as_bytes()).then_some(at)
    }

    fn old(&self, key: &str) -> Option<V> {
        self.at(key).map(|at| self.read(at))
    }

    pub fn has(&self, key: &str) -> bool {
        self.new.get(&Key::from(key)).map_or_else(|| self.at(key).is_some(), Option::is_some)
    }

    pub fn insert(&mut self, key: CompactString, value: V) {
        self.new.insert(Key::from(key), Some(value));
    }

    pub fn remove(&mut self, key: &str) {
        self.new.insert(Key::from(key), None);
    }

    /// The entries from this key on. A value is an entry's number, or a new one.
    fn merged<'a>(&'a self, from: &str) -> impl Iterator<Item = (&'a str, Result<usize, &'a V>)> + use<'a, V> {
        let name = |at| std::str::from_utf8(self.key(&self.entries[at])).expect("keys are text");
        let mut old = (self.place(from)..self.entries.len()).map(move |at| (name(at), at)).peekable();
        let mut new = self.new.range(Key::from(from)..).peekable();
        from_fn(move || {
            loop {
                let next = new.peek().map(|(key, _)| key.1.as_str());
                if let Some((key, at)) = old.next_if(|(key, _)| next.is_none_or(|next| *key < next)) {
                    return Some((key, Ok(at)));
                }
                let (key, value) = new.next()?;
                old.next_if(|(old, _)| *old == key.1);
                if let Some(value) = value {
                    return Some((key.1.as_str(), Err(value)));
                }
            }
        })
    }

    /// What has a key that isn't before this one, in order.
    pub fn from<'a>(&'a self, key: &str) -> impl Iterator<Item = (&'a str, V)> + use<'a, V> {
        self.merged(key).map(|(key, value)| (key, value.map_or_else(V::clone, |at| self.read(at))))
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
