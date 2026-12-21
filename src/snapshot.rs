//! What is known of a document, saved for the next process.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Error, ErrorKind, Read as _, Result, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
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

/// Always retain the newest notes and locks. Eviction can repeat a notification.
const NOTES: usize = 1000;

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
            let mut file = file.as_ref();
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

// Compare the complete stamp and checkpoint as one fixed-size value. A partial
// update must never pair a fresh stamp with an old checkpoint.
fn evidence(stamp: (u64, SystemTime), start: &str) -> [u8; 32] {
    Sha256::digest(format!("{stamp:?} {start}")).into()
}

/// Reuse only a handle we created. Missing or interrupted updates cost a
/// prefix check. Never open an existing cache path for writing.
pub fn vouch<D: Document>(folder: &Path, name: &str, stamp: (u64, SystemTime), start: &str, slot: &mut Option<File>) {
    let bytes = evidence(stamp, start);
    if let Some(file) = slot
        && file.metadata().is_ok_and(|m| m.nlink() == 1 && m.len() == bytes.len() as u64)
        && file.write_all_at(&bytes, 0).is_ok()
    {
        return;
    }
    *slot = path::<D>(folder, name).ok().and_then(|path| replace(&path.with_extension("start"), &bytes));
}

/// Publish a complete new file, retaining the handle for live writers.
fn replace(path: &Path, bytes: &[u8]) -> Option<File> {
    let draft = path.with_extension(format!("{}-{:?}.draft", std::process::id(), std::thread::current().id()));
    let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&draft);
    if let Ok(mut file) = file
        && file.write_all(bytes).is_ok()
        && fs::rename(&draft, path).is_ok()
    {
        return Some(file);
    }
    _ = fs::remove_file(&draft);
    None
}

/// (any version of a program can read a note)
fn note_paths(document: &str) -> Result<impl Fn(&Path, &str) -> PathBuf + use<>> {
    let document = fs::canonicalize(document)?;
    let prefix = Sha256::new_with_prefix(format!("{document:?} "));
    Ok(move |folder: &Path, name: &str| {
        let hash = prefix.clone().chain_update(format!("{name:?}")).finalize();
        folder.join(format!("{}.note", sign::to_hex(&hash)))
    })
}

#[test]
fn batched_paths_match_legacy_notes_and_locks() {
    let folder = Path::new("cache");
    let path = note_paths(".").unwrap();
    let document = fs::canonicalize(".").unwrap();
    for name in ["", "alone", "maker", "가\\\"\n"] {
        let legacy = Sha256::digest(format!("{document:?} {name:?}"));
        assert_eq!(path(folder, name), folder.join(format!("{}.note", sign::to_hex(&legacy))));
    }
}

pub fn remember_many<'a, S: AsRef<str>>(
    folder: &Path,
    document: &str,
    notes: impl ExactSizeIterator<Item = (&'a str, S)> + Send,
) {
    if notes.len() == 0 {
        return;
    }
    let Ok(path) = note_paths(document) else { return };
    _ = DirBuilder::new().recursive(true).mode(0o700).create(folder);
    let write = |(name, text): (&str, S)| {
        _ = replace(&path(folder, name), text.as_ref().as_bytes());
    };
    if notes.len() < 32 {
        return notes.for_each(write);
    }
    // Materialize at most one note per worker, even for a shared template.
    // The caller drains any work left when a helper cannot start.
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
    let queue = std::sync::Mutex::new(notes);
    let drain = || loop {
        let Some(note) = queue.lock().unwrap().next() else { break };
        write(note);
    };
    std::thread::scope(|scope| {
        for _ in 1..workers {
            _ = std::thread::Builder::new().spawn_scoped(scope, drain);
        }
        drain();
    });
}

pub fn note_reader(folder: Option<PathBuf>, document: &str) -> impl Fn(&str) -> String + use<> {
    let paths = folder.and_then(|folder| Some((folder, note_paths(document).ok()?)));
    move |name| {
        let Some((folder, path)) = &paths else { return String::new() };
        fs::read_to_string(path(folder, name)).unwrap_or_default()
    }
}

pub fn attests<D: Document>(folder: &Path, name: &str, stamp: (u64, SystemTime)) -> impl Fn(&str) -> bool + use<D> {
    let mut bytes = [0; 33];
    let read = path::<D>(folder, name).and_then(|path| File::open(path.with_extension("start"))?.read(&mut bytes));
    move |start| matches!(read, Ok(32)) && bytes[..32] == evidence(stamp, start)
}

#[cfg(test)]
pub fn is_vouched<D: Document>(folder: &Path, name: &str, stamp: (u64, SystemTime), start: &str) -> bool {
    attests::<D>(folder, name, stamp)(start)
}

fn lock_file(folder: &Path, document: &str, purpose: &str) -> Result<File> {
    DirBuilder::new().recursive(true).mode(0o700).create(folder)?;
    let path = note_paths(document)?(folder, purpose).with_extension("lock");
    OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(path)
}

