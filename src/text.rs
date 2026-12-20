//! The text of a document, read where it is needed. Only a few lines of it are in
//! memory at a time.

use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::ops::Range;
use std::os::unix::fs::FileExt;

use sha2::digest::Output;
use sha2::{Digest, Sha256};

use crate::sign;

pub enum Text {
    File(File),
    /// For tests.
    Memory(String),
    /// A text as far as this position, and what is supposed to come after it.
    Supposed(Box<Text>, u64, String),
}

impl Text {
    /// Fills the buffer from this position on, and says how much there was.
    fn read_at(&self, buffer: &mut [u8], at: u64) -> Result<usize> {
        match self {
            Text::File(file) => loop {
                match file.read_at(buffer, at) {
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    result => return result,
                }
            },
            Text::Memory(text) => Ok(copy(text, at, buffer)),
            Text::Supposed(text, end, _) if at < *end => {
                let length = (end - at).min(buffer.len() as u64) as usize;
                text.read_at(&mut buffer[..length], at)
            }
            Text::Supposed(_, end, more) => Ok(copy(more, at - end, buffer)),
        }
    }

    /// Gives the statement on each line between these positions, with the line's position, and returns
    /// where the last one ends. Keys are left out: their lines look empty.
    pub fn lines(&self, between: Range<u64>, mut each: impl FnMut(u64, &str)) -> Result<u64> {
        self.raw_lines(between, |at, raw| each(at, statement(raw)))
    }

    /// Gives each line between these positions, with its end. What has no end is no line: whoever wrote it was stopped, and
    /// it may say something else than it was meant to.
    pub(crate) fn raw_lines(&self, between: Range<u64>, mut each: impl FnMut(u64, &str)) -> Result<u64> {
        let (mut buffer, mut held, mut at) = (vec![0; 1 << 16], 0, between.start);
        loop {
            if held == buffer.len() {
                buffer.resize(held * 2, 0);
            }
            let from = at + held as u64;
            let room = (buffer.len() - held).min(between.end.saturating_sub(from).try_into().unwrap_or(usize::MAX));
            let read = self.read_at(&mut buffer[held..held + room], from)?;
            let seen = held + read;
            let whole = buffer[..seen].iter().rposition(|byte| *byte == b'\n').map_or(0, |last| last + 1);
            let lines = std::str::from_utf8(&buffer[..whole]).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
            for line in lines.split_inclusive('\n') {
                each(at, line);
                at += line.len() as u64;
            }
            if read == 0 {
                return Ok(at);
            }
            buffer.copy_within(whole..seen, 0);
            held = seen - whole;
        }
    }

    /// The statement on the line that starts here.
    pub fn line(&self, at: u64) -> Result<String> {
        let mut first = [0; 512];
        let n = self.read_at(&mut first, at)?;
        if n == 0 {
            return Ok(String::new());
        }
        if let Some(end) = first[..n].iter().position(|b| *b == b'\n') {
            let line = std::str::from_utf8(&first[..end]).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
            return Ok(statement(line).to_owned());
        }
        // Most names fit in one short read. A delivery can carry 8192 hex digits.
        let mut line = first[..n].to_vec();
        let mut buffer = [0; 8192];
        loop {
            let read = self.read_at(&mut buffer, at + line.len() as u64)?;
            let end = buffer[..read].iter().position(|byte| *byte == b'\n');
            line.extend_from_slice(&buffer[..end.unwrap_or(read)]);
            if end.is_some() || read == 0 {
                break;
            }
        }
        let mut line = String::from_utf8(line).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
        line.truncate(statement(&line).len());
        Ok(line)
    }

    /// A hash of the first bytes.
    pub(crate) fn hash(&self, length: u64) -> Result<Output<Sha256>> {
        let (mut buffer, mut at, mut hash) = (vec![0; 1 << 16], 0, Sha256::new());
        while at < length {
            let wanted = (length - at).min(buffer.len() as u64) as usize;
            let read = self.read_at(&mut buffer[..wanted], at)?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
            at += read as u64;
        }
        Ok(hash.finalize())
    }
}

fn copy(text: &str, at: u64, buffer: &mut [u8]) -> usize {
    let rest = text.as_bytes().get(at as usize..).unwrap_or(&[]);
    let length = rest.len().min(buffer.len());
    buffer[..length].copy_from_slice(&rest[..length]);
    length
}

fn statement(raw: &str) -> &str {
    let (statement, _) = sign::split(raw);
    if sign::is_key(statement) { "" } else { statement }
}
