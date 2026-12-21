//! A document in a file. Documents only grow, so what was read before is kept,
//! and only the new lines are parsed.

use std::collections::HashMap;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{BufRead, BufReader, Error, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use sha2::{Digest, Sha256};

use crate::array::{Part, Saved};
use crate::private::{MARK, Private};
use crate::sign::{self, Check, Keys};
use crate::snapshot;
use crate::{Document, Text};

/// How many signatures wait before they are verified together.
pub(crate) const CHECKS: usize = if cfg!(test) { 64 } else { 1 << 13 };

/// So many wrong lines are shown, and the rest is counted: who reads this pays for each word.
const WRONG: usize = 10;

/// How many new lines make it worth to save what is known.
const SAVED: usize = 1 << 10;

/// So does the time it took, as one line can change much: without this, everybody would do the same work again.
const SLOW: Duration = Duration::from_millis(10);

// A live reader would otherwise recheck the entire prefix after each acknowledged append.
// Keep small documents on the single publication at close.
const LIVE_PREFIX: u64 = 1 << 20;

/// A document with more bytes than this is read for the first time by one process, and the others wait for what it saves.
const LONG: u64 = if cfg!(test) { 1 << 12 } else { 1 << 17 };

// Pack pending trees before their allocations overlap a large index rebuild.
// Keep geometric growth for long replays and the existing private spill budget.
// On large files the extra passes repeatedly spill arrays and copy indexes.
// Use the original growth rate once the file exceeds four spill budgets.
fn replay_interval(saved: usize, bytes: u64) -> usize {
    let divisor = if bytes > 4 * RETAIN as u64 { 8 } else { 16 };
    (2 * SAVED).max(saved / divisor)
}

// Private packing can happen more often than publication. Keep the same
// live-reader gap even when pending trees are packed in smaller batches.
fn shared_interval(named: usize, warm: bool) -> usize {
    if warm && named >= 16 * SAVED { (named / 8).min(4 * SAVED) } else { SAVED }
}

fn publish_interval(saved: usize) -> usize {
    8192.max(saved / 4)
}

/// Upper bound on array capacity retained between private packing passes.
const RETAIN: usize = 8 << 20;

fn spill(parts: &[&mut dyn Part]) -> bool {
    parts.iter().fold(0usize, |n, p| n.saturating_add(p.pending_bytes())) > RETAIN
}

pub struct Store<D: Document> {
    file: String,
    sync: bool,
    #[cfg(test)]
    pub(crate) slow_refresh: Option<bool>,
    batch_snapshots: bool,
    /// Where the secret keys are.
    keys: PathBuf,
    /// Where snapshots are, and the line count at the last packing pass.
    cache: Option<PathBuf>,
    saved: usize,
    /// How many lines the last one for other processes has.
    named: usize,
    /// What that one has read: its hash.
    start: Option<Checkpoint>,
    // A live writer can still attest to the checkpoint preceding our own publication.
    writer_start: Option<Box<Checkpoint>>,
    state: Option<State<D>>,
    /// Last file stamp checked against this retained prefix. Covers only the prefix, never the tail.
    retained_stamp: Option<(u64, SystemTime)>,
    /// The stamp of the document after what was added here, which no other process was told of.
    added: Option<(u64, SystemTime)>,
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

/// What was read.
pub struct State<D> {
    pub document: D,
    /// The length and the time of the file before it was read.
    pub stamp: (u64, SystemTime),
    pub read: Read,
    /// The file that its arrays are from.
    pub saved: Option<Saved>,
}

#[derive(Default)]
pub struct Read {
    pub keys: Keys,
    /// How much of the file was read, in bytes and lines, and a hash of it.
    pub length: u64,
    pub lines: usize,
    pub hash: Sha256,
}

impl<D: Document> Store<D> {
    /// The keys are in `$LINES_KEYS`, or else in `~/.config/lines`; what is known of documents is
    /// saved in `$LINES_CACHE`, or else in `~/.cache/lines`.
    pub fn new(file: &str) -> Self {
        let folder = |variable: &str, default: &str| {
            let home = || PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(default);
            std::env::var_os(variable).map_or_else(home, PathBuf::from)
        };
        Self::with_keys(file, folder("LINES_KEYS", ".config/lines")).with_cache(folder("LINES_CACHE", ".cache/lines"))
    }

    fn is_slow(&self, start: Instant) -> bool {
        #[cfg(test)]
        if let Some(slow) = self.slow_refresh {
            return slow;
        }
        start.elapsed() > SLOW
    }

    /// Nothing is saved.
    pub fn with_keys(file: &str, keys: PathBuf) -> Self {
        Store {
            file: file.into(),
            sync: false,
            #[cfg(test)]
            slow_refresh: None,
            batch_snapshots: false,
            keys,
            cache: None,
            saved: 0,
            named: 0,
            start: None,
            writer_start: None,
            state: None,
            retained_stamp: None,
            added: None,
        }
    }

    /// For interactive clients that acknowledge each write without going through the CLI output queue.
    pub fn with_sync(mut self) -> Self {
        self.sync = true;
        self
    }

    /// Coalesce shared cache writes on repeated reads. Call finish_snapshot at
    /// a clean session end so the next reader need not replay the deferred tail.
    pub fn with_batched_snapshots(mut self) -> Self {
        self.batch_snapshots = true;
        self
    }

    /// Best effort only. Never wait for a writer or publish over a newer document.
    pub fn finish_snapshot(mut self) {
        if let Some(mut state) = self.state.take()
            && shared_interval(self.named, self.batch_snapshots) > SAVED
            && state.read.lines.saturating_sub(self.named) >= SAVED
            && self.cache.is_some()
            && let Ok(file) = File::open(&self.file)
            && file.try_lock_shared().is_ok()
            && file.metadata().is_ok_and(|m| stamp(&m) == state.stamp)
        {
            let _ = self.save(true, &mut state);
        }
    }

    pub fn with_cache(mut self, folder: PathBuf) -> Self {
        self.cache = Some(folder);
        self
    }

    /// The document as the file has it now.
    pub fn read(&mut self) -> Result<&D, String> {
        Ok(&self.read_state()?.document)
    }

    /// The settled document and the revision of exactly the complete lines it includes.
    pub fn read_versioned(&mut self) -> Result<(&D, String), String> {
        let state = self.read_state()?;
        Ok((&state.document, state.read.start()))
    }

    /// Resume the one revision already in memory, ignoring later appends. Never replay a missing version.
    pub fn retained(&mut self, revision: &str) -> Result<Option<&D>, String> {
        let Some(state) = self.state.as_ref() else { return Ok(None) };
        if state.read.start() != revision {
            return Ok(None);
        }
        let failed = |e: Error| format!("{}: {e}", self.file);
        let shared = File::open(&self.file).map_err(failed)?;
        shared.lock_shared().map_err(failed)?;
        let current = stamp(&shared.metadata().map_err(failed)?);
        if current != state.stamp && self.retained_stamp != Some(current) {
            // Deliveries refer to byte positions. Verify their prefix before reusing offsets.
            let text = Text::File(File::open(&self.file).map_err(failed)?);
            if !self.matches_prefix(&text, current, &state.read, false).map_err(failed)? {
                return Ok(None);
            }
            *self.state.as_mut().expect("retained state").document.text() = text;
            // Keep state.stamp unchanged so an ordinary read still notices the append.
            self.retained_stamp = Some(current);
        }
        let state = self.state.as_mut().expect("retained state");
        state.document.settle();
        Ok(Some(&state.document))
    }

    fn read_state(&mut self) -> Result<&State<D>, String> {
        let failed = |e: Error| format!("{}: {e}", self.file);
        // (an addition of many lines is seen in full or not at all)
        let shared = File::open(&self.file).map_err(failed)?;
        shared.lock_shared().map_err(failed)?;
        let mut state = self.refresh()?;
        state.document.settle();
        Ok(self.state.insert(state))
    }

    /// The same, prepared for these questions.
    pub fn ready<'a>(&mut self, questions: impl IntoIterator<Item = &'a str>) -> Result<&D, String> {
        self.read()?;
        let mut state = self.state.take().expect("it was read");
        let mut done = 0;
        for question in questions {
            done += state.document.prepare(question)?;
        }
        if done >= SAVED {
            self.save(true, &mut state)?;
        }
        Ok(&self.state.insert(state).document)
    }

    /// The document as it would be with these statements, prepared for a question. Nobody else sees it, and nothing
    /// is written.
    pub fn suppose(&mut self, question: &str, statements: &str) -> Result<D, String> {
        self.ready([question])?;
        // (the next read starts from the snapshot again)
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
                .map_err(|e| format!("statement {}: {e}", number + 1))?;
            at += line.len() as u64 + 1;
        }
        document.settle();
        document.prepare(question)?;
        Ok(document)
    }

    /// Goes on from what was read before, if the file still starts with it. If something is wrong with the lines,
    /// nothing is kept.
    fn refresh(&mut self) -> Result<State<D>, String> {
        // A retained read may already have verified the same prefix under this
        // stamp. Never transfer that evidence to a newly opened snapshot.
        let verified = self.retained_stamp.take().filter(|_| self.state.is_some());
        let file = self.file.clone();
        let failed = |e: Error| format!("{file}: {e}");
        // (the stamp is from before the text is read, so that what is written meanwhile gives another)
        let open = File::open(&file).map_err(failed)?;
        let stamp = stamp(&open.metadata().map_err(failed)?);
        let text = Text::File(open);
        // (kept until it is saved; if its owner is stopped, the next one gets it)
        let mut alone = None;
        let warm = self.batch_snapshots && self.state.is_some();
        if self.state.is_none()
            && let Some(folder) = &self.cache
        {
            self.writer_start = None;
            self.state = snapshot::open(folder, &file).ok();
            if self.state.is_none() && stamp.0 > LONG {
                alone = snapshot::alone(folder, &file).ok();
                self.state = snapshot::open(folder, &file).ok();
            }
            if let Some(State { read, .. }) = &self.state {
                (self.saved, self.named) = (read.lines, read.lines);
                // A peer may have finished the snapshot while we waited.
                // Release the replay lock before checking for a newer stamp.
                drop(alone.take());
                self.start = Some(read.checkpoint());
            }
        }
        let mut state = match self.state.take() {
            Some(state) if state.stamp == stamp => return Ok(state),
            Some(mut state)
                if verified == Some(stamp)
                    || self.matches_prefix(&text, stamp, &state.read, true).map_err(failed)? =>
            {
                // Reuse only a peer's complete refresh of this exact file version.
                // Check the old prefix first, including any privately replayed tail.
                // Small ledgers already publish after 1024 lines. A typical batch
                // of that many offers fits below the large replay threshold.
                let threshold = if shared_interval(self.named, warm) == SAVED { LONG / 2 } else { LONG };
                if warm
                    && stamp.0.saturating_sub(state.read.length) >= threshold
                    && let Some(folder) = &self.cache
                {
                    let current = || {
                        snapshot::open::<D>(folder, &file)
                            .ok()
                            .filter(|p| p.stamp == stamp && p.read.length == stamp.0 && p.read.lines > state.read.lines)
                    };
                    // Let one reader publish, then release before reconciling local watches.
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
                // (whoever can write to the file can take away its end, and every signature before that is right)
                if before.is_some() {
                    eprintln!("{file}: it doesn't go on from what was here before, so somebody changed or cut it");
                }
                self.writer_start = None;
                (self.saved, self.named, self.start) = (0, 0, None);
                State { document: D::new(text), stamp, read: Read::default(), saved: None }
            }
        };
        let start = Instant::now();
        let (mut errors, mut wrong, mut checks) = (Vec::new(), 0, Vec::new());
        let reader = Text::File(File::open(&file).map_err(failed)?);
        let interval = shared_interval(self.named, warm);
        let read = reader.raw_lines(state.read.length..u64::MAX, |at, raw| {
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
            // A warm batched reader will already pack at publication. Avoid
            // copying the same indexes halfway through that short window.
            let replay = replay_interval(self.saved, stamp.0).max(interval);
            // If publication is due, let it absorb the last 4 KiB rather
            // than rebuilding the indexes again just before EOF.
            let publishing = warm && state.read.lines.saturating_sub(self.named) >= interval;
            if state.read.lines >= self.saved + replay
                && (!publishing || stamp.0.saturating_sub(state.read.length) > 4096)
            {
                errors.extend(self.save(false, &mut state).err());
            }
        });
        read.map_err(failed)?;
        errors.extend(sign::verify(&checks).err());
        if state.read.length < stamp.0 {
            eprintln!("{file}: the last line has no end, so it doesn't count");
        }
        if wrong > WRONG {
            errors.push(format!("and {} more", wrong - WRONG));
        }
        if !errors.is_empty() {
            return Err(errors.join("\n"));
        }
        let is_slow = state.read.lines > self.named && self.is_slow(start);
        // First reads still publish a long replay for other processes. Never
        // defer an expensive refresh, even if it was caused by just one line.
        if state.read.lines.saturating_sub(self.named) >= interval || is_slow {
            self.save(true, &mut state)?;
        }
        Ok(state)
    }

    /// Does the document still start with what was read?
    fn matches_prefix(&self, text: &Text, stamp: (u64, SystemTime), read: &Read, publish: bool) -> Result<bool, Error> {
        // A peer can only attest to the shared snapshot. Check every byte
        // replayed privately since then, even when the tail has the same length.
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
                // After an external append only one reader needs to check the
                // shared prefix. Keep the lock through publication on a miss.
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
        // A historical lookup only consumes peer evidence. Keep it free of cache writes.
        if still && publish {
            self.vouch(stamp);
        }
        Ok(still)
    }

    /// Tells other processes that the document starts with what the snapshot has read. What this process knows goes on
    /// from there, and it has a lock.
    fn vouch(&self, stamp: (u64, SystemTime)) {
        if let (Some(folder), Some(start)) = (&self.cache, &self.start) {
            snapshot::vouch::<D>(folder, &self.file, stamp, &start.revision(), &mut None);
        }
    }

    /// Saves what is known, for others too, or else only to free the memory. If it can't be saved, it is
    /// known all the same.
    fn save(&mut self, for_others: bool, state: &mut State<D>) -> Result<(), String> {
        self.saved = state.read.lines;
        let parts = state.document.parts();
        if parts.is_empty() {
            return Ok(());
        }
        let Some(folder) = &self.cache else { return Ok(()) };
        // Packing maps already releases their pending trees. Only spill to a
        // temporary file when the arrays could release appreciable heap space.
        if !for_others && !spill(&parts) {
            return Ok(());
        }
        let initial = for_others && self.named == 0;
        if for_others {
            state.document.settle();
            self.named = state.read.lines;
            // Keep only a checkpoint confirmed by the current stamp. Even on a
            // hit, matches_prefix must verify every byte after this older boundary.
            if let Some(mut old) = self.start.take()
                && old.length >= LIVE_PREFIX
                && old.length < state.read.length
                && snapshot::attests::<D>(folder, &self.file, state.stamp)(&old.revision())
            {
                old.slot = None;
                self.writer_start = Some(Box::new(old));
            }
            self.start = Some(state.read.checkpoint());
        }
        let name = for_others.then_some(self.file.as_str());
        snapshot::save(folder, name, state, initial).map_err(|e| format!("{}: {e}", folder.display()))
    }

    /// Adds statements to the file, one on a line, and signs those that need it. If the document
    /// isn't right with all of them, none is added. Returns how many there were.
    pub fn add(&mut self, statements: &str) -> Result<usize, String> {
        self.append(&[statements], |_| Ok(()), |_| (), |_, _| ()).map(|(count, ())| count)
    }

    /// Check a condition against the latest settled document under the same lock as the write.
    /// The check must not open the document again. On refusal none of the lines are signed or added.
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

    /// Append only to the complete lines identified by read_versioned. Compare
    /// after taking the write lock so concurrent writers cannot both consume
    /// the same revision. Return the revision resulting from this write.
    pub fn add_at(&mut self, statements: &str, revision: &str) -> Result<String, String> {
        self.append_at(&[statements], revision, |_| (), |_, _| ()).map(|(next, ())| next)
    }

    /// Return a receipt from the settled document for exactly this write, before
    /// remapping a checkpoint. Keep the projection pure and short. It runs before I/O under
    /// the write lock and must never reopen the store. A receipt is returned only
    /// if publication succeeds. Its value cannot veto the write.
    pub fn add_at_with<R>(
        &mut self,
        statements: &str,
        revision: &str,
        project: impl FnOnce(&D) -> R,
    ) -> Result<(String, R), String> {
        self.add_parts_at_with(&[statements], revision, project)
    }

    /// Like add_at_with, but each part contains complete statements. A part
    /// boundary ends a line even when the preceding part omits its final LF.
    /// Check one revision and project one receipt across all parts in order.
    pub fn add_parts_at_with<R>(
        &mut self,
        parts: &[&str],
        revision: &str,
        project: impl FnOnce(&D) -> R,
    ) -> Result<(String, R), String> {
        self.add_parts_observed(parts, revision, |_| (), |document, _| project(document))
    }

    /// As add_parts_at_with, sampling before the first part and after each part,
    /// including empty ones. Sample only live fields, before settlement. The
    /// sampler must be pure, since later statements can still fail. Only the
    /// final projection sees all samples and the settled document.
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
        // A normal unsigned batch needs exactly these bytes. Bound the reservation
        // for untrusted input, blank lines and text that will be sealed.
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
        let failed = |e: Error| format!("{file}: {e}");
        let mut open = OpenOptions::new().read(true).append(true).create(true).open(&self.file).map_err(failed)?;
        // Two agents may write at once. The second waits, then checks against what the first wrote.
        open.lock().map_err(failed)?;
        let mut state = self.refresh()?;
        if let Err(error) = check(&mut state) {
            self.state = Some(state);
            return Err(error);
        }
        let (before, start) = (state.read.length, Instant::now());
        let mut private = Vec::new();
        // (written all at once: who is stopped before the end has added none)
        let text = std::mem::replace(state.document.text(), Text::Memory(String::new()));
        *state.document.text() = Text::Supposed(Box::new(text), before, String::with_capacity(capacity));
        let mut count = 0;
        let added = (|| {
            let mut samples = Vec::with_capacity(parts.len() + 1);
            while let Some((i, statement)) = statements.next() {
                while samples.len() <= i {
                    samples.push(sample(&state.document));
                }
                let added = Private::seal(statement).and_then(|(statement, text)| {
                    private.extend(text);
                    state.add(&self.keys, &statement, count == 0)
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
                return Err(format!("statement {}: {error}; nothing was added", number + 1));
            }
        };
        // (what somebody has begun and not ended would run into the next line)
        if open.metadata().map_err(failed)?.len() > before {
            eprintln!("{file}: the last line had no end, and is taken out");
            open.set_len(before).map_err(failed)?;
        }
        if let Err(error) = open.write_all(more.as_bytes()) {
            open.set_len(before).map_err(failed)?;
            return Err(failed(error));
        }
        // (if this fails, or the power does, a text may be lost, but is never kept without anybody knowing)
        if let Err(error) = self.private().add(&private) {
            open.set_len(before).map_err(failed)?;
            return Err(format!("{file}.private: {error}; nothing was added"));
        }
        let about = open.metadata().map_err(failed)?;
        state.stamp = stamp(&about);
        // Decide before disk latency can trigger publication. Flush the ledger before dirtying the cache.
        let publish = state.read.lines >= self.saved + publish_interval(self.saved) || self.is_slow(start);
        if self.sync {
            open.sync_data().map_err(|e| format!("written but durability uncertain: {e}"))?;
        }
        if publish {
            self.save(true, &mut state)?;
        }
        self.state = Some(state).filter(|state| state.read.length == about.len());
        self.added = self.state.as_ref().map(|state| state.stamp);
        // Both modes still hold the append lock. The hint covers the shared
        // prefix only, not the private tail or the durability of this write.
        if let (Some(folder), Some(start)) = (&self.cache, &mut self.start)
            && start.length >= LIVE_PREFIX
            && let Some(stamp) = self.added.take()
        {
            snapshot::vouch::<D>(folder, &self.file, stamp, &start.revision(), &mut start.slot);
        }
        if !self.sync {
            crate::keep_later(open);
        }
        Ok((count, receipt))
    }

    /// The length and the time of the file. It is another one after every change.
    pub fn stamp(&self) -> Result<(u64, SystemTime), String> {
        std::fs::metadata(&self.file).map(|about| stamp(&about)).map_err(|e| format!("{}: {e}", self.file))
    }

    /// Forgets what this process knows. The next read starts from the last snapshot, like another process.
    pub fn reopen(&mut self) {
        self.writer_start = None;
        (self.saved, self.named, self.start, self.state) = (0, 0, None, None);
    }

    /// Keeps a note about this document under a name, on this computer. It is lost if it can't be kept.
    pub fn remember(&self, name: &str, note: &str) {
        self.remember_many(std::iter::once((name, note)));
    }

    /// Best-effort notes for distinct names. Each replacement is independent.
    pub fn remember_many<'a, S: AsRef<str>>(&self, notes: impl ExactSizeIterator<Item = (&'a str, S)> + Send) {
        if let Some(folder) = &self.cache {
            snapshot::remember_many(folder, &self.file, notes);
        }
    }

    /// The last note under this name, or nothing.
    pub fn remembered(&self, name: &str) -> String {
        self.note_reader()(name)
    }

    /// Resolve this document once for a batch. Each call reads the current note.
    /// Obtain a new reader if the document path is redirected.
    pub fn note_reader(&self) -> impl Fn(&str) -> String + use<D> {
        snapshot::note_reader(self.cache.clone(), &self.file)
    }

    /// The texts of this document that can be forgotten.
    pub fn private(&self) -> Private {
        Private::new(&self.file)
    }

    /// Loses a private text for good. Its mark stays. In a document with keys, copies that others signed stay too,
    /// unless the admin asks. Returns how many copies went, and how many stay.
    pub fn forget(&mut self, text: &str) -> Result<(usize, usize), String> {
        let file = self.file.clone();
        let failed = |e: Error| format!("{file}: {e}");
        let open = File::open(&file).map_err(failed)?;
        open.lock().map_err(failed)?;
        let private = self.private();
        let marks = private.marks(text).map_err(failed)?;
        let others = if marks.is_empty() || !has_keys(&open) { Vec::new() } else { self.of_others(&marks)? };
        let gone = private.forget(text, |mark| !others.iter().any(|other| other == mark)).map_err(failed)?;
        Ok((gone, marks.len() - gone))
    }

    /// Those of these marks that aren't the caller's. A mark belongs to the first statement that has it: nobody knew
    /// it before, so any other one only repeats it. A mark in no statement is everybody's.
    fn of_others(&mut self, marks: &[String]) -> Result<Vec<String>, String> {
        let file = self.file.clone();
        let failed = |e: Error| format!("{file}: {e}");
        let state = self.refresh()?;
        let mut owned: HashMap<&str, Option<bool>> = marks.iter().map(|mark| (mark.as_str(), None)).collect();
        let text = Text::File(File::open(&file).map_err(failed)?);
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

    /// Gives a name a key, and the statement that says so, and whether the document has it. One without statements gets it
    /// as the first one; in others, the admin has to add it. `NAME KEY` is for a key that was made where its owner is.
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

/// Publish small writes once at close.
impl<D: Document> Drop for Store<D> {
    fn drop(&mut self) {
        // (if others went on from there, they told of it)
        if let Some(stamp) = self.added.filter(|stamp| self.stamp() == Ok(*stamp)) {
            self.vouch(stamp);
        }
    }
}

/// The length of a file and when it was changed last. Anybody can set the time of its content back, but not this one.
fn stamp(about: &Metadata) -> (u64, SystemTime) {
    (about.len(), SystemTime::UNIX_EPOCH + Duration::new(about.ctime() as u64, about.ctime_nsec() as u32))
}

/// Is the first statement a key? The rest of the document may be wrong.
fn has_keys(file: &File) -> bool {
    let lines = BufReader::new(file).split(b'\n').map_while(Result::ok);
    let mut lines = lines.map(|line| String::from_utf8_lossy(&line).into_owned());
    lines.find(|line| !sign::is_empty(line)).is_some_and(|first| sign::is_key(&first))
}

impl<D: Document> State<D> {
    /// Puts one statement at the end of the supposed text, if it can come next.
    fn add(&mut self, keys: &Path, statement: &str, first: bool) -> Result<(), String> {
        if statement.contains('\r') {
            return Err("one statement is one line".into());
        }
        if sign::split(statement).1.is_some() {
            return Err("leave the signature out; it is made here".into());
        }
        // Preserve preflight errors before signing and the reusable state on a first-line rejection.
        if (first || !D::VALIDATES_ON_ADD || self.read.keys.has_admin()) && !sign::is_key(statement) {
            self.document.check(statement)?;
        }
        let line = self.read.keys.sign(keys, statement, |s| self.document.signer(s), &self.read.hash)?;
        if let Text::Supposed(.., more) = self.document.text() {
            more.push_str(&line);
            more.push('\n');
        }
        self.read.add(&mut self.document, self.read.length, &line).map(|_| ())
    }
}

impl Read {
    fn checkpoint(&self) -> Checkpoint {
        Checkpoint { slot: None, length: self.length, hash: self.hash.clone() }
    }

    /// A hash of what was read.
    pub fn start(&self) -> String {
        sign::to_hex(&self.hash.clone().finalize())
    }

    /// Takes in a line, and gives what is still to be verified for it.
    fn add<D: Document>(&mut self, document: &mut D, at: u64, raw: &str) -> Result<Option<Check>, String> {
        self.lines += 1;
        let (statement, signature) = sign::split(raw);
        let check = self.keys.add(self.lines, statement, signature, |s| document.signer(s), &self.hash);
        self.hash.update(raw);
        self.length = at + raw.len() as u64;
        // Replay supplies a complete line (including any CRLF). Appends supply
        // the borrowed statement without the LF just written into the batch.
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
