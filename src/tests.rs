use std::collections::BTreeSet;
use std::io::{BufRead as _, BufReader, Read as _, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

#[path = "tests_commands.rs"]
mod commands;
#[path = "tests_indexes.rs"]
mod indexes;
#[path = "tests_names.rs"]
mod names;
#[path = "tests_payout.rs"]
mod payout;
#[path = "tests_prefixes.rs"]
mod prefixes;
#[path = "tests_private_text.rs"]
mod private_text;
#[path = "tests_recording.rs"]
mod recording;
#[path = "tests_records.rs"]
mod records;
#[path = "tests_refresh.rs"]
mod refresh;
#[path = "tests_replies.rs"]
mod replies;
#[path = "tests_retention.rs"]
mod retention;
#[path = "tests_rollback.rs"]
mod rollback;
#[path = "tests_rounds.rs"]
mod rounds;
#[path = "tests_signing.rs"]
mod signing;
#[path = "tests_snapshots.rs"]
mod snapshots;
#[path = "tests_sync.rs"]
mod sync;
#[path = "tests_versions.rs"]
mod versions;

use crate::dice::{Dice, rounds};
use crate::events::{By, Event, LONG_NAME, NAME};
use crate::store::CHECKS;
use crate::*;

pub(crate) fn test_name(module: &str, test: &str) -> String {
    let (_, path) = module.split_once("::").unwrap();
    format!("{path}::{test}")
}

const SLOW: &str = "777777";

thread_local! {
    static PART_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static FULL_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TAKEN_IN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FAULT: std::cell::Cell<(&'static str, usize)> = const { std::cell::Cell::new(("", 0)) };
    static SYNCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static POINTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts what a store puts on the disk.
pub(crate) fn synced() -> std::io::Result<()> {
    SYNCS.set(SYNCS.get() + 1);
    fault("sync")
}

/// The error that a test set at this place, as many times as it said.
pub(crate) fn fault(at: &str) -> std::io::Result<()> {
    let (place, times) = FAULT.get();
    if place != at || times == 0 {
        return Ok(());
    }
    FAULT.set((place, times - 1));
    Err(std::io::Error::other(format!("a fault of the test at {at}")))
}

#[derive(Default)]
struct Settled(Whole<usize>);

impl std::ops::Deref for Settled {
    type Target = usize;

    fn deref(&self) -> &usize {
        &self.0
    }
}

impl Part for Settled {
    fn pending_bytes(&self) -> usize {
        self.0.pending_bytes()
    }

    fn save(&self, file: &std::fs::File, at: u64, is_there: bool) -> std::io::Result<u64> {
        self.0.save(file, at, is_there)
    }

    fn open(&mut self, piece: array::Piece) -> std::io::Result<()> {
        fault("open").and_then(|()| self.0.open(piece))
    }
}

struct Numbers {
    text: Text,
    all: Array<u64>,
    settled: Settled,
    is_behind: bool,
    // What a reader was told: kept beside the lines, so no file has it.
    told: std::sync::atomic::AtomicU64,
}

impl Numbers {
    fn last(&self) -> u64 {
        self.all.len().checked_sub(1).map_or(0, |at| self.all[at])
    }
}

impl Document for Numbers {
    fn resume_from(&mut self, previous: &mut Self) -> bool {
        std::mem::swap(&mut self.told, &mut previous.told);
        previous.last() != 13
    }

    const VALIDATES_ON_ADD: bool = true;
    fn new(text: Text) -> Self {
        let (all, settled, told) = Default::default();
        Numbers { text, all, settled, is_behind: false, told }
    }

    fn text(&mut self) -> &mut Text {
        &mut self.text
    }

    fn check(&self, line: &str) -> Result<(), String> {
        let number: u64 = line.parse().map_err(|_| "not a number")?;
        if number > self.last() { Ok(()) } else { Err("too small".into()) }
    }

    fn add(&mut self, _: u64, line: &str) -> Result<(), String> {
        TAKEN_IN.set(TAKEN_IN.get() + 1);
        self.check(line)?;
        if line == SLOW {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        self.all.push(line.parse().unwrap());
        self.is_behind = true;
        Ok(())
    }

    fn settle(&mut self) {
        if std::mem::take(&mut self.is_behind) {
            *self.settled.0 = self.all.len();
        }
    }

    fn parts(&mut self) -> Vec<&mut dyn Part> {
        if !self.all.is_empty() {
            PART_CALLS.set(PART_CALLS.get() + 1);
        }
        vec![&mut self.all, &mut self.settled]
    }

    fn signer<'a>(&self, line: &'a str) -> Signer<'a> {
        match line.parse::<u64>() {
            Ok(13) | Err(_) => Signer::Nobody,
            Ok(n) if n % 2 == 0 => Signer::Admin,
            _ => Signer::Name("ann"),
        }
    }
}

const TOOL: Tool<Numbers> = Tool {
    name: "numbers",
    statement: || "NUMBER".into(),
    questions: &[
        Question::new("state", "", "the last one, and how many", |d, _| {
            assert_eq!(*d.settled, d.all.len(), "a question comes after what it needs");
            Ok(json!([d.last(), d.all.len()]))
        }),
        Question::new("say", "word", "the same word", |_, word| Ok(word.into())),
    ],
};

fn file(name: &str) -> String {
    std::env::temp_dir().join(format!("lines-{name}-{}", std::process::id())).to_str().unwrap().to_string()
}

fn numbers(document: &Numbers) -> Vec<u64> {
    (0..document.all.len()).map(|at| document.all[at]).collect()
}

fn numbered(to: u64) -> String {
    (1..=to).map(|n| format!("{n}\n")).collect()
}

fn signed(name: &str) -> (String, std::path::PathBuf, Store<Numbers>) {
    let (file, folder) = (file(name), std::path::PathBuf::from(file(&format!("{name}-keys"))));
    let mut store = Store::with_keys(&file, folder.clone());
    assert!(store.key("boss").unwrap().1);
    let (ann, added) = store.key("ann").unwrap();
    assert!(!added);
    store.add(&ann).unwrap();
    (file, folder, store)
}

fn clean(file: &str, folder: &std::path::Path) {
    std::fs::remove_file(file).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

struct Notes {
    text: Text,
    starts: Array<u64>,
}

impl Document for Notes {
    const LONGEST_LINE: usize = 1000;

    fn new(text: Text) -> Self {
        Notes { text, starts: Array::default() }
    }

    fn text(&mut self) -> &mut Text {
        &mut self.text
    }

    fn check(&self, line: &str) -> Result<(), String> {
        let is_note = line.split_once(" \"").is_some_and(|(_, text)| text.find('"') == Some(text.len() - 1));
        if is_note { Ok(()) } else { Err(format!("no note: {line}")) }
    }

    fn add(&mut self, at: u64, line: &str) -> Result<(), String> {
        self.check(line)?;
        self.starts.push(at);
        Ok(())
    }

    fn parts(&mut self) -> Vec<&mut dyn Part> {
        vec![&mut self.starts]
    }

    fn signer<'a>(&self, line: &'a str) -> Signer<'a> {
        match line.split(' ').next() {
            Some(name @ ("bob" | "boss")) => Signer::Name(name),
            Some("anybody") => Signer::Nobody,
            _ => Signer::Name("ann"),
        }
    }
}

const NOTES: Tool<Notes> = Tool {
    name: "notes",
    statement: || "NAME \"TEXT\"".into(),
    questions: &[Question::new("all", "", "all notes", |d, _| {
        let note = |at: usize| d.text.line(d.starts[at]).unwrap().split_once(' ').unwrap().1.replace('"', "");
        Ok((0..d.starts.len()).map(note).collect::<Vec<_>>().join("\n").into())
    })],
};

fn all_files(folder: &std::path::Path) -> String {
    let read = |entry: std::io::Result<std::fs::DirEntry>| {
        let path = entry.unwrap().path();
        if path.is_dir() { all_files(&path) } else { String::from_utf8_lossy(&std::fs::read(path).unwrap()).into() }
    };
    std::fs::read_dir(folder).unwrap().map(read).collect()
}

static SAYS: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn peak() -> u64 {
    let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    usage.ru_maxrss as u64 * unit
}

struct Pays<const EARLY: bool> {
    text: Text,
    lines: Whole<u64>,
    letters: u64,
}

const PAYS: [Event; 1] = [Event("pay A B N", By::Admin, "")];

impl<const EARLY: bool> Document for Pays<EARLY> {
    fn new(text: Text) -> Self {
        Pays { text, lines: Whole::default(), letters: 0 }
    }

    fn text(&mut self) -> &mut Text {
        &mut self.text
    }

    fn check(&self, line: &str) -> Result<(), String> {
        let mut space = [""; 4];
        let words = events::words_in(&PAYS, line, &mut space)?;
        let check = if EARLY { names::prefix_first } else { events::name };
        check(words[1], LONG_NAME)?;
        check(words[2], NAME)?;
        Ok(())
    }

    fn add(&mut self, _: u64, line: &str) -> Result<(), String> {
        self.check(line)?;
        *self.lines += 1;
        self.letters += line.len() as u64;
        Ok(())
    }

    fn parts(&mut self) -> Vec<&mut dyn Part> {
        vec![&mut self.lines]
    }

    fn signer<'a>(&self, line: &'a str) -> Signer<'a> {
        events::signer(&PAYS, line)
    }
}

type Marks = Vec<(&'static str, Instant)>;

thread_local! { static MARKS: std::cell::RefCell<Option<Marks>> = const { std::cell::RefCell::new(None) }; }

pub(crate) fn mark(at: &'static str) {
    MARKS.with_borrow_mut(|marks| marks.iter_mut().for_each(|marks| marks.push((at, Instant::now()))));
}
