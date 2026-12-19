//! A document in a file. Documents only grow, so what was read before is kept,
//! and only the new lines are parsed.

use std::fs::{File, OpenOptions};
use std::io::{Error, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use crate::sign::{self, Check, Keys};
use crate::{Document, Text};

/// How many signatures wait before they are verified together.
const CHECKS: usize = 1 << 13;

pub struct Store<D> {
    file: String,
    /// Where the secret keys are.
    keys: PathBuf,
    state: Option<State<D>>,
}

/// What was read.
struct State<D> {
    document: D,
    /// The length and the time of the file before it was read.
    stamp: (u64, SystemTime),
    read: Read,
}

#[derive(Default)]
struct Read {
    keys: Keys,
    /// How much of the file was read, in bytes and lines, and a hash of it.
    length: u64,
    lines: usize,
    hash: Sha256,
    /// Is the last line without an end?
    cut: bool,
}

impl<D: Document> Store<D> {
    /// The keys are in `$LINES_KEYS`, or else in `~/.config/lines`.
    pub fn new(file: &str) -> Self {
        let home = || PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config/lines");
        Self::with_keys(file, std::env::var_os("LINES_KEYS").map_or_else(home, PathBuf::from))
    }

    pub fn with_keys(file: &str, keys: PathBuf) -> Self {
        Store { file: file.into(), keys, state: None }
    }

    /// The document as the file has it now.
    pub fn read(&mut self) -> Result<&D, String> {
        let failed = |e: Error| format!("{}: {e}", self.file);
        // (an addition of many lines is seen in full or not at all)
        let shared = File::open(&self.file).map_err(failed)?;
        shared.lock_shared().map_err(failed)?;
        let state = self.refresh().map_err(|e| format!("{}: {e}", self.file))??;
        Ok(&self.state.insert(state).document)
    }

    /// Goes on from what was read before, if the file still starts with it. What is wrong
    /// with the lines is the inner error; nothing is kept then.
    fn refresh(&mut self) -> Result<Result<State<D>, String>, Error> {
        // (the stamp is from before the text is read, so that what is written meanwhile gives another)
        let file = File::open(&self.file)?;
        let about = file.metadata()?;
        let stamp = (about.len(), about.modified()?);
        let text = Text::File(file);
        let (mut document, mut read) = match self.state.take() {
            Some(state) if state.stamp == stamp => return Ok(Ok(state)),
            Some(mut state)
                if !state.read.cut && text.hash(state.read.length)? == state.read.hash.clone().finalize() =>
            {
                *state.document.text() = text;
                (state.document, state.read)
            }
            _ => (D::new(text), Read::default()),
        };
        let (mut errors, mut checks) = (Vec::new(), Vec::new());
        let reader = Text::File(File::open(&self.file)?);
        read.length = reader.raw_lines(read.length..u64::MAX, |at, raw| {
            match read.add(&mut document, at, raw) {
                Ok(check) => checks.extend(check),
                Err(error) => errors.push(format!("line {}: {error}", read.lines)),
            }
            if checks.len() == CHECKS {
                errors.extend(sign::verify(&checks).err());
                checks.clear();
            }
        })?;
        errors.extend(sign::verify(&checks).err());
        Ok(if errors.is_empty() { Ok(State { document, stamp, read }) } else { Err(errors.join("\n")) })
    }

    /// Adds statements to the file, one on a line, and signs those that need it. If the document
    /// isn't right with all of them, none is added. Returns how many there were.
    pub fn add(&mut self, statements: &str) -> Result<usize, String> {
        let statements: Vec<&str> = statements.lines().filter(|line| !line.trim().is_empty()).collect();
        if statements.is_empty() {
            return Err("there is nothing to add".into());
        }
        let file = self.file.clone();
        let failed = |e: Error| format!("{file}: {e}");
        let mut open = OpenOptions::new().read(true).append(true).create(true).open(&self.file).map_err(failed)?;
        // Two agents may write at once. The second waits, then checks against what the first wrote.
        open.lock().map_err(failed)?;
        let mut state = self.refresh().map_err(failed)??;
        let before = state.read.length;
        for (number, statement) in statements.iter().enumerate() {
            let Err(error) = state.add(&mut open, &self.keys, statement) else { continue };
            if number == 0 && state.read.length == before {
                self.state = Some(state);
                return Err(error);
            }
            open.set_len(before).map_err(failed)?;
            return Err(format!("statement {}: {error}; nothing was added", number + 1));
        }
        let about = open.metadata().map_err(failed)?;
        state.stamp = (about.len(), about.modified().map_err(failed)?);
        // Nobody else wrote now, so the file is what was read and these lines. If it isn't, the next read starts afresh.
        self.state = Some(state).filter(|state| state.read.length == about.len());
        Ok(statements.len())
    }

    /// Gives a name a key, and the statement that says so. A document without statements gets it
    /// as the first one; in others, the admin has to add it.
    pub fn key(&mut self, name: &str) -> Result<(String, bool), String> {
        let statement = sign::key_statement(&self.keys, name)?;
        let is_new = std::fs::metadata(&self.file).map_or(true, |about| about.len() == 0);
        if is_new {
            self.add(&statement)?;
        }
        Ok((statement, is_new))
    }
}

impl<D: Document> State<D> {
    /// Writes one statement to the end of the file, if it can come next.
    fn add(&mut self, file: &mut File, keys: &Path, statement: &str) -> Result<(), String> {
        if statement.contains('\r') {
            return Err("one statement is one line".into());
        }
        if sign::split(statement).1.is_some() {
            return Err("leave the signature out; it is made here".into());
        }
        if !sign::is_key(statement) {
            self.document.check(statement)?;
        }
        let gap = if self.read.cut { "\n" } else { "" };
        let mut above = self.read.hash.clone();
        above.update(gap);
        let line = self.read.keys.sign(keys, statement, |s| self.document.signer(s), &above)?;
        let line = format!("{line}\n");
        let at = self.read.length + gap.len() as u64;
        (self.read.hash, self.read.length) = (above, at + line.len() as u64);
        file.write_all(format!("{gap}{line}").as_bytes()).map_err(|e| e.to_string())?;
        self.read.add(&mut self.document, at, &line).map(|_| ())
    }
}

impl Read {
    /// Takes in a line, and gives what is still to be verified for it.
    fn add<D: Document>(&mut self, document: &mut D, at: u64, raw: &str) -> Result<Option<Check>, String> {
        self.lines += 1;
        let line = raw.trim_end_matches(['\n', '\r']);
        let (statement, _) = sign::split(line);
        let check = self.keys.add(self.lines, line, |s| document.signer(s), &self.hash);
        self.hash.update(raw);
        self.cut = !raw.ends_with('\n');
        if !sign::is_key(statement) && check.is_ok() {
            document.add(at, statement)?;
        }
        check
    }
}
