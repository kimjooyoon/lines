//! Things that are over: each has a key of its own and belongs to groups, and none changes again.
//!
//! They stay on disk, and only those that are asked for are read. So a document can have a long history, and a question
//! takes as long as what is still going on.

use std::marker::PhantomData;

use bytemuck::{Pod, Zeroable};
use serde::{Serialize, de::DeserializeOwned};

use crate::Table;
use crate::array::{Array, Part};

const NONE: u32 = u32::MAX;

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Entry {
    start: u64,
    /// How long the key is, and then the thing.
    key: u32,
    thing: u32,
    /// The entry before this one in each group.
    before: [u32; 3],
    /// (so that no byte is left out)
    rest: u32,
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Group {
    start: u64,
    length: u32,
    last: u32,
}

/// One serialized value, ready for an infallible append to a log of the same type.
pub struct Prepared<T>(Vec<u8>, PhantomData<T>);

/// Things with a key and three groups.
pub struct Log<T> {
    bytes: Array<u8>,
    entries: Array<Entry>,
    keys: Table,
    /// For each of the three kinds of groups.
    groups: [(Array<Group>, Table); 3],
    things: PhantomData<T>,
}

impl<T> Default for Log<T> {
    fn default() -> Self {
        Log {
            bytes: Array::default(),
            entries: Array::default(),
            keys: Table::default(),
            groups: Default::default(),
            things: PhantomData,
        }
    }
}

impl<T: Serialize + DeserializeOwned> Log<T> {
    /// For [`Document::parts`](crate::Document::parts).
    pub fn parts(&mut self) -> Vec<&mut dyn Part> {
        let mut parts: Vec<&mut dyn Part> = vec![&mut self.bytes, &mut self.entries];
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

    /// The key has to be new.
    pub fn push(&mut self, key: &str, groups: [&str; 3], thing: &T) -> Result<(), String> {
        self.commit(key, groups, Self::prepare(thing)?);
        Ok(())
    }

    /// Prepare every value in a batch before changing its indexes.
    pub fn prepare(thing: &T) -> Result<Prepared<T>, String> {
        postcard::to_stdvec(thing).map(|bytes| Prepared(bytes, PhantomData)).map_err(|e| e.to_string())
    }

    /// The key has to be new, as for push.
    pub fn commit(&mut self, key: &str, groups: [&str; 3], Prepared(thing, _): Prepared<T>) {
        let (number, mut before) = (self.entries.len() as u32, [NONE; 3]);
        for (kind, name) in groups.into_iter().enumerate() {
            let group = match self.group(kind, name) {
                Some(group) => group,
                None => {
                    let start = self.write(name.as_bytes());
                    let (groups, names) = &mut self.groups[kind];
                    groups.push(Group { start, length: name.len() as u32, last: NONE });
                    names.push(name)
                }
            };
            before[kind] = std::mem::replace(&mut self.groups[kind].0[group as usize].last, number);
        }
        let start = self.write(key.as_bytes());
        self.write(&thing);
        self.keys.push(key);
        self.entries.push(Entry { start, key: key.len() as u32, thing: thing.len() as u32, before, rest: 0 });
    }

    fn group(&self, kind: usize, name: &str) -> Option<u32> {
        let (groups, names) = &self.groups[kind];
        names.find(name, |group| {
            let Group { start, length, .. } = groups[group as usize];
            self.read(start, length) == name.as_bytes()
        })
    }

    fn find(&self, key: &str) -> Option<u32> {
        self.keys.find(key, |entry| {
            let entry = self.entries[entry as usize];
            self.read(entry.start, entry.key) == key.as_bytes()
        })
    }

    pub fn has(&self, key: &str) -> bool {
        self.find(key).is_some()
    }

    pub fn get(&self, key: &str) -> Option<T> {
        self.value(self.entries[self.find(key)? as usize])
    }

    fn value(&self, Entry { start, key, thing, .. }: Entry) -> Option<T> {
        postcard::from_bytes(self.read(start + u64::from(key), thing)).ok()
    }

    fn entry(&self, number: u32) -> Option<(String, T)> {
        let entry = self.entries[number as usize];
        let name = String::from_utf8(self.read(entry.start, entry.key).to_vec()).ok()?;
        Some((name, self.value(entry)?))
    }

    /// Everything, in the order in which it came.
    pub fn all(&self) -> impl Iterator<Item = (String, T)> {
        (0..self.entries.len() as u32).filter_map(|number| self.entry(number))
    }

    /// What is in the group of this kind and name, the last one first.
    pub fn of<'a>(&'a self, kind: usize, name: &str) -> impl Iterator<Item = (String, T)> + use<'a, T> {
        let last = self.group(kind, name).map_or(NONE, |group| self.groups[kind].0[group as usize].last);
        let is_one = |number: &u32| *number != NONE;
        let before = move |number: &u32| Some(self.entries[*number as usize].before[kind]).filter(is_one);
        std::iter::successors(Some(last).filter(is_one), before).filter_map(|number| self.entry(number))
    }
}
