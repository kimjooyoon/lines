//! What is known of a document, saved for the next process.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Error, ErrorKind, Read as _, Result, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sha2::digest::common::hazmat::SerializableState;
use sha2::{Digest, Sha256};

use crate::array::{self, Array, Part, Saved};
use crate::sign::{self, Keys};
use crate::store::{Read, State};
use crate::{Document, Text};

/// How many snapshots are kept.
const KEPT: usize = 64;

/// How many bytes they have together, at most, but for the newest two: a market has two documents.
const BYTES: u64 = 1 << 28;

/// How many notes are kept. Whoever loses one is told again what they know.
const NOTES: usize = if cfg!(test) { 3 } else { 1000 };

/// What tells one way to read a document from another.
pub fn code<D: Document>() -> Result<String> {
    if !D::SOURCE.is_empty() {
        return Ok(format!("{} {}", D::SOURCE, env!("SOURCE")));
    }
    let program = std::env::current_exe()?;
    let about = fs::metadata(&program)?;
    Ok(format!("{:?}", (program, about.len(), about.modified()?, about.ino())))
}

/// The name has the code in it, so that a program never reads what came from another way to read a document.
fn path<D: Document>(folder: &Path, document: &str) -> Result<PathBuf> {
    let code = code::<D>()?;
    // (two languages may read the same file)
    let language = std::any::type_name::<D>();
    let hash = Sha256::digest(format!("{language} {code} {:?}", fs::canonicalize(document)?));
    Ok(folder.join(format!("{}.lines", sign::to_hex(&hash))))
}

/// Saves what is known. If `name` is `None`, the file has no name, and is gone with the arrays.
/// The arrays then go on from what was saved, and the memory for it is free.
/// If it can't be saved, it stays in memory. After an error, the arrays are of no use.
pub fn save<D: Document>(folder: &Path, name: Option<&str>, state: &mut State<D>, initial: bool) -> Result<()> {
    let draft = folder.join(format!("{}-{:?}.draft", std::process::id(), std::thread::current().id()));
    _ = DirBuilder::new().recursive(true).mode(0o700).create(folder);
    // (a copy shares with the old file what stays the same, if the file system can do that)
    let Ok(file) = write(&draft, state, initial) else {
        _ = fs::remove_file(&draft);
        return Ok(());
    };
    if let Some(name) = name {
        if settle(&file).and_then(|()| fs::rename(&draft, path::<D>(folder, name)?)).is_err() {
            _ = fs::remove_file(&draft);
            return Ok(());
        }
        _ = tidy(folder, BYTES);
    } else {
        _ = fs::remove_file(&draft);
    }
    state.saved = Some(array::open(&mut with(&mut state.document, &mut Array::default()), file)?);
    Ok(())
}

/// Has the content on the disk before whatever is written later, such as the name of the file. If the power fails, the
/// snapshot may be gone, which costs only time, but a name never stands for a part of one. To wait until the disk has
/// really kept it takes macOS ten times as long as to write it.
fn settle(file: &File) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: The file is open as long as this runs, and this call has no other argument.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } == 0 {
            return Ok(());
        }
    }
    // (other systems, and disks that know no such order)
    file.sync_data()
}

fn with<'a, D: Document>(document: &'a mut D, rest: &'a mut Array<u8>) -> Vec<&'a mut dyn Part> {
    let mut parts = document.parts();
    parts.push(rest);
    parts
}

