use std::collections::HashMap;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{BufRead, BufReader, Error, Write};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use sha2::{Digest, Sha256};

use crate::array::{Part, Saved};
use crate::private::{MARK, Private};
use crate::sign::{self, Check, Keys};
use crate::snapshot;
use crate::{Document, Text};

macro_rules! mark {
    ($at:literal) => {
        #[cfg(test)]
        crate::tests::mark($at);
    };
}

#[path = "store_reading.rs"]
mod reading;
#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
#[path = "store_writing.rs"]
mod writing;

pub(crate) const CHECKS: usize = if cfg!(test) { 64 } else { 1 << 13 };

const WRONG: usize = 10;

const SAVED: usize = 1 << 10;

const SLOW: Duration = Duration::from_millis(10);

const LIVE_PREFIX: u64 = 1 << 20;

const LONG: u64 = if cfg!(test) { 1 << 12 } else { 1 << 17 };

fn replay_interval(saved: usize, bytes: u64) -> usize {
    let divisor = if bytes > 4 * RETAIN as u64 { 8 } else { 16 };
    (2 * SAVED).max(saved / divisor)
}

fn shared_interval(named: usize, warm: bool) -> usize {
    if warm && named >= 16 * SAVED { (named / 8).min(4 * SAVED) } else { SAVED }
}

fn publish_interval(saved: usize) -> usize {
    8192.max(saved / 4)
}

const RETAIN: usize = 8 << 20;

fn spill(parts: &[&mut dyn Part]) -> bool {
    parts.iter().fold(0usize, |n, p| n.saturating_add(p.pending_bytes())) > RETAIN
}

type FileGuard = dyn Fn(&File) -> Result<(), String> + Send + Sync;

pub struct Store<D: Document> {
    guard: Option<Box<FileGuard>>,
    file: String,
    sync: bool,
    #[cfg(test)]
    pub(crate) slow_refresh: Option<bool>,
    batch_snapshots: bool,
    only_marks: bool,
    keys: Option<PathBuf>,
    cache: Option<PathBuf>,
    saved: usize,
    named: usize,
    start: Option<Checkpoint>,
    writer_start: Option<Box<Checkpoint>>,
    state: Option<State<D>>,
    retained_stamp: Option<(u64, SystemTime)>,
    added: Option<(u64, SystemTime)>,
    kept: Option<Box<Kept<D>>>,
    holds: bool,
    held: Option<Held>,
}

/// Lines that are in the file and maybe not on the disk. The lock of the writer stays with them, so
/// nobody else reads them before [`Store::sync`].
struct Held {
    file: File,
    /// Why they may be lost. A later sync that succeeds says nothing of what an earlier one lost.
    lost: Option<String>,
}

/// A document that no longer says what the file does, only for what it keeps beside its lines.
struct Kept<D> {
    document: D,
    /// Of the lines that the file has to have for this to go on.
    hash: Sha256,
}

struct Checkpoint {
    slot: Option<File>,
    length: u64,
    hash: Sha256,
}

impl Checkpoint {
    fn revision(&self) -> String {
        sign::to_hex(&self.hash.clone().finalize())
    }
}

pub struct State<D> {
    pub document: D,
    pub stamp: (u64, SystemTime),
    pub read: Read,
    pub saved: Option<Saved>,
}

#[derive(Default)]
pub struct Read {
    pub keys: Keys,
    pub length: u64,
    pub lines: usize,
    pub hash: Sha256,
}

impl<D: Document> Store<D> {
    pub fn new(file: &str) -> Self {
        let folder = |variable: &str, default: &str| {
            let home = || PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(default);
            std::env::var_os(variable).map_or_else(home, PathBuf::from)
        };
        Self::with_keys(file, PathBuf::new()).without_signing().with_cache(folder("LINES_CACHE", ".cache/lines"))
    }

    fn publication_threshold(&self) -> u64 {
        if self.batch_snapshots { 1 << 17 } else { LIVE_PREFIX }
    }

    fn is_slow(&self, start: Instant) -> bool {
        #[cfg(test)]
        if let Some(slow) = self.slow_refresh {
            return slow;
        }
        start.elapsed() > SLOW
    }

    pub fn with_keys(file: &str, keys: PathBuf) -> Self {
        Self::open_store(file, cfg!(test).then_some(keys))
    }

    #[cfg(feature = "archive-fixtures")]
    pub fn with_fixture_keys(file: &str, keys: PathBuf) -> Self {
        Self::open_store(file, Some(keys))
    }

