use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Error, ErrorKind, Read as _, Result, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, SystemTime};

use sha2::digest::common::hazmat::SerializableState;
use sha2::{Digest, Sha256};

use crate::array::{self, Array, Part, Saved};
use crate::sign::{self, Keys};
use crate::store::{Read, State};
use crate::{Document, Text};

const KEPT: usize = 64;

const BYTES: u64 = 1 << 28;

const NOTES: usize = 1000;

pub fn code<D: Document>() -> Result<String> {
    if !D::SOURCE.is_empty() {
        return Ok(format!("{} {}", D::SOURCE, env!("SOURCE")));
    }
    let program = std::env::current_exe()?;
    let about = fs::metadata(&program)?;
    Ok(format!("{:?}", (program, about.len(), about.modified()?, about.ino())))
}

fn path<D: Document>(folder: &Path, document: &str) -> Result<PathBuf> {
    let code = code::<D>()?;
    let language = std::any::type_name::<D>();
    let hash = Sha256::digest(format!("{language} {code} {:?}", fs::canonicalize(document)?));
    Ok(folder.join(format!("{}.lines", sign::to_hex(&hash))))
}

pub fn save<D: Document>(folder: &Path, name: Option<&str>, state: &mut State<D>, initial: bool) -> Result<()> {
    let draft = folder.join(format!("{}-{:?}.draft", std::process::id(), std::thread::current().id()));
    _ = DirBuilder::new().recursive(true).mode(0o700).create(folder);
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

/// After lines that it has were taken out of the document again.
pub fn discard<D: Document>(folder: &Path, name: &str) {
    _ = path::<D>(folder, name).and_then(fs::remove_file);
}

fn settle(file: &File) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } == 0 {
            return Ok(());
        }
    }
    file.sync_data()
}

fn with<'a, D: Document>(document: &'a mut D, rest: &'a mut Array<u8>) -> Vec<&'a mut dyn Part> {
    let mut parts = document.parts();
    parts.push(rest);
    parts
}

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

fn evidence(stamp: (u64, SystemTime), start: &str) -> [u8; 32] {
    Sha256::digest(format!("{stamp:?} {start}")).into()
}

pub fn vouch<D: Document>(folder: &Path, name: &str, stamp: (u64, SystemTime), start: &str, slot: &mut Option<File>) {
    let bytes = evidence(stamp, start);
    let Ok(path) = path::<D>(folder, name) else { return };
    let path = path.with_extension("start");
    if let Some(file) = slot
        && let Ok(m) = file.metadata()
        && m.nlink() == 1
        && m.len() == bytes.len() as u64
        && fs::symlink_metadata(&path).is_ok_and(|p| p.dev() == m.dev() && p.ino() == m.ino())
        && file.write_all_at(&bytes, 0).is_ok()
    {
        return;
    }
    *slot = replace(&path, &bytes);
}

fn replace(path: &Path, bytes: &[u8]) -> Option<File> {
    let draft = path.with_extension(format!("{}-{:?}.draft", std::process::id(), std::thread::current().id()));
    let file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&draft);
    if let Ok(mut file) = file
        && file.write_all(bytes).is_ok()
        && fs::rename(&draft, path).is_ok()
    {
        return Some(file);
    }
    _ = fs::remove_file(&draft);
    None
}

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
    // Shared by all who write notes: a tidy removes none while one may be put in its place.
    let _writing = File::open(folder).and_then(|folder| folder.lock_shared().map(|()| folder));
    let lost = AtomicUsize::new(0);
    let write = |(name, text): (&str, S)| {
        if replace(&path(folder, name), text.as_ref().as_bytes()).is_none() {
            lost.fetch_add(1, Relaxed);
        }
    };
    if notes.len() < 32 {
        notes.for_each(write);
    } else {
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
    let lost = lost.into_inner();
    if lost > 0 {
        crate::warn("notes_lost", &folder.display().to_string(), lost);
    }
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

/// Locks the file that is in the folder. A tidy may remove it between opening and locking,
/// and a lock on a removed file keeps nobody out.
fn locked<T>(folder: &Path, document: &str, purpose: &str, take: impl Fn(&File) -> Result<T>) -> Result<(File, T)> {
    loop {
        let file = lock_file(folder, document, purpose)?;
        let taken = take(&file)?;
        if file.metadata()?.nlink() > 0 {
            return Ok((file, taken));
        }
    }
}

pub fn lead_refresh(folder: &Path, document: &str) -> Result<Option<File>> {
    let (file, leads) = locked(folder, document, "alone", |file| match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => file.lock_shared().map(|()| false),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    })?;
    Ok(leads.then_some(file))
}