/// Writes all to a new file, or what is new to a copy of the old one, if there is one.
fn write<D: Document>(draft: &Path, state: &mut State<D>, initial: bool) -> Result<File> {
    let State { document, stamp, read, saved } = state;
    let time = stamp.1.duration_since(SystemTime::UNIX_EPOCH).map_err(Error::other)?;
    let hash = sign::to_hex(&read.hash.serialize());
    let Read { length, lines, .. } = read;
    let rest = format!("{} {} {length} {lines} {hash}\n{}", stamp.0, time.as_nanos(), read.keys.save());
    let mut bytes = Array::default();
    bytes.extend(rest.as_bytes());
    let mut parts = with(document, &mut bytes);

    let reusable = saved.as_ref().filter(|old| !initial && old.can_reuse(&parts));
    let mut write_parts = |copy: Option<&Saved>| -> Result<File> {
        _ = fs::remove_file(draft);
        if let Some(Saved { file, .. }) = copy {
            // Its name may belong to a newer snapshot.
            let mut file = file;
            file.rewind()?;
            fs::copy(format!("/dev/fd/{}", file.as_raw_fd()), draft)?;
        }
        let file = OpenOptions::new().read(true).write(true).create_new(copy.is_none()).mode(0o600).open(draft)?;
        if initial {
            array::save_initial(&mut parts, &file)?;
        } else {
            array::save(&mut parts, &file, copy)?;
        }
        Ok(file)
    };
    if let Some(old) = reusable
        && let Ok(file) = write_parts(Some(old))
    {
        return Ok(file);
    }
    write_parts(None)
}

/// Says that a document with this stamp still starts with what the snapshot has read, so that the next process needn't
/// read all of it to know. Whoever says so holds a lock on the document. If it can't be said, it isn't known.
pub fn vouch<D: Document>(folder: &Path, name: &str, stamp: (u64, SystemTime), start: &str) {
    if let Ok(path) = path::<D>(folder, name) {
        replace(&path.with_extension("start"), &format!("{stamp:?} {start}"));
    }
}

/// Others find the old text or the new one, and never a part.
fn replace(path: &Path, text: &str) {
    let draft = path.with_extension(format!("{}-{:?}.draft", std::process::id(), std::thread::current().id()));
    let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&draft);
    let written = file.and_then(|mut file| file.write_all(text.as_bytes())).and_then(|()| fs::rename(&draft, path));
    if written.is_err() {
        _ = fs::remove_file(&draft);
    }
}

/// (any version of a program can read a note)
fn note(folder: &Path, document: &str, name: &str) -> Result<PathBuf> {
    let hash = Sha256::digest(format!("{:?} {name:?}", fs::canonicalize(document)?));
    Ok(folder.join(format!("{}.note", sign::to_hex(&hash))))
}

pub fn remember(folder: &Path, document: &str, name: &str, text: &str) {
    _ = DirBuilder::new().recursive(true).mode(0o700).create(folder);
    if let Ok(path) = note(folder, document, name) {
        replace(&path, text);
    }
}

pub fn remembered(folder: &Path, document: &str, name: &str) -> Result<String> {
    fs::read_to_string(note(folder, document, name)?)
}

pub fn is_vouched<D: Document>(folder: &Path, name: &str, stamp: (u64, SystemTime), start: &str) -> bool {
    let said = path::<D>(folder, name).and_then(|path| fs::read_to_string(path.with_extension("start")));
    said.is_ok_and(|said| said == format!("{stamp:?} {start}"))
}

/// Waits until nobody else has this for the document. It ends with the file, and so with the process.
pub fn alone(folder: &Path, document: &str) -> Result<File> {
    _ = DirBuilder::new().recursive(true).mode(0o700).create(folder);
    let path = note(folder, document, "alone")?.with_extension("lock");
    let file = OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(path)?;
    file.lock()?;
    Ok(file)
}

/// What was saved of this document, if anything was.
pub fn open<D: Document>(folder: &Path, name: &str) -> Result<State<D>> {
    let file = File::open(path::<D>(folder, name)?)?;
    let mut document = D::new(Text::File(File::open(name)?));
    let mut rest = Array::default();
    let saved = Some(array::open(&mut with(&mut document, &mut rest), file)?);
    let mut text = String::new();
    rest.slice(0..rest.len()).read_to_string(&mut text)?;
    let (stamp, read) = parse(&text).ok_or(ErrorKind::InvalidData)?;
    Ok(State { document, stamp, read, saved })
}

