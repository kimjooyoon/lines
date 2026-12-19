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
    before: [u32; 2],
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Group {
    start: u64,
    length: u32,
    last: u32,
}

/// Things with a key and two groups.
pub struct Log<T> {
    bytes: Array<u8>,
    entries: Array<Entry>,
    keys: Table,
    /// For each of the two kinds of groups.
    groups: [(Array<Group>, Table); 2],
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

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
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
    pub fn push(&mut self, key: &str, groups: [&str; 2], thing: &T) -> Result<(), String> {
        let thing = postcard::to_stdvec(thing).map_err(|e| e.to_string())?;
        let (number, mut before) = (self.len() as u32, [NONE; 2]);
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
        self.entries.push(Entry { start, key: key.len() as u32, thing: thing.len() as u32, before });
        Ok(())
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
        Some(self.entry(self.find(key)?)?.1)
    }

    fn entry(&self, number: u32) -> Option<(String, T)> {
        let Entry { start, key, thing, .. } = self.entries[number as usize];
        let name = String::from_utf8(self.read(start, key).to_vec()).ok()?;
        Some((name, postcard::from_bytes(self.read(start + u64::from(key), thing)).ok()?))
    }

    /// Everything, in the order in which it came.
    pub fn all(&self) -> impl Iterator<Item = (String, T)> {
        (0..self.len() as u32).filter_map(|number| self.entry(number))
    }

    /// What is in the first or the second group of this name, the last one first.
    pub fn of(&self, kind: usize, name: &str) -> impl Iterator<Item = (String, T)> {
        let last = self.group(kind, name).map_or(NONE, |group| self.groups[kind].0[group as usize].last);
        let is_one = |number: &u32| *number != NONE;
        let before = move |number: &u32| Some(self.entries[*number as usize].before[kind]).filter(is_one);
        std::iter::successors(Some(last).filter(is_one), before).filter_map(|number| self.entry(number))
    }
}
