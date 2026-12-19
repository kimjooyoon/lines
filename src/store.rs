//! A document in a file. Documents only grow, so what was read before is kept,
//! and only the new lines are parsed.

use std::fs::{File, OpenOptions};
use std::io::{Error, Write};
use std::path::PathBuf;
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use crate::sign::{self, Check, Keys, Signer};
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

    /// Adds a statement to the file, if the document stays right with it, and signs it if it needs that.
    pub fn add(&mut self, statement: &str) -> Result<(), String> {
        if statement.contains(['\n', '\r']) {
            return Err("one statement is one line".into());
        }
        if sign::split(statement).1.is_some() {
            return Err("leave the signature out; it is made here".into());
        }
        let file = self.file.clone();
        let failed = |e: Error| format!("{file}: {e}");
        let mut open = OpenOptions::new().read(true).append(true).create(true).open(&self.file).map_err(failed)?;
        // Two agents may write at once. The second waits, then checks against what the first wrote.
        open.lock().map_err(failed)?;
        self.read()?;
        let Some(State { mut document, stamp, mut read }) = self.state.take() else {
            return Err("nothing was read".into());
        };
        let gap = if read.cut { "\n" } else { "" };
        let mut above = read.hash.clone();
        above.update(gap);
        let line = match Self::next(&document, statement) {
            Ok(signer) => read.keys.sign(&self.keys, statement, signer, &above),
            Err(error) => Err(error),
        };
        let line = match line {
            Ok(line) => format!("{line}\n"),
            Err(error) => {
                self.state = Some(State { document, stamp, read });
                return Err(error);
            }
        };
        open.write_all(format!("{gap}{line}").as_bytes()).map_err(failed)?;
        // Nobody else writes now, so the file is what was read and this line. If something is wrong
        // with that, nothing is kept, and the next read starts afresh.
        let at = read.length + gap.len() as u64;
        (read.hash, read.length) = (above, at + line.len() as u64);
        read.add(&mut document, at, &line)?;
        let about = open.metadata().map_err(failed)?;
        let stamp = (about.len(), about.modified().map_err(failed)?);
        if about.len() == read.length {
            self.state = Some(State { document, stamp, read });
        }
        Ok(())
    }

    /// Who has to sign this statement, if it can come next?
    fn next<'a>(document: &D, statement: &'a str) -> Result<Signer<'a>, String> {
        if sign::is_key(statement) {
            return Ok(Signer::Admin);
        }
        document.check(statement)?;
        Ok(document.signer(statement))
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

impl Read {
    /// Takes in a line, and gives what is still to be verified for it.
    fn add<D: Document>(&mut self, document: &mut D, at: u64, raw: &str) -> Result<Option<Check>, String> {
        self.lines += 1;
        let line = raw.trim_end_matches(['\n', '\r']);
        let (statement, _) = sign::split(line);
        let is_key = sign::is_key(statement);
        let signer = if is_key { Signer::Admin } else { document.signer(statement) };
        let check = self.keys.add(self.lines, line, signer, &self.hash);
        self.hash.update(raw);
        self.cut = !raw.ends_with('\n');
        if !is_key && check.is_ok() {
            document.add(at, statement)?;
        }
        check
    }
}