/// Only the leader holds the lock through replay. If it cannot publish, all
/// waiting readers can fall back to their own replay without forming a queue.
pub fn lead_refresh(folder: &Path, document: &str) -> Result<Option<File>> {
    let file = lock_file(folder, document, "alone")?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => {
            file.lock_shared()?;
            Ok(None)
        }
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Prefix checks must not look like a replay leader to readers waiting for a fresh snapshot.
pub fn verify_prefix(folder: &Path, document: &str) -> Result<File> {
    let file = lock_file(folder, document, "prefix")?;
    file.lock()?;
    Ok(file)
}

/// Waits until nobody else has this for the document. It ends with the file, and so with the process.
pub fn alone(folder: &Path, document: &str) -> Result<File> {
    let file = lock_file(folder, document, "alone")?;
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

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Stale(SystemTime),
    Scan(std::cmp::Reverse<SystemTime>),
    Reused(SystemTime),
}

// A sequential pass just larger than the cache otherwise evicts the next
// document on every miss. Keep the start of a short scan for the next pass.
// A read after another publication takes precedence. Fall back to recency
// outside the window so a scan cannot pin abandoned documents.
fn priority(used: SystemTime, cutoff: SystemTime, now: SystemTime) -> Priority {
    let age = now.duration_since(used).unwrap_or_default();
    if age > Duration::from_secs(60) {
        Priority::Stale(used)
    } else if used > cutoff {
        Priority::Reused(used)
    } else {
        Priority::Scan(std::cmp::Reverse(used))
    }
}

// When most candidates have been read since the previous publication,
// or its immediate predecessor was read right after it in reverse order,
// prefer evicting the last visited file over the next unread one.
fn scanning(
    mut used: impl ExactSizeIterator<Item = SystemTime> + DoubleEndedIterator,
    written: SystemTime,
    last: SystemTime,
) -> bool {
    let count = used.len();
    let Some(tail) = used.next_back() else { return false };
    let seen = used.filter(|&t| t > written).count() + usize::from(tail > written);
    seen > count / 2 || (seen == 1 && tail > last && last > written)
}

/// Give small delivery notes beyond the protected set a bounded spill allowance.
/// Charge at least one block even for empty files and keep metadata scans bounded.
fn keep_note<const PROTECTED: usize>(index: usize, bytes: u64, extra: &mut u64) -> bool {
    if index < PROTECTED {
        return true;
    }
    let cost = bytes.max(4096);
    if cost > *extra {
        return false;
    }
    *extra -= cost;
    true
}

/// Trim snapshots by allocated bytes and notes by count and size.
fn tidy(folder: &Path, limit: u64) -> Result<()> {
    // Unit tests can publish into a cache shared with running agents.
    trim::<NOTES>(folder, limit)
}

fn trim<const PROTECTED: usize>(folder: &Path, limit: u64) -> Result<()> {
    let files: Vec<PathBuf> = fs::read_dir(folder)?.flatten().map(|entry| entry.path()).collect();
    let newest = |ends: &[&str], prefer_reads: bool| {
        let is_one = |path: &&PathBuf| path.extension().is_some_and(|there| ends.iter().any(|end| there == *end));
        let mut all: Vec<_> = files
            .iter()
            .filter(is_one)
            .filter_map(|path| {
                let meta = fs::metadata(path).ok()?;
                let written = meta.modified().ok()?;
                let used = if prefer_reads { meta.accessed().unwrap_or(written).max(written) } else { written };
                Some((written, used, meta.blocks() * 512, path.as_path()))
            })
            .collect();
        all.sort();
        // Always protect the last two publications. Access time is only
        // a hint for the rest. No explicit writes on a cache hit.
        if prefer_reads && all.len() > 2 {
            let end = all.len() - 2;
            let now = SystemTime::now();
            let (written, last, ..) = all[end];
            let candidates = &mut all[..end];
            let scan = now.duration_since(written).is_ok_and(|age| age <= Duration::from_secs(60))
                && scanning(candidates.iter().map(|entry| entry.1), written, last);
            let cutoff = if scan { now } else { written };
            candidates.sort_by_key(|entry| priority(entry.1, cutoff, now));
        }
        all.into_iter().rev()
    };
    let (mut bytes, mut kept) = (0u64, 0);
    for (_, _, length, path) in newest(&["lines", "draft"], true) {
        if kept >= KEPT || kept >= 2 && length > limit.saturating_sub(bytes) {
            _ = fs::remove_file(path);
            _ = fs::remove_file(path.with_extension("start"));
        } else {
            bytes = bytes.saturating_add(length);
            kept += 1;
        }
    }
    let mut extra = limit.min(BYTES) / 16;
    for (index, (_, _, length, path)) in newest(&["note", "lock"], false).enumerate() {
        if !keep_note::<PROTECTED>(index, length, &mut extra) {
            _ = fs::remove_file(path);
        }
    }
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
        trim::<3>(&folder, limit).unwrap();
        let mut names: Vec<_> = fs::read_dir(&folder).unwrap().map(|file| file.unwrap().file_name()).collect();
        names.sort();
        names
    };
    assert_eq!(left(5 << 14).len(), 5);
    assert_eq!(left((4 << 14) - 1), ["2.lines", "3.lines", "4.lines"]);
    assert_eq!(left(0), ["3.lines", "4.lines"]);
    // Without an extra budget, only the protected set stays.
    for (seconds, name) in ["d", "a", "c", "b"].into_iter().enumerate() {
        let file = File::create(folder.join(name).with_extension("note")).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds as u64)).unwrap();
    }
    tidy(&folder, 0).unwrap();
    assert!(folder.join("d.note").exists());
    assert_eq!(left(16 * 4096), ["3.lines", "4.lines", "a.note", "b.note", "c.note", "d.note"]);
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