    fn open_store(file: &str, keys: Option<PathBuf>) -> Self {
        Store {
            file: file.into(),
            guard: None,
            sync: false,
            #[cfg(test)]
            slow_refresh: None,
            batch_snapshots: false,
            only_marks: false,
            keys,
            cache: None,
            saved: 0,
            named: 0,
            start: None,
            writer_start: None,
            state: None,
            retained_stamp: None,
            added: None,
            kept: None,
            holds: false,
            held: None,
        }
    }

    pub fn with_file_guard(mut self, guard: impl Fn(&File) -> Result<(), String> + Send + Sync + 'static) -> Self {
        self.reopen();
        self.retained_stamp = None;
        self.added = None;
        self.guard = Some(Box::new(guard));
        self
    }

    fn label(&self) -> &str {
        if self.guard.is_some() { "log" } else { &self.file }
    }

    fn check_file(&self, file: &File) -> Result<(), String> {
        if let Some(guard) = &self.guard {
            guard(file)?;
        }
        Ok(())
    }

    fn open_read(&self) -> Result<File, String> {
        let file = File::open(&self.file).map_err(|error| format!("{}: {error}", self.label()))?;
        self.check_file(&file)?;
        Ok(file)
    }

    pub fn with_sync(mut self) -> Self {
        self.sync = true;
        self
    }

    /// Whether the next appends of a store with sync leave their lines to one [`Store::sync`] for all.
    /// Until that says Ok, tell nobody that they are written, and open the file nowhere else in this
    /// process: its lock is held.
    pub fn hold(&mut self, holds: bool) {
        self.holds = holds && self.sync;
    }

    /// Puts what was held on the disk and lets others read it. After an error nobody knows which of
    /// the lines held since the last sync stay.
    pub fn sync(&mut self) -> Result<(), String> {
        let Some(Held { file, lost }) = self.held.take() else { return Ok(()) };
        match lost {
            Some(error) => return Err(error),
            None => on_disk(&file)?,
        }
        self.vouch_added();
        Ok(())
    }

    pub fn with_batched_snapshots(mut self) -> Self {
        self.batch_snapshots = true;
        self
    }

    /// Answers have the mark of a private text and never the text, for readers who may not see `FILE.private`.
    pub fn with_only_marks(mut self) -> Self {
        self.only_marks = true;
        self
    }

    pub fn finish_snapshot(mut self) {
        if let Some(mut state) = self.state.take()
            && shared_interval(self.named, self.batch_snapshots) > SAVED
            && state.read.lines.saturating_sub(self.named) >= SAVED
            && self.cache.is_some()
            && let Ok(file) = File::open(&self.file)
            && file.try_lock_shared().is_ok()
            && self.check_file(&file).is_ok()
            && file.metadata().is_ok_and(|m| stamp(&m) == state.stamp)
        {
            let _ = self.save(true, &mut state);
        }
    }

    pub fn with_cache(mut self, folder: PathBuf) -> Self {
        self.cache = Some(folder);
        self
    }

    pub fn stamp(&self) -> Result<(u64, SystemTime), String> {
        let about = if self.guard.is_some() { self.open_read()?.metadata() } else { std::fs::metadata(&self.file) };
        about.map(|about| stamp(&about)).map_err(|e| format!("{}: {e}", self.label()))
    }

    pub fn reopen(&mut self) {
        self.writer_start = None;
        (self.saved, self.named, self.start, self.state) = (0, 0, None, None);
        self.kept = None;
    }

    pub fn remember(&self, name: &str, note: &str) {
        self.remember_many(std::iter::once((name, note)));
    }

