//! A document in a file. Documents only grow, so what was read before is kept,
//! and only the new lines are parsed.

use std::fs::{File, OpenOptions};
use std::hash::{DefaultHasher, Hasher};
use std::io::{Error, Write};
use std::time::SystemTime;

use crate::{Document, Text};

pub struct Store<D> {
    file: String,
    state: Option<State<D>>,
}

/// What was read.
struct State<D> {
    document: D,
    /// The length and the time of the file before it was read.
    stamp: (u64, SystemTime),
    /// How much of the file is in the document, in bytes and lines, and a hash of it.
    length: u64,
    lines: usize,
    hash: DefaultHasher,
    /// Does the last line have an end?
    whole: bool,
}

impl<D: Document> Store<D> {
    pub fn new(file: &str) -> Self {
        Store { file: file.into(), state: None }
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
        let mut hash = DefaultHasher::new();
        let kept = match self.state.take() {
            Some(state) if state.stamp == stamp => return Ok(Ok(state)),
            Some(state) if state.whole => {
                text.hash(0..state.length, &mut hash)?;
                Some(state).filter(|state| state.hash.finish() == hash.finish())
            }
            _ => None,
        };
        let (mut document, from, mut lines) = match kept {
            Some(State { mut document, length, lines, .. }) => {
                *document.text() = text;
                (document, length, lines)
            }
            None => {
                hash = DefaultHasher::new();
                (D::new(text), 0, 0)
            }
        };
        let mut errors = Vec::new();
        let reader = Text::File(File::open(&self.file)?);
        let length = reader.lines(from..u64::MAX, |at, line| {
            lines += 1;
            if let Err(error) = document.add(at, line) {
                errors.push(format!("line {lines}: {error}"));
            }
        })?;
        let last = reader.hash(from..length, &mut hash)?;
        if errors.is_empty() {
            let whole = last.is_none_or(|last| last == b'\n');
            return Ok(Ok(State { document, stamp, length, lines, hash, whole }));
        }
        Ok(Err(errors.join("\n")))
    }

    /// Adds a statement to the file, if the document stays right with it.
    pub fn add(&mut self, line: &str) -> Result<(), String> {
        if line.contains(['\n', '\r']) {
            return Err("one statement is one line".into());
        }
        let failed = |e: Error| format!("{}: {e}", self.file);
        let mut open = OpenOptions::new().read(true).append(true).create(true).open(&self.file).map_err(failed)?;
        // Two agents may write at once. The second waits, then checks against what the first wrote.
        open.lock().map_err(failed)?;
        // (the next read takes the line in, like one that somebody else wrote)
        self.read()?.check(line)?;
        let gap = if self.state.as_ref().is_none_or(|state| state.whole) { "" } else { "\n" };
        open.write_all(format!("{gap}{line}\n").as_bytes()).map_err(|e| format!("{}: {e}", self.file))
    }
}
