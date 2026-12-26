use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Error, ErrorKind, Read as _, Result, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, SystemTime};

#[path = "snapshot_retention.rs"]
mod retention;
pub(crate) use retention::tidy;
#[cfg(test)]
pub(crate) use retention::{keeps, order};
#[cfg(test)]
#[path = "snapshot_process_tests.rs"]
mod process_tests;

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