    pub fn remember_many<'a, S: AsRef<str>>(&self, notes: impl ExactSizeIterator<Item = (&'a str, S)> + Send) {
        if let Some(folder) = &self.cache {
            snapshot::remember_many(folder, &self.file, notes);
        }
    }

    pub fn remembered(&self, name: &str) -> String {
        self.note_reader()(name)
    }

    pub fn note_reader(&self) -> impl Fn(&str) -> String + use<D> {
        snapshot::note_reader(self.cache.clone(), &self.file)
    }

    pub fn private(&self) -> Private {
        let private = Private::new(&self.file);
        if self.only_marks { private.untold() } else { private }
    }

    pub fn forget(&mut self, text: &str) -> Result<(usize, usize), String> {
        self.sync()?;
        let file = self.file.clone();
        let label = if self.guard.is_some() { "log" } else { file.as_str() };
        let failed = |e: Error| format!("{label}: {e}");
        let open = File::open(&file).map_err(failed)?;
        open.lock().map_err(failed)?;
        self.check_file(&open)?;
        let private = self.private();
        let marks = private.marks(text).map_err(failed)?;
        let others = if marks.is_empty() || !has_keys(&open) { Vec::new() } else { self.of_others(&marks)? };
        let gone = private.forget(text, |mark| !others.iter().any(|other| other == mark)).map_err(failed)?;
        Ok((gone, marks.len() - gone))
    }

    fn of_others(&mut self, marks: &[String]) -> Result<Vec<String>, String> {
        let file = self.file.clone();
        let label = if self.guard.is_some() { "log" } else { file.as_str() };
        let failed = |e: Error| format!("{label}: {e}");
        let state = self.refresh()?;
        let keys = self.keys.as_deref().ok_or(sign::HOLD)?;
        let mut owned: HashMap<&str, Option<bool>> = marks.iter().map(|mark| (mark.as_str(), None)).collect();
        let text = Text::File(self.open_read()?);
        let read = text.raw_lines(0..state.read.length, |_, raw| {
            let (statement, _) = sign::split(raw);
            for part in statement.split('~').skip(1) {
                if let Some(is_own @ None) = part.get(..MARK).and_then(|mark| owned.get_mut(mark)) {
                    *is_own = Some(state.read.keys.owns(keys, statement, |s| state.document.signer(s)));
                }
            }
        });
        read.map_err(failed)?;
        self.state = Some(state);
        Ok(owned.into_iter().filter(|(_, is_own)| *is_own == Some(false)).map(|(mark, _)| mark.into()).collect())
    }

    pub fn key(&mut self, name: &str) -> Result<(String, bool), String> {
        let statement = sign::key_statement(self.keys.as_deref().ok_or(sign::HOLD)?, name)?;
        if std::fs::metadata(&self.file).map_or(true, |about| about.len() == 0) {
            self.add(&statement)?;
        }
        self.read()?;
        let is_there = self.state.as_ref().is_some_and(|state| state.read.keys.has(&statement));
        Ok((statement, is_there))
    }
}

impl<D: Document> Drop for Store<D> {
    fn drop(&mut self) {
        _ = self.sync();
        if let Some(stamp) = self.added.filter(|stamp| self.stamp() == Ok(*stamp)) {
            self.vouch(stamp);
        }
    }
}

fn stamp(about: &Metadata) -> (u64, SystemTime) {
    (about.len(), SystemTime::UNIX_EPOCH + Duration::new(about.ctime() as u64, about.ctime_nsec() as u32))
}

fn is_at(file: &File, path: &str) -> bool {
    let place = |about: Metadata| (about.dev(), about.ino());
    let open = file.metadata().map(place);
    open.is_ok_and(|open| std::fs::metadata(path).is_ok_and(|there| place(there) == open))
}

fn on_disk(file: &File) -> Result<(), String> {
    #[cfg(test)]
    let synced = crate::tests::synced().and_then(|()| file.sync_data());
    #[cfg(not(test))]
    let synced = file.sync_data();
    synced.map_err(|error| format!("written but durability uncertain: {error}"))
}

fn has_keys(file: &File) -> bool {
    let lines = BufReader::new(file).split(b'\n').map_while(Result::ok);
    let mut lines = lines.map(|line| String::from_utf8_lossy(&line).into_owned());
    lines.find(|line| !sign::is_empty(line)).is_some_and(|first| sign::is_key(&first))
}

/// Asked last, so that whatever is refused for another reason still says that one.
fn fits<D: Document>(line: &str) -> Result<(), String> {
    let most = D::LONGEST_LINE;
    if line.len() > most { Err(format!("line_too_long: at most {most} bytes with its signature")) } else { Ok(()) }
}

impl Read {
    fn checkpoint(&self) -> Checkpoint {
        Checkpoint { slot: None, length: self.length, hash: self.hash.clone() }
    }

    pub fn start(&self) -> String {
        sign::to_hex(&self.hash.clone().finalize())
    }

    pub(crate) fn add<D: Document>(&mut self, document: &mut D, at: u64, raw: &str) -> Result<Option<Check>, String> {
        self.lines += 1;
        let (statement, signature) = sign::split(raw);
        let check = self.keys.add(self.lines, statement, signature, |s| document.signer(s), &self.hash);
        self.hash.update(raw);
        self.length = at + raw.len() as u64;
        if !raw.ends_with('\n') {
            self.hash.update(b"\n");
            self.length += 1;
        }
        if !sign::is_key(statement) && check.is_ok() {
            document.add(at, statement)?;
        }
        check
    }
}