#[test]
fn a_second_pass_reuses_the_start_of_a_scan_then_old_entries_age_out() -> Result<()> {
    use std::fs::FileTimes;
    let folder = std::env::temp_dir().join(format!("scan-{}", std::process::id()));
    fs::create_dir_all(&folder)?;
    let now = SystemTime::now();
    let time = |s| now - Duration::from_secs(s);
    let path = |i| folder.join(format!("{i}.lines"));
    let mut limit = 0;
    for i in 0..9 {
        let file = File::create(path(i))?;
        (&file).write_all(&[1; 16384])?;
        let stamp = time(10 - i);
        file.set_times(FileTimes::new().set_modified(stamp).set_accessed(stamp))?;
        if i < 8 {
            limit += file.metadata()?.blocks() * 512;
        }
    }
    tidy(&folder, limit)?;
    for i in 0..9 {
        assert_eq!(path(i).exists(), i != 6);
    }
    assert!(priority(time(61), time(2), now) < priority(time(3), time(2), now));
    assert!(priority(time(1), time(2), now) > priority(time(5), time(2), now));
    fs::remove_dir_all(folder)
}

#[test]
fn a_rejected_large_snapshot_does_not_consume_the_remaining_space() -> Result<()> {
    use std::fs::FileTimes;
    let folder = std::env::temp_dir().join(format!("leftover-{}", std::process::id()));
    fs::create_dir_all(&folder)?;
    let path = |i| folder.join(format!("{i}.lines"));
    let mut limit = 0;
    for i in 0..4 {
        let file = File::create(path(i))?;
        (&file).write_all(&vec![1; if i == 1 { 1 << 18 } else { 1 << 14 }])?;
        let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(i);
        file.set_times(FileTimes::new().set_modified(stamp).set_accessed(stamp))?;
        if i != 1 {
            limit += file.metadata()?.blocks() * 512;
        }
    }
    fs::write(path(1).with_extension("start"), "marker")?;
    tidy(&folder, limit)?;
    assert!(path(0).exists() && path(2).exists() && path(3).exists());
    assert!(!path(1).exists() && !path(1).with_extension("start").exists());
    fs::remove_dir_all(folder)
}

#[test]
fn repeated_passes_and_isolated_reads_use_different_eviction_orders() {
    let time = |s| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
    let scan = |times: &[u64], last| scanning(times.iter().copied().map(time), time(10), time(last));
    assert!(scan(&[11, 12, 13, 14, 15, 16, 7], 11));
    assert!(scan(&[1, 2, 3, 4, 5, 6, 12], 11));
    assert!(!scan(&[1, 2, 3, 4, 5, 6, 11], 11));
    assert!(!scan(&[14, 15, 3, 4, 5, 6, 7], 11));
    assert!(scan(&[13, 15, 14, 12, 5, 6, 7], 11));
    assert!(!scan(&[1, 2, 3, 4, 5, 6, 7], 10));
}

#[test]
fn extra_delivery_history_obeys_both_limits() {
    let mut extra = 8192;
    assert!(keep_note::<NOTES>(NOTES - 1, u64::MAX, &mut extra));
    assert!(!keep_note::<NOTES>(NOTES, 8193, &mut extra));
    assert!(keep_note::<NOTES>(NOTES + 1, 0, &mut extra));
    assert_eq!(extra, 4096);
    assert!(keep_note::<NOTES>(NOTES + 2, 4096, &mut extra));
    assert!(!keep_note::<NOTES>(NOTES + 3, 1, &mut extra));
    // Empty files also consume a block. Even a cache of empty notes is bounded.
    let mut budget = BYTES / 16;
    for index in NOTES..NOTES + 4096 {
        assert!(keep_note::<NOTES>(index, 0, &mut budget));
    }
    assert!(!keep_note::<NOTES>(NOTES + 4096, 0, &mut budget));
}
