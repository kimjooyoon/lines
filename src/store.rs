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
    keys: PathBuf,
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
        Self::with_keys(file, folder("LINES_KEYS", ".config/lines")).with_cache(folder("LINES_CACHE", ".cache/lines"))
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

    pub fn read(&mut self) -> Result<&D, String> {
        Ok(&self.read_state()?.document)
    }

    pub fn read_versioned(&mut self) -> Result<(&D, String), String> {
        let state = self.read_state()?;
        Ok((&state.document, state.read.start()))
    }

    pub fn retained(&mut self, revision: &str) -> Result<Option<&D>, String> {
        let Some(state) = self.state.as_ref() else { return Ok(None) };
        if state.read.start() != revision {
            return Ok(None);
        }
        let failed = |e: Error| format!("{}: {e}", self.label());
        let shared = File::open(&self.file).map_err(failed)?;
        if self.held.is_none() {
            shared.lock_shared().map_err(failed)?;
        }
        self.check_file(&shared)?;
        let current = stamp(&shared.metadata().map_err(failed)?);
        if current != state.stamp && self.retained_stamp != Some(current) {
            let text = Text::File(self.open_read()?);
            if !self.matches_prefix(&text, current, false).map_err(|e| format!("{}: {e}", self.label()))? {
                return Ok(None);
            }
            *self.state.as_mut().expect("retained state").document.text() = text;
            self.retained_stamp = Some(current);
        }
        let state = self.state.as_mut().expect("retained state");
        state.document.settle();
        Ok(Some(&state.document))
    }

    fn read_state(&mut self) -> Result<&State<D>, String> {
        let failed = |e: Error| format!("{}: {e}", self.label());
        mark!("reading");
        let shared = File::open(&self.file).map_err(failed)?;
        if self.held.is_none() {
            shared.lock_shared().map_err(failed)?;
        }
        self.check_file(&shared)?;
        mark!("read-locked");
        let state = if let Some(state) = &self.state
            && state.stamp
                == if self.guard.is_some() { stamp(&shared.metadata().map_err(failed)?) } else { self.stamp()? }
        {
            self.retained_stamp = None;
            self.state.as_mut().unwrap()
        } else {
            let current = self.refresh()?;
            self.state.insert(current)
        };
        state.document.settle();
        Ok(state)
    }

    pub fn ready<'a>(&mut self, questions: impl IntoIterator<Item = &'a str>) -> Result<&D, String> {
        Ok(&self.prepare_state(questions)?.document)
    }

    pub fn ready_versioned<'a>(
        &mut self,
        questions: impl IntoIterator<Item = &'a str>,
    ) -> Result<(&D, String), String> {
        let state = self.prepare_state(questions)?;
        Ok((&state.document, state.read.start()))
    }

    fn prepare_state<'a>(&mut self, questions: impl IntoIterator<Item = &'a str>) -> Result<&State<D>, String> {
        self.read()?;
        let mut state = self.state.take().expect("it was read");
        let mut done = 0;
        for question in questions {
            done += state.document.prepare(question)?;
        }
        if done >= SAVED {
            state = self.publish(state)?;
        }
        Ok(self.state.insert(state))
    }

    pub fn suppose(&mut self, question: &str, statements: &str) -> Result<D, String> {
        self.ready([question])?;
        let State { mut document, read, .. } = self.state.take().expect("it was read");
        let lines = || statements.lines().map(str::trim).filter(|line| !line.is_empty());
        let sealed = lines().map(|line| Ok(Private::seal(line)?.0)).collect::<Result<Vec<_>, String>>()?;
        let more: String = sealed.iter().map(|line| format!("{line}\n")).collect();
        let before = std::mem::replace(document.text(), Text::Memory(String::new()));
        *document.text() = Text::Supposed(Box::new(before), read.length, more);
        let mut at = read.length;
        for (number, line) in sealed.iter().enumerate() {
            document
                .check(line)
                .and_then(|()| document.add(at, line))
                .and_then(|()| fits::<D>(line))
                .map_err(|e| format!("statement {}: {e}", number + 1))?;
            at += line.len() as u64 + 1;
        }
        document.settle();
        document.prepare(question)?;
        Ok(document)
    }

    fn refresh(&mut self) -> Result<State<D>, String> {
        let mut state = self.follow()?;
        if let Some(mut kept) = self.kept.take()
            && state.read.hash.clone().finalize() == kept.hash.finalize()
        {
            state.document.settle();
            state.document.resume_from(&mut kept.document);
        }
        Ok(state)
    }

    /// Keeps `document` until the file is read again. Its lines after `end` are not in the file.
    fn keep(&mut self, mut document: D, hash: Sha256, end: u64, more: String) {
        let text = std::mem::replace(document.text(), Text::Memory(String::new()));
        *document.text() = Text::Supposed(Box::new(text), end, more);
        self.kept = Some(Box::new(Kept { document, hash }));
    }

    fn follow(&mut self) -> Result<State<D>, String> {
        let verified = self.retained_stamp.take().filter(|_| self.state.is_some());
        let file = self.file.clone();
        let label = if self.guard.is_some() { "log" } else { file.as_str() };
        let failed = |e: Error| format!("{label}: {e}");
        let open = self.open_read()?;
        let stamp = stamp(&open.metadata().map_err(failed)?);
        let mut alone = None;
        let warm = self.batch_snapshots && self.state.is_some();
        let guarded = self.guard.is_some();
        let snapshot = |folder: &std::path::Path, source: &File| {
            if guarded {
                snapshot::open_with::<D>(folder, &file, || source.try_clone())
            } else {
                snapshot::open::<D>(folder, &file)
            }
        };
        if self.state.is_none()
            && let Some(folder) = &self.cache
        {
            self.writer_start = None;
            self.state = snapshot(folder, &open).ok();
            if self.state.is_none() && stamp.0 > LONG {
                alone = snapshot::alone(folder, &file).ok();
                self.state = snapshot(folder, &open).ok();
            }
            if let Some(State { read, .. }) = &self.state {
                (self.saved, self.named) = (read.lines, read.lines);
                drop(alone.take());
                self.start = Some(read.checkpoint());
            }
        }
        if let Some(state) = self.state.take_if(|state| state.stamp == stamp) {
            return Ok(state);
        }
        let reader = Text::File(open.try_clone().map_err(failed)?);
        let text = Text::File(open);
        let valid = verified == Some(stamp) || self.matches_prefix(&text, stamp, true).map_err(failed)?;
        let mut state = match self.state.take() {
            Some(mut state) if valid => {
                let threshold = if shared_interval(self.named, warm) == SAVED { LONG / 2 } else { LONG };
                if warm
                    && stamp.0.saturating_sub(state.read.length) >= threshold
                    && let Some(folder) = &self.cache
                {
                    let current = || {
                        let Text::File(source) = &text else { unreachable!() };
                        snapshot(folder, source)
                            .ok()
                            .filter(|p| p.stamp == stamp && p.read.length == stamp.0 && p.read.lines > state.read.lines)
                    };
                    let peer = current().or_else(|| {
                        alone = snapshot::lead_refresh(folder, &file).ok()?;
                        current()
                    });
                    if let Some(mut peer) = peer {
                        drop(alone.take());
                        if peer.document.resume_from(&mut state.document) {
                            self.saved = peer.read.lines;
                            self.named = peer.read.lines;
                            self.writer_start = None;
                            self.start = Some(peer.read.checkpoint());
                            return Ok(peer);
                        }
                    }
                }
                *state.document.text() = text;
                State { stamp, ..state }
            }
            before => {
                if before.is_some() {
                    // It doesn't go on from what was here before: somebody changed or cut it.
                    crate::warn("rewritten", label, 1);
                }
                self.writer_start = None;
                (self.saved, self.named, self.start) = (0, 0, None);
                State { document: D::new(text), stamp, read: Read::default(), saved: None }
            }
        };
        let start = Instant::now();
        let (mut errors, mut wrong, mut checks) = (Vec::new(), 0, Vec::new());
        let interval = shared_interval(self.named, warm);
        let read = reader.raw_lines(state.read.length..stamp.0, |at, raw| {
            match state.read.add(&mut state.document, at, raw) {
                Ok(check) => checks.extend(check),
                Err(error) => {
                    wrong += 1;
                    if wrong <= WRONG {
                        errors.push(format!("line {}: {error}", state.read.lines));
                    }
                }
            }
            if checks.len() == CHECKS {
                errors.extend(sign::verify(&checks).err());
                checks.clear();
            }
            let replay = replay_interval(self.saved, stamp.0).max(interval);
            let publishing = warm && state.read.lines.saturating_sub(self.named) >= interval;
            if state.read.lines >= self.saved + replay
                && (!publishing || stamp.0.saturating_sub(state.read.length) > 4096)
            {
                errors.extend(self.save(false, &mut state).err());
            }
        });
        errors.extend(sign::verify(&checks).err());
        if let Err(error) = read {
            if errors.is_empty() {
                // What it has read are whole lines of the file, so the next call goes on after them.
                // No file has this stamp, so that call does read on.
                state.stamp = (state.read.length, SystemTime::UNIX_EPOCH);
                self.state = Some(state);
            }
            return Err(failed(error));
        }
        if state.read.length < stamp.0 {
            crate::warn("last_line_not_counted", label, 1);
        }
        if wrong > WRONG {
            errors.push(format!("and {} more", wrong - WRONG));
        }
        if !errors.is_empty() {
            return Err(errors.join("\n"));
        }
        let is_slow = state.read.lines > self.named && self.is_slow(start);
        let is_due = state.read.lines.saturating_sub(self.named) >= interval || is_slow;
        if is_due { self.publish(state) } else { Ok(state) }
    }

    fn publish(&mut self, mut state: State<D>) -> Result<State<D>, String> {
        let Err(error) = self.save(true, &mut state) else { return Ok(state) };
        // Some of its parts may be gone. One kept from before has more to say than this.
        let kept = self.kept.take();
        self.reopen();
        self.kept = kept;
        if self.kept.is_none() {
            let State { document, read, .. } = state;
            self.keep(document, read.hash, read.length, String::new());
        }
        Err(error)
    }

    fn matches_prefix(&mut self, text: &Text, stamp: (u64, SystemTime), publish: bool) -> Result<bool, Error> {
        let Some(State { read, .. }) = &self.state else { return Ok(false) };
        let mut guard = None;
        if let (Some(folder), Some(start)) = (&self.cache, &self.start)
            && start.length <= read.length
            && stamp.0 >= read.length
        {
            let revision = start.revision();
            let vouched = || {
                let attests = snapshot::attests::<D>(folder, &self.file, stamp);
                if attests(&revision) {
                    Some(start)
                } else {
                    self.writer_start.as_deref().filter(|old| old.length < start.length && attests(&old.revision()))
                }
            };
            let mut shared = vouched();
            if shared.is_none() && publish && start.length >= LIVE_PREFIX {
                guard = snapshot::verify_prefix(folder, &self.file).ok();
                shared = guard.as_ref().and_then(|_| vouched());
            }
            if let Some(start) = shared {
                drop(guard);
                return Ok(text.hash(start.hash.clone(), start.length, read.length)? == read.hash.clone().finalize());
            }
        }
        #[cfg(test)]
        crate::tests::FULL_CHECKS.set(crate::tests::FULL_CHECKS.get() + 1);
        let still = text.hash(Sha256::new(), 0, read.length)? == read.hash.clone().finalize();
        if still && publish {
            self.vouch(stamp);
        }
        Ok(still)
    }

    fn vouch(&mut self, stamp: (u64, SystemTime)) {
        if let (Some(folder), Some(start)) = (&self.cache, &mut self.start) {
            snapshot::vouch::<D>(folder, &self.file, stamp, &start.revision(), &mut start.slot);
        }
    }

    fn save(&mut self, for_others: bool, state: &mut State<D>) -> Result<(), String> {
        self.saved = state.read.lines;
        let parts = state.document.parts();
        if parts.is_empty() {
            return Ok(());
        }
        let Some(folder) = &self.cache else { return Ok(()) };
        if !for_others && !spill(&parts) {
            return Ok(());
        }
        let initial = for_others && self.named == 0;
        if for_others {
            state.document.settle();
            self.named = state.read.lines;
            if let Some(mut old) = self.start.take()
                && old.length >= self.publication_threshold()
                && old.length < state.read.length
                && snapshot::attests::<D>(folder, &self.file, state.stamp)(&old.revision())
            {
                old.slot = None;
                self.writer_start = Some(Box::new(old));
            }
            self.start = Some(state.read.checkpoint());
        }
        let name = for_others.then_some(self.file.as_str());
        snapshot::save(folder, name, state, initial).map_err(|e| {
            if self.guard.is_some() { format!("cache: {e}") } else { format!("{}: {e}", folder.display()) }
        })
    }

    pub fn add(&mut self, statements: &str) -> Result<usize, String> {
        self.append(&[statements], |_| Ok(()), |_| (), |_, _| ()).map(|(count, ())| count)
    }

    pub fn add_if(&mut self, statements: &str, check: impl FnOnce(&D) -> Result<(), String>) -> Result<usize, String> {
        self.append(
            &[statements],
            |state| {
                state.document.settle();
                check(&state.document)
            },
            |_| (),
            |_, _| (),
        )
        .map(|(count, ())| count)
    }

    pub fn add_at(&mut self, statements: &str, revision: &str) -> Result<String, String> {
        self.append_at(&[statements], revision, |_| (), |_, _| ()).map(|(next, ())| next)
    }

    pub fn add_at_with<R>(
        &mut self,
        statements: &str,
        revision: &str,
        project: impl FnOnce(&D) -> R,
    ) -> Result<(String, R), String> {
        self.add_parts_at_with(&[statements], revision, project)
    }

    pub fn add_parts_at_with<R>(
        &mut self,
        parts: &[&str],
        revision: &str,
        project: impl FnOnce(&D) -> R,
    ) -> Result<(String, R), String> {
        self.add_parts_observed(parts, revision, |_| (), |document, _| project(document))
    }

    pub fn add_parts_observed<T, R>(
        &mut self,
        parts: &[&str],
        revision: &str,
        sample: impl Fn(&D) -> T,
        project: impl FnOnce(&D, &[T]) -> R,
    ) -> Result<(String, R), String> {
        self.append_at(parts, revision, sample, |document, samples| {
            document.settle();
            project(document, samples)
        })
    }

    fn append_at<T, R>(
        &mut self,
        parts: &[&str],
        revision: &str,
        sample: impl Fn(&D) -> T,
        project: impl FnOnce(&mut D, &[T]) -> R,
    ) -> Result<(String, R), String> {
        let (_, receipt) = self.append(
            parts,
            |state| {
                if state.read.start() != revision {
                    return Err("ledger_changed: refresh before submitting another batch".into());
                }
                Ok(())
            },
            sample,
            project,
        )?;
        self.state
            .as_ref()
            .map(|state| (state.read.start(), receipt))
            .ok_or_else(|| "written but revision uncertain: refresh and reconcile".into())
    }

    fn append<T, R>(
        &mut self,
        parts: &[&str],
        check: impl FnOnce(&mut State<D>) -> Result<(), String>,
        sample: impl Fn(&D) -> T,
        project: impl FnOnce(&mut D, &[T]) -> R,
    ) -> Result<(usize, R), String> {
        let capacity =
            parts.iter().fold(0usize, |n, part| (n + part.len() + usize::from(!part.ends_with('\n'))).min(1 << 20));
        let mut statements = parts
            .iter()
            .enumerate()
            .flat_map(|(i, part)| part.lines().map(move |line| (i, line)))
            .filter(|(_, line)| !line.trim().is_empty())
            .peekable();
        if statements.peek().is_none() {
            return Err("there is nothing to add".into());
        }
        let file = self.file.clone();
        let label = if self.guard.is_some() { "log" } else { file.as_str() };
        let failed = |e: Error| format!("{label}: {e}");
        mark!("start");
        let mut open = match &self.held {
            Some(Held { file, lost: None }) if is_at(file, &self.file) => file.try_clone().map_err(failed)?,
            Some(_) => return Err(format!("{label}: the lines before have to be synced first; nothing was added")),
            None => {
                let open = OpenOptions::new()
                    .read(true)
                    .append(true)
                    .create(self.guard.is_none())
                    .open(&self.file)
                    .map_err(failed)?;
                open.lock().map_err(failed)?;
                open
            }
        };
        mark!("locked");
        self.check_file(&open)?;
        let mut state = self.refresh()?;
        if let Err(error) = check(&mut state) {
            self.state = Some(state);
            return Err(error);
        }
        mark!("refreshed");
        let (before, hash, start) = (state.read.length, state.read.hash.clone(), Instant::now());
        let mut private = Vec::new();
        let text = std::mem::replace(state.document.text(), Text::Memory(String::new()));
        *state.document.text() = Text::Supposed(Box::new(text), before, String::with_capacity(capacity));
        let mut count = 0;
        let added = (|| {
            let mut batch = sign::Batch::new(&self.keys);
            let mut samples = Vec::with_capacity(parts.len() + 1);
            while let Some((i, statement)) = statements.next() {
                while samples.len() <= i {
                    samples.push(sample(&state.document));
                }
                let added = Private::seal(statement).and_then(|(statement, text)| {
                    private.extend(text);
                    state.add(&mut batch, &statement, count == 0)
                });
                added.map_err(|error| (count, error))?;
                count += 1;
                if count == 1 {
                    state.document.prepare_append(statements.clone().map(|(_, line)| line));
                }
            }
            while samples.len() <= parts.len() {
                samples.push(sample(&state.document));
            }
            mark!("applied");
            Ok(project(&mut state.document, &samples))
        })();
        let text = std::mem::replace(state.document.text(), Text::Memory(String::new()));
        let Text::Supposed(text, _, more) = text else { unreachable!("it was put there") };
        *state.document.text() = *text;
        let receipt = match added {
            Ok(value) => value,
            Err((number, error)) => {
                if number == 0 && state.read.length == before {
                    self.state = Some(state);
                    return Err(error);
                }
                self.restore(state, hash, before, more);
                return Err(format!("statement {}: {error}; nothing was added", number + 1));
            }
        };
        mark!("projected");
        let written = (|| {
            self.check_file(&open)?;
            if open.metadata().map_err(failed)?.len() > before {
                crate::warn("last_line_taken_out", label, 1);
                open.set_len(before).map_err(failed)?;
            }
            if let Err(error) = open.write_all(more.as_bytes()) {
                open.set_len(before).map_err(failed)?;
                return Err(failed(error));
            }
            if let Err(error) = self.private().add(&private) {
                open.set_len(before).map_err(failed)?;
                return Err(format!("{label}.private: {error}; nothing was added"));
            }
            #[cfg(test)]
            let about = crate::tests::fault("fstat").and_then(|()| open.metadata());
            #[cfg(not(test))]
            let about = open.metadata();
            about.map_err(|error| self.take_back(&open, before, &private, failed(error)))
        })();
        let about = match written {
            Ok(about) => about,
            Err(error) => {
                self.restore(state, hash, before, more);
                return Err(error);
            }
        };
        mark!("written");
        state.stamp = stamp(&about);
        let publish = state.read.lines >= self.saved + publish_interval(self.saved) || self.is_slow(start);
        // A snapshot has only lines that are on the disk.
        let holds = self.holds && !publish;
        if self.sync
            && !holds
            && let Err(error) = on_disk(&open)
        {
            // The lines are in the file, so the document that has them stays.
            self.state = Some(state);
            if let Some(held) = &mut self.held {
                held.lost = Some(error.clone());
            }
            return Err(error);
        }
        mark!("synced");
        if publish && let Err(error) = self.save(true, &mut state) {
            let error = self.take_back(&open, before, &private, error);
            if let Some(folder) = &self.cache {
                snapshot::discard::<D>(folder, &self.file);
            }
            self.restore(state, hash, before, more);
            return Err(error);
        }
        self.state = Some(state).filter(|state| state.read.length == about.len());
        self.added = self.state.as_ref().map(|state| state.stamp);
        if holds {
            self.held.get_or_insert(Held { file: open, lost: None });
        } else {
            self.vouch_added();
            // Its sync was one of the whole file.
            self.held = None;
            if !self.sync {
                crate::keep_later(open);
            }
        }
        mark!("done");
        Ok((count, receipt))
    }

    fn vouch_added(&mut self) {
        let threshold = self.publication_threshold();
        if self.start.as_ref().is_some_and(|start| start.length >= threshold)
            && self.cache.is_some()
            && let Some(stamp) = self.added.take()
        {
            self.vouch(stamp);
        }
    }

    /// Takes lines out again that were written whole, before the lock lets anybody see them.
    fn take_back(&mut self, open: &File, before: u64, private: &[String], error: String) -> String {
        let mut cut = open.set_len(before).map_err(|e| e.to_string());
        if self.sync && cut.is_ok() {
            cut = on_disk(open);
            if let (Some(held), Err(error)) = (&mut self.held, &cut) {
                held.lost = Some(error.clone());
            }
        }
        match cut.and_then(|()| self.private().take_back(private).map_err(|e| e.to_string())) {
            Ok(()) => format!("{error}; nothing was added"),
            Err(more) => format!("{error}; and what was written could not be taken back: {more}"),
        }
    }

    /// After an append that failed: `failed` has lines that the file has not, so the document is made
    /// anew from the file, and takes what else `failed` kept through [`Document::resume_from`].
    fn restore(&mut self, failed: State<D>, hash: Sha256, before: u64, more: String) {
        self.reopen();
        (self.retained_stamp, self.added) = (None, None);
        self.keep(failed.document, hash, before, more);
        // If this fails too, `failed` is kept until the file can be read. If it has other lines by
        // then, nobody can tell what a reader of `failed` was told, so it is dropped.
        if let Ok(state) = self.refresh() {
            self.state = Some(state);
        }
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
        let mut owned: HashMap<&str, Option<bool>> = marks.iter().map(|mark| (mark.as_str(), None)).collect();
        let text = Text::File(self.open_read()?);
        let read = text.raw_lines(0..state.read.length, |_, raw| {
            let (statement, _) = sign::split(raw);
            for part in statement.split('~').skip(1) {
                if let Some(is_own @ None) = part.get(..MARK).and_then(|mark| owned.get_mut(mark)) {
                    *is_own = Some(state.read.keys.owns(&self.keys, statement, |s| state.document.signer(s)));
                }
            }
        });
        read.map_err(failed)?;
        self.state = Some(state);
        Ok(owned.into_iter().filter(|(_, is_own)| *is_own == Some(false)).map(|(mark, _)| mark.into()).collect())
    }

    pub fn key(&mut self, name: &str) -> Result<(String, bool), String> {
        let statement = sign::key_statement(&self.keys, name)?;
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

impl<D: Document> State<D> {
    fn add(&mut self, keys: &mut sign::Batch, statement: &str, first: bool) -> Result<(), String> {
        if statement.contains('\r') {
            return Err("one statement is one line".into());
        }
        if sign::split(statement).1.is_some() {
            return Err("leave the signature out; it is made here".into());
        }
        if (first || !D::VALIDATES_ON_ADD || self.read.keys.has_admin()) && !sign::is_key(statement) {
            self.document.check(statement)?;
        }
        let line = self.read.keys.sign(keys, statement, |s| self.document.signer(s), &self.read.hash)?;
        if let Text::Supposed(.., more) = self.document.text() {
            more.push_str(&line);
            more.push('\n');
        }
        self.read.add(&mut self.document, self.read.length, &line)?;
        fits::<D>(&line)
    }
}

impl Read {
    fn checkpoint(&self) -> Checkpoint {
        Checkpoint { slot: None, length: self.length, hash: self.hash.clone() }
    }

    pub fn start(&self) -> String {
        sign::to_hex(&self.hash.clone().finalize())
    }

    fn add<D: Document>(&mut self, document: &mut D, at: u64, raw: &str) -> Result<Option<Check>, String> {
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

#[cfg(test)]
#[test]
fn private_spill_budget_counts_reserved_capacity_across_arrays() {
    let mut first = crate::Array::from(Vec::<u64>::with_capacity(RETAIN / 8));
    let mut second = crate::Array::<u8>::default();
    let mut small = crate::Whole::<usize>::default();
    assert!(!spill(&[&mut first, &mut second, &mut small]));
    second.push(1);
    assert!(spill(&[&mut first, &mut second, &mut small]));
}

#[cfg(test)]
#[test]
fn replay_packs_before_the_writer_would_publish() {
    for (saved, replay, publish) in [
        (0, 2048, 8192),
        (16384, 2048, 8192),
        (32768, 2048, 8192),
        (32783, 2048, 8195),
        (32784, 2049, 8196),
        (65536, 4096, 16384),
        (131072, 8192, 32768),
    ] {
        let boundary = 4 * RETAIN as u64;
        assert_eq!(replay_interval(saved, boundary), replay);
        assert_eq!(replay_interval(saved, boundary + 1), 2048.max(saved / 8));
        assert_eq!(replay_interval(saved, u64::MAX), 2048.max(saved / 8));
        assert_eq!(publish_interval(saved), publish);
    }
}

#[test]
fn only_repeated_large_reads_can_coalesce_shared_snapshots() {
    for (n, interval) in [(0, 1024), (16383, 1024), (16384, 2048), (24576, 3072), (32768, 4096), (usize::MAX, 4096)] {
        assert_eq!(shared_interval(n, false), SAVED);
        assert_eq!(shared_interval(n, true), interval);
    }
}