pub fn verify_prefix(folder: &Path, document: &str) -> Result<File> {
    Ok(locked(folder, document, "prefix", File::lock)?.0)
}

pub fn alone(folder: &Path, document: &str) -> Result<File> {
    Ok(locked(folder, document, "alone", File::lock)?.0)
}

pub fn open<D: Document>(folder: &Path, name: &str) -> Result<State<D>> {
    open_with(folder, name, || File::open(name))
}

pub fn open_with<D: Document>(folder: &Path, name: &str, source: impl FnOnce() -> Result<File>) -> Result<State<D>> {
    let file = File::open(path::<D>(folder, name)?)?;
    let mut document = D::new(Text::File(source()?));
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

pub(crate) fn order<T: Ord>(all: &mut [(SystemTime, SystemTime, u64, T)], now: SystemTime) {
    all.sort();
    if all.len() > 2 {
        let end = all.len() - 2;
        let (written, last, ..) = all[end];
        let candidates = &mut all[..end];
        let scan = now.duration_since(written).is_ok_and(|age| age <= Duration::from_secs(60))
            && scanning(candidates.iter().map(|entry| entry.1), written, last);
        let cutoff = if scan { now } else { written };
        candidates.sort_by_key(|entry| priority(entry.1, cutoff, now));
    }
}

pub(crate) fn keeps(kept: usize, length: u64, left: u64) -> bool {
    kept < KEPT && (kept < 2 || length <= left)
}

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

fn abandoned(draft: &Path) -> bool {
    let written = fs::metadata(draft).and_then(|about| about.modified());
    let old = written.is_ok_and(|at| at.elapsed().is_ok_and(|age| age > Duration::from_secs(60)));
    let name = draft.file_stem().and_then(|name| name.to_str());
    let owner = name.and_then(|name| name.rsplit('.').next()?.split('-').next()?.parse().ok());
    old && owner.is_none_or(|owner: libc::pid_t| {
        owner <= 0 || unsafe { libc::kill(owner, 0) } != 0 && Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    })
}

/// Removes a lock only while holding it, so nobody else does. Those who open it before it is gone
/// see that in [`locked`].
fn remove_unheld(lock: &Path) {
    if let Ok(file) = File::open(lock)
        && file.try_lock().is_ok()
        && file.metadata().is_ok_and(|about| about.nlink() > 0)
    {
        _ = fs::remove_file(lock);
    }
}

pub(crate) fn tidy(folder: &Path, limit: u64) -> Result<()> {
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
        if prefer_reads {
            order(&mut all, SystemTime::now());
        } else {
            all.sort();
        }
        all.into_iter().rev()
    };
    for draft in files.iter().filter(|path| path.extension().is_some_and(|end| end == "draft")) {
        if abandoned(draft) {
            _ = fs::remove_file(draft);
        }
    }
    let (mut bytes, mut kept) = (0u64, 0);
    for (_, _, length, path) in newest(&["lines"], true) {
        if !keeps(kept, length, limit.saturating_sub(bytes)) {
            _ = fs::remove_file(path);
            _ = fs::remove_file(path.with_extension("start"));
        } else {
            bytes = bytes.saturating_add(length);
            kept += 1;
        }
    }
    let mut extra = limit.min(BYTES) / 16;
    // Not waited for: while notes are being written, a later tidy removes them.
    let mut no_writer = None;
    for (index, (written, _, length, path)) in newest(&["note", "lock"], false).enumerate() {
        if keep_note::<PROTECTED>(index, length, &mut extra) {
            continue;
        }
        if path.extension().is_some_and(|end| end == "lock") {
            remove_unheld(path);
        } else if no_writer
            .get_or_insert_with(|| File::open(folder).ok().filter(|folder| folder.try_lock().is_ok()))
            .is_some()
            && fs::metadata(path).and_then(|about| about.modified()).is_ok_and(|now| now == written)
        {
            _ = fs::remove_file(path);
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn writers_beside_tidy_lose_no_note() {
    use std::sync::atomic::AtomicBool;
    const CHILD: &str = "LINES_TEST_TIDY";
    if let Some(folder) = std::env::var_os(CHILD).map(PathBuf::from) {
        while folder.join("document").exists() {
            _ = tidy(&folder, BYTES);
        }
        return;
    }
    let mut failed = 0;
    for processes in [1, 2] {
        let folder = std::env::temp_dir().join(format!("beside-{processes}-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let document = folder.join("document");
        fs::write(&document, "").unwrap();
        let document = document.to_str().unwrap();
        let snapshot = |n: usize| fs::write(folder.join(format!("{}.lines", n % KEPT)), [1; 8]).unwrap();
        (0..KEPT).for_each(snapshot);
        let mut child = (processes == 2).then(|| {
            let mut test = std::process::Command::new(std::env::current_exe().unwrap());
            test.args(["--exact", "snapshot::writers_beside_tidy_lose_no_note"]).env(CHILD, &folder);
            test.stdout(std::process::Stdio::null()).spawn().unwrap()
        });
        let (done, lost) = (AtomicBool::new(false), AtomicUsize::new(0));
        let note = "told".repeat(1 << 14);
        std::thread::scope(|scope| {
            for _ in 0..if child.is_none() { 4 } else { 0 } {
                scope.spawn(|| {
                    while !done.load(Relaxed) {
                        _ = tidy(&folder, BYTES);
                    }
                });
            }
            let writers: Vec<_> = (0..8)
                .map(|writer| {
                    let (folder, lost, snapshot, note) = (&folder, &lost, &snapshot, &note);
                    scope.spawn(move || {
                        for round in 0..250 {
                            let name = format!("{writer}-{round}");
                            snapshot(round);
                            remember_many(folder, document, std::iter::once((name.as_str(), note)));
                            if note_reader(Some(folder.clone()), document)(&name) != *note {
                                lost.fetch_add(1, Relaxed);
                            }
                        }
                    })
                })
                .collect();
            let joined: Vec<_> = writers.into_iter().map(|writer| writer.join()).collect();
            done.store(true, Relaxed);
            joined.into_iter().for_each(|writer| writer.unwrap());
        });
        fs::remove_file(document).unwrap();
        if let Some(child) = &mut child {
            assert!(child.wait().unwrap().success());
        }
        fs::remove_dir_all(folder).unwrap();
        let lost = lost.into_inner();
        eprintln!("lost {lost} of 2000 notes with {processes} process(es)");
        failed += lost;
    }
    assert_eq!(failed, 0);
}

#[cfg(test)]
const ROLE: &str = "LINES_TEST_ROLE";

#[cfg(test)]
const FOLDER: &str = "LINES_TEST_FOLDER";

#[cfg(test)]
fn role(test: &str, role: &str, folder: &Path) -> std::process::Child {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", &format!("snapshot::{test}")]).env(ROLE, role).env(FOLDER, folder);
    command.stdout(std::process::Stdio::null()).spawn().unwrap()
}

#[cfg(test)]
#[test]
fn tidy_beside_other_processes_never_lets_two_hold_a_lock() {
    const TEST: &str = "tidy_beside_other_processes_never_lets_two_hold_a_lock";
    if let (Ok(part), Some(folder)) = (std::env::var(ROLE), std::env::var_os(FOLDER).map(PathBuf::from)) {
        let document = folder.join("document");
        if part == "tidy" {
            while document.exists() {
                _ = trim::<0>(&folder, 0);
            }
            return;
        }
        let document = document.to_str().unwrap();
        let mut together = 0;
        for _ in 0..1000 {
            let held = if part == "leader" {
                lead_refresh(&folder, document).unwrap()
            } else {
                Some(alone(&folder, document).unwrap())
            };
            if held.is_some() {
                let inside = folder.join("inside");
                if File::create_new(&inside).is_ok() {
                    std::thread::sleep(Duration::from_micros(100));
                    _ = fs::remove_file(inside);
                } else {
                    together += 1;
                }
            }
        }
        assert_eq!(together, 0, "times two processes held the lock at once");
        return;
    }
    let folder = std::env::temp_dir().join(format!("held-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let document = folder.join("document");
    fs::write(&document, "").unwrap();
    let path = document.to_str().unwrap();
    let held = [alone(&folder, path).unwrap(), verify_prefix(&folder, path).unwrap()];
    let locks = || {
        let all = fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().path());
        all.filter(|path| path.extension().is_some_and(|end| end == "lock")).count()
    };
    trim::<0>(&folder, 0).unwrap();
    assert_eq!(locks(), 2, "a held lock was removed");
    drop(held);
    // Another test's child has our open files until its program starts, and holds the locks that long.
    let gone = (0..1000).any(|_| {
        trim::<0>(&folder, 0).unwrap();
        std::thread::sleep(Duration::from_millis(1));
        locks() == 0
    });
    assert!(gone, "a lock nobody holds still takes room");
    let mut tidying = [role(TEST, "tidy", &folder), role(TEST, "tidy", &folder)];
    let holding = ["alone", "alone", "leader"].map(|part| role(TEST, part, &folder));
    let held: Vec<_> = holding.into_iter().map(|mut child| child.wait().unwrap().success()).collect();
    fs::remove_file(document).unwrap();
    assert!(tidying.iter_mut().all(|child| child.wait().unwrap().success()));
    fs::remove_dir_all(folder).unwrap();
    assert_eq!(held, [true; 3]);
}

#[cfg(test)]
#[test]
fn tidy_beside_a_writer_keeps_the_note_it_has_just_rewritten() {
    const TEST: &str = "tidy_beside_a_writer_keeps_the_note_it_has_just_rewritten";
    const OTHERS: usize = 256;
    if let (Ok(_), Some(folder)) = (std::env::var(ROLE), std::env::var_os(FOLDER).map(PathBuf::from)) {
        while folder.join("document").exists() {
            _ = trim::<OTHERS>(&folder, 0);
        }
        return;
    }
    let folder = std::env::temp_dir().join(format!("rewritten-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let document = folder.join("document");
    fs::write(&document, "").unwrap();
    let path = note_paths(document.to_str().unwrap()).unwrap()(&folder, "maker");
    let written = |path: &Path, seconds| {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
        _ = File::open(path).and_then(|file| file.set_modified(at));
    };
    let mut tidying = [role(TEST, "tidy", &folder), role(TEST, "tidy", &folder)];
    let mut lost = 0;
    for round in 0..1000 {
        // Enough newer notes that the old one has to go, and the new one has not.
        for other in (0..OTHERS).map(|other| folder.join(format!("{other}.note"))) {
            if !other.exists() {
                fs::write(&other, "other").unwrap();
                written(&other, 1000);
            }
        }
        remember_many(&folder, document.to_str().unwrap(), std::iter::once(("maker", "old")));
        written(&path, 0);
        std::thread::sleep(Duration::from_micros(round % 40 * 200));
        remember_many(&folder, document.to_str().unwrap(), std::iter::once(("maker", "new")));
        // A tidy that ranked the old note may only now get to removing it.
        std::thread::sleep(Duration::from_millis(8));
        lost += usize::from(fs::read_to_string(&path).unwrap_or_default() != "new");
    }
    fs::remove_file(document).unwrap();
    assert!(tidying.iter_mut().all(|child| child.wait().unwrap().success()));
    fs::remove_dir_all(folder).unwrap();
    assert_eq!(lost, 0, "of 1000 notes just written");
}

#[cfg(test)]
#[test]
fn tidy_removes_only_old_drafts_of_dead_processes() {
    let folder = std::env::temp_dir().join(format!("drafts-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let mut gone = std::process::Command::new("true").spawn().unwrap();
    gone.wait().unwrap();
    let draft = |name: &str, pid: u32, age: u64| {
        let path = folder.join(format!("{name}{pid}-ThreadId({age}).draft"));
        let file = File::create(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(age)).unwrap();
        path
    };
    let (own, dead) = (std::process::id(), gone.id());
    for name in ["", "hash."] {
        let kept = [draft(name, own, 3600), draft(name, dead, 1)];
        let stale = draft(name, dead, 3600);
        tidy(&folder, 0).unwrap();
        assert!(kept.iter().all(|path| path.exists()), "a draft that may be in use was removed");
        assert!(!stale.exists());
    }
    let note = folder.join("left.note");
    let left = note.with_extension(format!("{own}-{:?}.draft", std::thread::current().id()));
    fs::write(&left, "half").unwrap();
    assert!(replace(&note, b"whole").is_some(), "a left draft of this name blocked the write");
    assert_eq!(fs::read(note).unwrap(), b"whole");
    fs::remove_dir_all(folder).unwrap();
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
    let mut budget = BYTES / 16;
    for index in NOTES..NOTES + 4096 {
        assert!(keep_note::<NOTES>(index, 0, &mut budget));
    }
    assert!(!keep_note::<NOTES>(NOTES + 4096, 0, &mut budget));
}
