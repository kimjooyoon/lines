//! What is known of a document, saved for the next process.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{BufWriter, Error, ErrorKind, Read as _, Result, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sha2::digest::common::hazmat::SerializableState;
use sha2::{Digest, Sha256};

use crate::array::{self, Array, Part};
use crate::sign::{self, Keys};
use crate::store::{Read, State};
use crate::{Document, Text};

/// How many snapshots are kept.
const KEPT: usize = 64;

/// The name has the program in it, so that a program never reads what another version wrote.
fn path(folder: &Path, document: &str) -> Result<PathBuf> {
    let program = std::env::current_exe()?;
    let about = fs::metadata(&program)?;
    let version = (program, about.len(), about.modified()?, about.ino());
    let hash = Sha256::digest(format!("{version:?} {:?}", fs::canonicalize(document)?));
    Ok(folder.join(format!("{}.lines", sign::to_hex(&hash))))
}

/// Saves what is known. If `name` is `None`, the file has no name, and is gone with the arrays.
/// The arrays then go on from what was saved, and the memory for it is free.
/// If it can't be saved, it stays in memory. After an error, the arrays are of no use.
pub fn save<D: Document>(folder: &Path, name: Option<&str>, state: &mut State<D>) -> Result<()> {
    let draft = folder.join(format!("{}-{:?}.draft", std::process::id(), std::thread::current().id()));
    _ = DirBuilder::new().recursive(true).mode(0o700).create(folder);
    _ = fs::remove_file(&draft);
    let file = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&draft);
    let Ok(file) = file else { return Ok(()) };
    let written = write(&file, state).and_then(|()| match name {
        Some(name) => file.sync_data().and_then(|()| fs::rename(&draft, path(folder, name)?)),
        None => Ok(()),
    });
    if written.is_err() || name.is_none() {
        _ = fs::remove_file(&draft);
    }
    if written.is_err() {
        return Ok(());
    }
    if name.is_some() {
        _ = tidy(folder);
    }
    array::open(&mut with(&mut state.document, &mut Array::default()), &file)
}

fn with<'a, D: Document>(document: &'a mut D, rest: &'a mut Array<u8>) -> Vec<&'a mut dyn Part> {
    let mut parts = document.parts();
    parts.push(rest);
    parts
}

fn write<D: Document>(file: &File, State { document, stamp, read }: &mut State<D>) -> Result<()> {
    let time = stamp.1.duration_since(SystemTime::UNIX_EPOCH).map_err(Error::other)?;
    let hash = sign::to_hex(&read.hash.serialize());
    let Read { length, lines, cut, .. } = read;
    let rest = format!("{} {} {length} {lines} {cut} {hash}\n{}", stamp.0, time.as_nanos(), read.keys.save());
    let mut bytes = Array::default();
    bytes.extend(rest.as_bytes());
    let mut out = BufWriter::new(file);
    array::save(&mut with(document, &mut bytes), &mut out)?;
    out.flush()
}

/// What was saved of this document, if anything was.
pub fn open<D: Document>(folder: &Path, name: &str) -> Result<State<D>> {
    let file = File::open(path(folder, name)?)?;
    let mut document = D::new(Text::File(File::open(name)?));
    let mut rest = Array::default();
    array::open(&mut with(&mut document, &mut rest), &file)?;
    let mut text = String::new();
    rest.slice(0..rest.len()).read_to_string(&mut text)?;
    let (stamp, read) = parse(&text).ok_or(ErrorKind::InvalidData)?;
    Ok(State { document, stamp, read })
}

fn parse(text: &str) -> Option<((u64, SystemTime), Read)> {
    let (first, keys) = text.split_once('\n')?;
    let words: Vec<&str> = first.split(' ').collect();
    let [size, time, length, lines, cut, hash] = words[..] else { return None };
    let time = SystemTime::UNIX_EPOCH + Duration::from_nanos(time.parse().ok()?);
    let hash = Sha256::deserialize(&sign::from_hex::<{ 8 * 4 + 8 + 64 }>(hash)?.into()).ok()?;
    let (length, lines) = (length.parse().ok()?, lines.parse().ok()?);
    Some(((size.parse().ok()?, time), Read { keys: Keys::open(keys)?, length, lines, hash, cut: cut == "true" }))
}

/// Deletes the oldest snapshots, if there are too many.
fn tidy(folder: &Path) -> Result<()> {
    let files = fs::read_dir(folder)?.flatten().map(|entry| entry.path());
    let ours = files.filter(|path| path.extension().is_some_and(|end| end == "lines" || end == "draft"));
    let mut ours: Vec<_> = ours.filter_map(|path| Some((fs::metadata(&path).ok()?.modified().ok()?, path))).collect();
    ours.sort();
    let extra = ours.len().saturating_sub(KEPT);
    ours.iter().take(extra).for_each(|(_, path)| _ = fs::remove_file(path));
    Ok(())
}
