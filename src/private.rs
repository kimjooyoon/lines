//! Texts that can be forgotten, for documents that forget nothing.
//!
//! A text that starts with `~`, as in `"~Call Ann at home"`, isn't written to the document, but a mark in its place:
//! `"~MARK"`. The mark is a hash of the text and of a random number, so whoever has only the document can't even find
//! out whether a guess is right. The text and its number are in a file next to the document, which can lose them
//! again. Signatures cover the mark, so they hold with the text and without it.
//!
//! Languages see the mark as the text. So `find` and the like don't look into these texts.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Error, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::OnceLock;

use sha2::{Digest, Sha256};

use crate::sign::{from_hex, random, to_hex};

/// How many characters a mark has, without the `~`.
pub const MARK: usize = 32;

pub struct Private {
    path: String,
    /// The texts by their marks. They are read when an answer has a mark.
    texts: OnceLock<HashMap<String, String>>,
}

impl Private {
    pub fn new(document: &str) -> Private {
        Private { path: format!("{document}.private"), texts: OnceLock::new() }
    }

    /// Writes a mark for the text of a statement that is private, and gives the line of the file for that text.
    pub fn seal(statement: &str) -> Result<(Cow<'_, str>, Option<String>), String> {
        let Some((start, tail)) = statement.split_once('~') else {
            return Ok((Cow::Borrowed(statement), None));
        };
        let Some((before, rest)) = statement.split_once("\"~") else {
            // (else everybody could read for ever what somebody wanted to hide)
            if start.ends_with(' ')
                && let Some((part, _)) = tail.split_once('~')
                && !part.is_empty()
                && part.trim() == part
            {
                return Err(format!("only a whole text can be private, so write \"~TEXT\", and not ~{part}~ in it"));
            }
            return Ok((Cow::Borrowed(statement), None));
        };
        let text = rest.trim_end().strip_suffix('"').ok_or("a private text ends with `\"`, at the end of the line")?;
        if text.is_empty() || text.contains(['"', '\r', '\n']) {
            return Err("a private text is one line without `\"`".into());
        }
        let salt = to_hex(&random::<16>().map_err(|e| e.to_string())?);
        let mark = mark(&salt, text);
        Ok((Cow::Owned(format!("{before}\"~{mark}\"")), Some(format!("{mark} {salt} {text}\n"))))
    }

    pub fn add(&self, lines: &[String]) -> Result<(), Error> {
        if lines.is_empty() {
            return Ok(());
        }
        let mut file = OpenOptions::new().append(true).create(true).mode(0o600).open(&self.path)?;
        // (whoever wrote before may have been stopped within a line)
        let all = format!("\n{}", lines.concat());
        file.write_all(all.as_bytes())?;
        crate::keep_later(file);
        Ok(())
    }

    /// The marks of all copies of this text.
    pub fn marks(&self, text: &str) -> Result<Vec<String>, Error> {
        Ok(self.all()?.lines().filter_map(|line| mark_of(line, text)).map(String::from).collect())
    }

    /// Loses the copies of this text whose marks may go. The document has to be locked. Returns how many went.
    pub fn forget(&self, text: &str, may_go: impl Fn(&str) -> bool) -> Result<usize, Error> {
        let all = self.all()?;
        let goes = |line: &&str| mark_of(line, text).is_some_and(&may_go);
        let count = all.lines().filter(goes).count();
        if count > 0 {
            let kept: String = all.lines().filter(|line| !goes(line)).map(|line| format!("{line}\n")).collect();
            let new = format!("{}.{}", self.path, std::process::id());
            _ = fs::remove_file(&new);
            let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
            file.write_all(kept.as_bytes())?;
            // (else the others could be gone too if the power fails)
            file.sync_all()?;
            fs::rename(new, &self.path)?;
        }
        Ok(count)
    }

    /// The whole file. Without one, there are no texts.
    fn all(&self) -> Result<String, Error> {
        match fs::read_to_string(&self.path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            all => all,
        }
    }

    /// An answer with the texts that are still known in place of their marks.
    pub fn reveal(&self, answer: String) -> String {
        let is_mark = |rest: &str| rest.get(..MARK).is_some_and(|mark| mark.bytes().all(|b| b.is_ascii_hexdigit()));
        if !answer.match_indices('~').any(|(at, _)| is_mark(&answer[at + 1..])) {
            return answer;
        }
        let texts = self.texts.get_or_init(|| self.read());
        let mut parts = answer.split('~');
        let mut said = parts.next().unwrap_or_default().to_string();
        for part in parts {
            match part.get(..MARK).and_then(|mark| texts.get(mark)).map(|text| crate::short(text)) {
                // (`plain` leaves the quotes out where a mark doesn't need them)
                Some(text) if said.ends_with('"') => said += &format!("{text}{}", &part[MARK..]),
                Some(text) => said += &format!("\"{text}\"{}", &part[MARK..]),
                None => said += &format!("~{part}"),
            }
        }
        said
    }

    /// Texts that don't fit their marks are left out.
    fn read(&self) -> HashMap<String, String> {
        let all = fs::read_to_string(&self.path).unwrap_or_default();
        let right = all.lines().filter_map(entry).filter(|[known, salt, text]| mark(salt, text) == *known);
        right.map(|[known, _, text]| (known.to_string(), text.to_string())).collect()
    }
}

/// What is on a line of the file: the mark, the random number and the text.
fn entry(line: &str) -> Option<[&str; 3]> {
    let mut words = line.splitn(3, ' ');
    Some([words.next()?, words.next()?, words.next()?])
}

/// The mark on this line of the file, if the line is about this text.
fn mark_of<'a>(line: &'a str, text: &str) -> Option<&'a str> {
    entry(line).filter(|[.., known]| *known == text).map(|[mark, ..]| mark)
}

fn mark(salt: &str, text: &str) -> String {
    let salt: [u8; 16] = from_hex(salt).unwrap_or_default();
    to_hex(&Sha256::new().chain_update(salt).chain_update(text).finalize())[..MARK].to_string()
}