fn parse(text: &str) -> Option<((u64, SystemTime), Read)> {
    let (first, keys) = text.split_once('\n')?;
    let words: Vec<&str> = first.split(' ').collect();
    let [size, time, length, lines, hash] = words[..] else { return None };
    let time = SystemTime::UNIX_EPOCH + Duration::from_nanos(time.parse().ok()?);
    let hash = Sha256::deserialize(&sign::from_hex::<{ 8 * 4 + 8 + 64 }>(hash)?.into()).ok()?;
    let (length, lines) = (length.parse().ok()?, lines.parse().ok()?);
    Some(((size.parse().ok()?, time), Read { keys: Keys::open(keys)?, length, lines, hash }))
}

/// Deletes the oldest snapshots and notes, if there are too many, or the snapshots are too large.
fn tidy(folder: &Path, limit: u64) -> Result<()> {
    let files: Vec<PathBuf> = fs::read_dir(folder)?.flatten().map(|entry| entry.path()).collect();
    let newest = |ends: &[&str], prefer_reads: bool| {
        let is_one = |path: &&PathBuf| path.extension().is_some_and(|there| ends.iter().any(|end| there == *end));
        let about = |path: &PathBuf| {
            let meta = fs::metadata(path).ok()?;
            let written = meta.modified().ok()?;
            let used = if prefer_reads { meta.accessed().unwrap_or(written).max(written) } else { written };
            Some((written, used, meta.blocks() * 512, path.clone()))
        };
        let mut all: Vec<_> = files.iter().filter(is_one).filter_map(about).collect();
        all.sort();
        // Always protect the last two publications. Access time is only
        // a hint for the rest. No explicit writes on a cache hit.
        if prefer_reads && all.len() > 2 {
            let end = all.len() - 2;
            all[..end].sort_by_key(|entry| entry.1);
        }
        all.into_iter().rev().enumerate()
    };
    let mut bytes = 0;
    for (number, (_, _, length, path)) in newest(&["lines", "draft"], true) {
        bytes += length;
        if number >= KEPT || number >= 2 && bytes > limit {
            _ = fs::remove_file(&path);
            _ = fs::remove_file(path.with_extension("start"));
        }
    }
    newest(&["note", "lock"], false).skip(NOTES).for_each(|(_, (.., path))| _ = fs::remove_file(path));
    Ok(())
}

#[cfg(test)]
#[test]
fn old_snapshots_make_room() {
    let folder = std::env::temp_dir().join(format!("tidy-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    for n in 0..5 {
        let file = File::create(folder.join(format!("{n}.lines"))).unwrap();
        (&file).write_all(&[1; 1 << 14]).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(n)).unwrap();
    }
    let left = |limit| {
        tidy(&folder, limit).unwrap();
        let mut names: Vec<_> = fs::read_dir(&folder).unwrap().map(|file| file.unwrap().file_name()).collect();
        names.sort();
        names
    };
    assert_eq!(left(5 << 14).len(), 5);
    assert_eq!(left((4 << 14) - 1), ["2.lines", "3.lines", "4.lines"]);
    assert_eq!(left(0), ["3.lines", "4.lines"]);
    // Notes don't count, but only the newest stay.
    for (seconds, name) in ["d", "a", "c", "b"].into_iter().enumerate() {
        let file = File::create(folder.join(name).with_extension("note")).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds as u64)).unwrap();
    }
    assert_eq!(left(0), ["3.lines", "4.lines", "a.note", "b.note", "c.note"]);
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn recent_reads_survive_a_scan_without_displacing_the_two_latest_writes() -> Result<()> {
    use std::fs::FileTimes;
    let folder = std::env::temp_dir().join(format!("recent-{}", std::process::id()));
    fs::create_dir_all(&folder)?;
    let time = |s| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
    let mut limit = 0;
    for i in 0..5 {
        let file = File::create(folder.join(format!("{i}.lines")))?;
        (&file).write_all(&[1; 16384])?;
        let read = if i == 0 { 10 } else { i };
        file.set_times(FileTimes::new().set_modified(time(i)).set_accessed(time(read)))?;
        if matches!(i, 0 | 3 | 4) {
            limit += file.metadata()?.blocks() * 512;
        }
    }
    tidy(&folder, limit)?;
    for i in 0..5 {
        assert_eq!(folder.join(format!("{i}.lines")).exists(), matches!(i, 0 | 3 | 4));
    }
    fs::remove_dir_all(folder)
}
