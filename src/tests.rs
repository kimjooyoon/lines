use std::collections::BTreeSet;
use std::io::{BufRead as _, BufReader, Read as _, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::dice::{Dice, rounds};
use crate::events::{By, Event, LONG_NAME, NAME};
use crate::store::CHECKS;
use crate::*;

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

const FAILING_CHILD: &str = "LINES_FAILING_CHILD";

/// Lets this process write no file past `bytes`: a write stops short, and the next fails with EFBIG.
/// Linux counts from the end that an append writes at. macOS counts from where the descriptor is,
/// which is 0 for a ledger just opened, so there only an append longer than `bytes` is stopped.
fn largest_file(bytes: libc::rlim_t) {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &raw mut limit), 0);
        limit.rlim_cur = bytes.min(limit.rlim_max);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &raw const limit), 0);
    }
}

fn numbers(document: &Numbers) -> Vec<u64> {
    (0..document.all.len()).map(|at| document.all[at]).collect()
}

fn fail_to_write(file: &str) {
    use std::sync::atomic::Ordering::Relaxed;
    let short = format!("{file}.short");
    // A short write to append to, as to a ledger: some of it is in the file when it fails.
    std::fs::write(&short, "0123456789").unwrap();
    let mut open = std::fs::OpenOptions::new().append(true).open(&short).unwrap();
    largest_file(12);
    let error = open.write_all(&[b'x'; 20]).unwrap_err();
    largest_file(libc::RLIM_INFINITY);
    let left = std::fs::metadata(&short).unwrap().len();
    assert!(error.raw_os_error() == Some(libc::EFBIG) && 10 < left && left < 30, "{error}, {left} bytes");
    std::fs::remove_file(short).unwrap();
    let cache = std::path::PathBuf::from(format!("{file}.cache"));
    for cached in [false, true] {
        let before = std::fs::read(file).unwrap();
        let mut store = Store::<Numbers>::with_keys(file, "nowhere".into());
        if cached {
            store = store.with_cache(cache.clone());
        }
        let (document, revision) = store.read_versioned().unwrap();
        if cached {
            assert!(snapshot::open::<Numbers>(&cache, file).is_ok(), "no snapshot to read again from");
        }
        document.told.store(42, Relaxed);
        let was = numbers(document);
        // Room for the first line and half of the second, of a batch longer than all of that.
        let limit = before.len() + 12;
        let more: String = (1_000_000..).take(limit / 8 + 100).map(|n| format!("{n}\n")).collect();
        let more = more.as_str();
        largest_file(limit as libc::rlim_t);
        for round in 0..30 {
            let error = match round % 3 {
                0 => store.add(more).unwrap_err(),
                1 => store.add_if(more, |_| Ok(())).unwrap_err(),
                _ => store.add_at(more, &revision).unwrap_err(),
            };
            assert!(error.contains(&format!("os error {}", libc::EFBIG)), "{error}");
            assert_eq!(std::fs::read(file).unwrap(), before);
            let (document, now) = store.read_versioned().unwrap();
            assert_eq!((numbers(document), now.as_str()), (was.clone(), revision.as_str()));
            assert_eq!(document.told.load(Relaxed), 42);
        }
        largest_file(libc::RLIM_INFINITY);
        let next = was.last().unwrap() + 1;
        store.add_at(&next.to_string(), &revision).unwrap();
        assert_eq!(numbers(store.read().unwrap()), [was, vec![next]].concat());
        assert_eq!(std::fs::read(file).unwrap(), [before, format!("{next}\n").into_bytes()].concat());
    }
    std::fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_write_that_fails_leaves_the_document_and_the_file_as_they_were() {
    if let Ok(file) = std::env::var(FAILING_CHILD) {
        return fail_to_write(&file);
    }
    // The limit is for a whole process, so the writer is one of its own.
    fails_beside_a_reader("a_write_that_fails_leaves_the_document_and_the_file_as_they_were", 3002);
}

fn numbered(to: u64) -> String {
    (1..=to).map(|n| format!("{n}\n")).collect()
}

/// Runs `test` in a process of its own, whose writes to a file of 3000 lines fail but for the last
/// ones, up to the line `to`, and reads the file meanwhile.
fn fails_beside_a_reader(test: &str, to: u64) {
    let path = file(test);
    // Enough lines for a snapshot to read again from.
    std::fs::write(&path, numbered(3000)).unwrap();
    let mut writer = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("tests::{test}")])
        .env(FAILING_CHILD, &path)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut reads = 0;
    let done = loop {
        let done = writer.try_wait().unwrap();
        let mut reader = Store::<Numbers>::with_keys(&path, "nowhere".into());
        match reader.read().map(numbers) {
            Ok(seen) => {
                assert!((3000..=to).contains(&(seen.len() as u64)) && seen.iter().copied().eq(1..=seen.len() as u64));
                reads += 1;
            }
            // Only what the test itself puts there for a while.
            Err(error) => assert!(error.contains("utf-8"), "{error}"),
        }
        if let Some(done) = done {
            break done;
        }
    };
    assert!(done.success() && reads > 1);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), numbered(to));
    std::fs::remove_file(path).unwrap();
}

/// Runs `fail`, which has to make an append to this store fail, without a cache and with one. After
/// each, the file, the document, its revision and what it kept are as before, and the next append works.
fn keeps_all(file: &str, caches: &[bool], mut fail: impl FnMut(&mut Store<Numbers>, u64, &str)) {
    use std::sync::atomic::Ordering::Relaxed;
    let cache = std::path::PathBuf::from(format!("{file}.cache"));
    for &cached in caches {
        let before = std::fs::read(file).unwrap();
        let mut store = Store::<Numbers>::with_keys(file, "nowhere".into());
        if cached {
            store = store.with_cache(cache.clone());
        }
        let (document, revision) = store.read_versioned().unwrap();
        document.told.store(42, Relaxed);
        let was = numbers(document);
        let next = was.last().unwrap() + 1;
        for round in 0..30 {
            fail(&mut store, next, &revision);
            assert_eq!(std::fs::read(file).unwrap(), before, "round {round}");
            let (document, now) = store.read_versioned().unwrap();
            assert_eq!((numbers(document), now.as_str()), (was.clone(), revision.as_str()), "round {round}");
            assert_eq!(document.told.load(Relaxed), 42, "round {round}");
        }
        store.add_at(&next.to_string(), &revision).unwrap();
        let document = store.read().unwrap();
        assert_eq!((numbers(document), document.told.load(Relaxed)), ([was, vec![next]].concat(), 42));
        assert_eq!(std::fs::read(file).unwrap(), [before, format!("{next}\n").into_bytes()].concat());
    }
    _ = std::fs::remove_dir_all(cache);
}

#[test]
fn a_batch_refused_at_a_later_statement_leaves_all_as_it_was() {
    let Ok(file) = std::env::var(FAILING_CHILD) else {
        return fails_beside_a_reader("a_batch_refused_at_a_later_statement_leaves_all_as_it_was", 3002);
    };
    let mut round = 0;
    keeps_all(&file, &[false, true], |store, next, revision| {
        let more = format!("{next}\n{}\n5\n{}", next + 1, next + 2);
        round += 1;
        let error = match round % 3 {
            0 => store.add(&more).unwrap_err(),
            1 => store.add_if(&more, |_| Ok(())).unwrap_err(),
            _ => store.add_parts_observed(&[&more], revision, |_| (), |_, _| ()).unwrap_err(),
        };
        assert_eq!(error, "statement 3: too small; nothing was added");
    });
}

#[test]
fn a_file_that_cannot_be_read_before_an_append_leaves_all_as_it_was() {
    use std::os::unix::fs::FileExt;
    let Ok(file) = std::env::var(FAILING_CHILD) else {
        return fails_beside_a_reader("a_file_that_cannot_be_read_before_an_append_leaves_all_as_it_was", 3002);
    };
    keeps_all(&file, &[false, true], |store, next, revision| {
        // As if another program had put it there: no text, so reading on fails.
        let other = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
        let end = other.metadata().unwrap().len();
        other.write_all_at(b"\xff\n", end).unwrap();
        let error = store.add(&next.to_string()).unwrap_err();
        assert!(error.contains("utf-8"), "{error}");
        assert_eq!(std::fs::metadata(&file).unwrap().len(), end + 2);
        let document = store.retained(revision).unwrap().expect("the document of before");
        assert_eq!(document.told.load(std::sync::atomic::Ordering::Relaxed), 42);
        other.set_len(end).unwrap();
    });
}

#[test]
fn a_file_that_can_be_read_only_in_part_keeps_the_document_at_whole_lines() {
    use std::sync::atomic::Ordering::Relaxed;
    let path = file("part");
    std::fs::write(&path, numbered(10)).unwrap();
    let mut store = Store::<Numbers>::with_keys(&path, "nowhere".into());
    store.read().unwrap().told.store(42, Relaxed);
    // More than is read at once, and only then what cannot be read.
    std::fs::write(&path, [numbered(20_000).as_bytes(), b"\xff\n"].concat()).unwrap();
    for _ in 0..3 {
        TAKEN_IN.set(0);
        let error = store.add("20001").unwrap_err();
        assert!(error.contains("utf-8"), "{error}");
        assert!(TAKEN_IN.get() < 20_000);
    }
    assert_eq!(TAKEN_IN.get(), 0, "what was read stays");
    std::fs::write(&path, numbered(20_000)).unwrap();
    let (document, revision) = store.read_versioned().unwrap();
    assert_eq!((numbers(document), document.told.load(Relaxed)), ((1..=20_000).collect(), 42));
    assert_eq!(revision, Store::<Numbers>::with_keys(&path, "nowhere".into()).read_versioned().unwrap().1);
    store.add_at("20001", &revision).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), numbered(20_001));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_file_that_cannot_be_asked_about_after_a_write_leaves_all_as_it_was() {
    let Ok(file) = std::env::var(FAILING_CHILD) else {
        return fails_beside_a_reader("a_file_that_cannot_be_asked_about_after_a_write_leaves_all_as_it_was", 3002);
    };
    keeps_all(&file, &[false, true], |store, next, _| {
        FAULT.set(("fstat", 1));
        let error = store.add(&next.to_string()).unwrap_err();
        assert!(error.ends_with("a fault of the test at fstat; nothing was added"), "{error}");
    });
}

#[test]
fn a_snapshot_that_cannot_be_published_leaves_all_as_it_was() {
    let Ok(file) = std::env::var(FAILING_CHILD) else {
        return fails_beside_a_reader("a_snapshot_that_cannot_be_published_leaves_all_as_it_was", 3001);
    };
    let mut round = 0;
    keeps_all(&file, &[true], |store, next, _| {
        // At times it still cannot be when the document is made anew, so that has to wait.
        round += 1;
        let times = if round % 2 == 0 { usize::MAX } else { 1 };
        store.slow_refresh = Some(true);
        FAULT.set(("open", times));
        let error = store.add(&next.to_string()).unwrap_err();
        assert!(error.ends_with("a fault of the test at open; nothing was added"), "{error}");
        assert!(times > 1 || FAULT.get().1 == 0);
        FAULT.set(("", 0));
        store.slow_refresh = Some(false);
    });
}

fn is_free(path: &str) -> bool {
    std::fs::File::open(path).unwrap().try_lock_shared().is_ok()
}

#[test]
fn appends_held_together_share_one_sync_and_nobody_reads_them_before_it() {
    let (path, alone) = (file("held"), file("held-alone"));
    let cache = |path: &str| std::path::PathBuf::from(format!("{path}.cache"));
    let prefix = (1..=1024).map(|i| format!("{i:0127}\n")).collect::<String>();
    let open = |path: &str| {
        let mut store = Store::<Numbers>::with_keys(path, "nowhere".into()).with_cache(cache(path)).with_sync();
        store.slow_refresh = Some(false);
        store.with_batched_snapshots()
    };
    let (mut one, mut each) = (open(&path), open(&alone));
    for (path, store) in [(&path, &mut one), (&alone, &mut each)] {
        std::fs::write(path, &prefix).unwrap();
        store.read().unwrap();
    }
    for round in 0..3 {
        let next = |i: u64| (2000 + round * 100 + i).to_string();
        SYNCS.set(0);
        one.hold(true);
        for i in 0..8 {
            one.add(&next(i)).unwrap();
            assert_eq!((SYNCS.get(), is_free(&path)), (0, false));
            // The writer itself reads on, and a refused line of the group takes no other with it.
            assert_eq!(one.read().unwrap().last(), 2000 + round * 100 + i);
            assert!(one.add_if("1", |_| Err("no".into())).is_err() && one.add(&format!("{}\n5", 9_000)).is_err());
            let revision = one.read_versioned().unwrap().1;
            assert!(one.retained(&revision).unwrap().is_some());
            assert!(!is_free(&path));
        }
        one.sync().unwrap();
        assert_eq!((SYNCS.get(), is_free(&path)), (1, true));
        one.sync().unwrap();
        // The last of a group can end it with its own sync.
        one.add(&next(8)).unwrap();
        one.hold(false);
        one.add(&next(9)).unwrap();
        assert_eq!((SYNCS.get(), is_free(&path)), (2, true));
        let checks = FULL_CHECKS.get();
        assert_eq!(open(&path).read_versioned().unwrap().1, one.read_versioned().unwrap().1);
        assert_eq!(FULL_CHECKS.get(), checks, "the group is vouched for as one append is");
        SYNCS.set(0);
        (0..10).for_each(|i| _ = each.add(&next(i)).unwrap());
        assert_eq!(SYNCS.get(), 10);
    }
    assert_eq!(std::fs::read(&path).unwrap(), std::fs::read(&alone).unwrap());
    assert_eq!(one.read_versioned().unwrap().1, each.read_versioned().unwrap().1);
    drop((one, each));
    [&path, &alone].iter().for_each(|path| clean(path, &cache(path)));
}

#[test]
fn a_sync_that_fails_is_told_for_every_line_held_before_it() {
    let path = file("held-lost");
    for own_sync in [false, true] {
        std::fs::write(&path, "1\n").unwrap();
        let mut store = Store::<Numbers>::with_keys(&path, "nowhere".into()).with_sync();
        store.slow_refresh = Some(false);
        store.hold(true);
        store.add("2").unwrap();
        store.add("3").unwrap();
        assert!(!is_free(&path));
        FAULT.set(("sync", 1));
        if own_sync {
            // The one that ends the group fails. A later sync works, and cannot take that back.
            store.hold(false);
            assert!(store.add("4").unwrap_err().contains("durability uncertain"));
            let error = store.add("5").unwrap_err();
            assert!(error.ends_with("nothing was added"), "{error}");
        }
        assert!(store.sync().unwrap_err().contains("durability uncertain"));
        assert!(is_free(&path));
        store.hold(false);
        store.add("6").unwrap();
        store.sync().unwrap();
        let left = if own_sync { "1\n2\n3\n4\n6\n" } else { "1\n2\n3\n6\n" };
        assert_eq!(std::fs::read_to_string(&path).unwrap(), left);
    }
    // Another file in its place: what is held belongs to the old one, and nothing goes there any more.
    let mut store = Store::<Numbers>::with_keys(&path, "nowhere".into()).with_sync();
    store.slow_refresh = Some(false);
    store.hold(true);
    store.add("7").unwrap();
    std::fs::write(format!("{path}.new"), "1\n").unwrap();
    std::fs::rename(format!("{path}.new"), &path).unwrap();
    assert!(store.add("8").unwrap_err().ends_with("nothing was added"));
    store.sync().unwrap();
    store.add("9").unwrap();
    // Without a sync at its end, a store still lets go.
    drop(store);
    assert!(is_free(&path));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "1\n9\n");
    std::fs::remove_file(path).unwrap();
    // A store that does not sync has nothing to hold back.
    let path = file("held-never");
    let mut store = Store::<Numbers>::with_keys(&path, "nowhere".into());
    store.hold(true);
    store.add("1").unwrap();
    assert!(is_free(&path));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_document_that_waits_for_its_file_goes_on_only_with_the_same_lines() {
    use std::sync::atomic::Ordering::Relaxed;
    for others in ["", "4\n"] {
        let path = file("waits");
        std::fs::write(&path, numbered(3)).unwrap();
        let mut store = Store::<Numbers>::with_keys(&path, "nowhere".into()).with_cache(file("waits-cache").into());
        store.slow_refresh = Some(false);
        store.read().unwrap().told.store(42, Relaxed);
        store.slow_refresh = Some(true);
        FAULT.set(("open", usize::MAX));
        store.add("5").unwrap_err();
        store.read().map(|_| ()).unwrap_err();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), numbered(3));
        // Another process writes before this one can read again.
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(others.as_bytes()).unwrap();
        FAULT.set(("", 0));
        let told = if others.is_empty() { 42 } else { 0 };
        assert_eq!(store.read().unwrap().told.load(Relaxed), told, "{others:?}");
        store.add("6").unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir_all(file("waits-cache")).unwrap();
    }
}

#[test]
fn a_private_text_goes_when_its_line_is_taken_back() {
    let path = file("private-back");
    let private = format!("{path}.private");
    let mut store = Store::<Notes>::with_keys(&path, "nowhere".into()).with_sync();
    store.add("a \"~kept\"").unwrap();
    let before = [&path, &private].map(|file| std::fs::read(file).unwrap());
    FAULT.set(("fstat", 1));
    store.add("b \"~secret\"\nc \"~other\"").unwrap_err();
    assert_eq!([&path, &private].map(|file| std::fs::read(file).unwrap()), before);
    store.add("b \"~secret\"").unwrap();
    assert_eq!(store.read().unwrap().starts.len(), 2);
    [path, private].iter().for_each(|file| std::fs::remove_file(file).unwrap());
}

#[test]
fn a_private_text_that_cannot_be_written_leaves_no_line() {
    let path = file("private-failing");
    std::fs::write(&path, "a \"kept\"\n").unwrap();
    let mut store = Store::<Notes>::with_keys(&path, "nowhere".into());
    let revision = store.read_versioned().unwrap().1;
    std::fs::create_dir(format!("{path}.private")).unwrap();
    let error = store.add("b \"~secret\"").unwrap_err();
    assert!(error.ends_with("nothing was added"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "a \"kept\"\n");
    let (document, now) = store.read_versioned().unwrap();
    assert_eq!((document.starts.len(), now), (1, revision));
    std::fs::remove_dir(format!("{path}.private")).unwrap();
    store.add("b \"~secret\"").unwrap();
    assert_eq!(store.read().unwrap().starts.len(), 2);
    std::fs::remove_file(format!("{path}.private")).unwrap();
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_kept_document_is_the_same_as_one_read_afresh() {
    let file = file("kept");
    let mut kept = Store::new(&file);
    for text in ["1\n", "1\n2\n", "1\n2\n3", "1\n2\n35\n", "1\n4\n", "1\n4\n2\n", "1\n4\n5\n", "", "7", "7\r\n8\r\n"] {
        std::fs::write(&file, text).unwrap();
        let fresh = TOOL.ask(&mut Store::new(&file), "state", "");
        assert_eq!(TOOL.ask(&mut kept, "state", ""), fresh, "{text:?}");
    }
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn nobody_can_set_the_time_back() {
    let (file, folder) = (file("back"), std::path::PathBuf::from(file("back-cache")));
    let numbers = |from: u32, to: u32| (from..=to).map(|n| format!("{n}\n")).collect::<String>();
    std::fs::write(&file, numbers(1, 3000)).unwrap();
    let store = || Store::<Numbers>::new(&file).with_cache(folder.clone());
    let mut kept = store();
    let before = TOOL.ask(&mut kept, "state", "").unwrap();
    let time = std::fs::metadata(&file).unwrap().modified().unwrap();
    std::fs::write(&file, numbers(1, 2999) + "3001\n").unwrap();
    std::fs::File::options().append(true).open(&file).unwrap().set_modified(time).unwrap();
    let now = TOOL.ask(&mut Store::new(&file), "state", "").unwrap();
    assert!(now != before);
    for mut store in [kept, store()] {
        assert_eq!(TOOL.ask(&mut store, "state", "").unwrap(), now);
    }
    std::fs::remove_file(&file).unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_file_full_of_mistakes_is_told_in_a_few_lines() {
    let file = file("mistakes");
    std::fs::write(&file, "x\n".repeat(5000)).unwrap();
    let error = TOOL.ask(&mut Store::new(&file), "state", "").unwrap_err();
    assert!(error.lines().count() == 11 && error.ends_with("and 4990 more"), "{error}");
    std::fs::write(&file, "x\n".repeat(10)).unwrap();
    assert_eq!(TOOL.ask(&mut Store::new(&file), "state", "").unwrap_err().lines().count(), 10);
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn agents_that_write_at_once_lose_nothing() {
    let file = file("agents");
    let write = || {
        let mut store = Store::new(&file);
        (0..25).for_each(|_| {
            loop {
                let next = store.read().map_or(1, |d: &Numbers| d.last() + 1);
                if store.add(&next.to_string()).is_ok() {
                    break;
                }
            }
        });
    };
    std::thread::scope(|scope| (0..8).for_each(|_| _ = scope.spawn(write)));
    assert_eq!(TOOL.ask(&mut Store::new(&file), "state", "").unwrap(), "200 200");
    let mut store = Store::new(&file);
    let before = std::fs::read(&file).unwrap();
    for wrong in ["201\n202\n5", "5", "", "\n", "201\r202", "201\n\nx"] {
        assert!(TOOL.ask(&mut store, "add", wrong).is_err(), "{wrong:?}");
        assert_eq!(std::fs::read(&file).unwrap(), before);
        assert_eq!(TOOL.ask(&mut store, "state", "").unwrap(), "200 200");
    }
    assert_eq!(TOOL.ask(&mut store, "add", "201\n\n202\n").unwrap(), "added 2");
    assert_eq!(TOOL.ask(&mut store, "state", "").unwrap(), "202 202");
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn a_condition_is_checked_after_other_writers_and_before_the_first_line() {
    let file = file("conditional");
    std::fs::write(&file, "1\n").unwrap();
    let mut stale = Store::<Numbers>::new(&file);
    assert_eq!(stale.read().unwrap().last(), 1);
    Store::<Numbers>::new(&file).add("2").unwrap();
    let refusal = stale.add_if("3\n4", |numbers| {
        assert_eq!(*numbers.settled, 2);
        if numbers.last() == 1 { Ok(()) } else { Err("changed".into()) }
    });
    assert_eq!(refusal, Err("changed".into()));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n2\n");
    assert_eq!(
        stale.add_if("3\n4", |n| {
            assert_eq!(n.last(), 2);
            Ok(())
        }),
        Ok(2)
    );
    assert_eq!(stale.read().unwrap().last(), 4);
    std::fs::remove_file(file).unwrap();
}

#[test]
fn many_lines_are_seen_at_once_or_not_at_all() {
    let file = file("forget-at-once");
    std::fs::write(&file, "").unwrap();
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let mut store = Store::<Numbers>::new(&file);
            for block in 0..60 {
                let lines: Vec<String> = (1..=100).map(|i| (block * 100 + i).to_string()).collect();
                store.add(&(lines.join("\n") + "\n1")).unwrap_err();
                store.add(&lines.join("\n")).unwrap();
            }
        });
        let mut store = Store::<Numbers>::new(&file);
        while !writer.is_finished() {
            assert_eq!(store.read().unwrap().all.len() % 100, 0);
        }
    });
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn a_tool_answers_whatever_it_is_asked() {
    let file = file("tool");
    std::fs::write(&file, "5\n").unwrap();
    let mut store = Store::new(&file);
    let mut ask = |name: &str, argument: &str| TOOL.ask(&mut store, name, argument);
    assert_eq!(ask("state", "").unwrap(), "5 1");
    assert!(ask("add", "6").is_ok() && ask("add", "6").is_err() && ask("rm", "x").is_err() && ask("", "").is_err());
    assert_eq!(ask("say", " ").unwrap_err(), "say needs a word");
    assert_eq!((ask("say", "it").unwrap(), ask("state", "").unwrap()), ("it".into(), "6 2".into()));
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn lines_are_whole_wherever_the_buffer_ends() {
    for length in [1, 100, 65_534, 65_535, 65_536, 65_537, 200_000] {
        let long = "가".repeat(length);
        let text = format!("{long}\r\n\nlast {long}\n");
        let (mut lines, mut at) = (Vec::new(), Vec::new());
        let reader = Text::Memory(format!("{text}begun"));
        let end = reader.lines(0..u64::MAX, |start, line| {
            lines.push(line.to_string());
            at.push(start);
        });
        assert_eq!(end.unwrap(), text.len() as u64);
        assert_eq!(lines, [long.clone(), String::new(), format!("last {long}")]);
        assert_eq!(reader.line(at[2]).unwrap(), lines[2]);
        assert_eq!(reader.line(at[2] + 5).unwrap(), long);
    }
}

#[test]
fn a_table_finds_what_was_put_in_and_nothing_else() {
    let mut table = Table::default();
    for number in 0..5000 {
        assert_eq!(table.find(&number.to_string(), |entry| entry == number), None);
        assert_eq!(table.push(&number.to_string()), number);
    }
    assert!((0..5000).all(|number| table.find(&number.to_string(), |entry| entry == number) == Some(number)));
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

#[test]
fn signed_lines_cant_be_forged_moved_or_copied() {
    let (file, folder, mut store) = signed("forged");
    for number in [2, 5, 7, 13, 20] {
        store.add(&number.to_string()).unwrap();
    }
    assert_eq!(TOOL.ask(&mut store, "state", "").unwrap(), "20 5");
    let text = std::fs::read_to_string(&file).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let refused = |lines: &[&str], why: &str| {
        std::fs::write(&file, lines.join("\n") + "\n").unwrap();
        assert!(Store::<Numbers>::with_keys(&file, folder.clone()).read().is_err(), "{why}");
    };
    for at in 0..lines.len() {
        if at + 1 < lines.len() {
            refused(&[&lines[..at], &lines[at + 1..]].concat(), "a line is gone");
            let mut swapped = lines.clone();
            swapped.swap(at, at + 1);
            refused(&swapped, "lines have changed places");
        }
        let mut changed = lines.clone();
        let other = lines[at].replacen(|c: char| c.is_ascii_digit(), "9", 1);
        if other != lines[at] {
            changed[at] = &other;
            refused(&changed, "a digit is changed");
        }
        changed[at] = sign::split(lines[at]).0;
        if changed[at] != lines[at] {
            refused(&changed, "a signature is gone");
        }
        changed[at] = "# nothing";
        refused(&changed[..lines.len()], "a line is replaced");
    }
    refused(&[&lines[..], &["21"]].concat(), "nobody signed");
    let borrowed = format!("21 ~{}", sign::split(lines[3]).1.unwrap());
    refused(&[&lines[..], &[&borrowed]].concat(), "a signature of another line");
    let other = self::file("other");
    let mut second = Store::<Numbers>::with_keys(&other, folder.clone());
    second.key("boss").unwrap();
    let start = std::fs::read_to_string(&other).unwrap();
    refused(&[&[start.trim_end()], &lines[1..]].concat(), "lines of another document");
    std::fs::remove_file(other).unwrap();
    clean(&file, &folder);
}

#[test]
fn nobody_can_sign_for_another() {
    let (file, folder, mut store) = signed("other-keys");
    let eve = folder.join("eve");
    let mut thief = Store::<Numbers>::with_keys(&file, eve.clone());
    assert!(thief.add("5").unwrap_err().contains("isn't here"));
    let (statement, _) = thief.key("ann").unwrap();
    assert!(thief.add("5").unwrap_err().contains("isn't the one"));
    assert!(thief.add(&statement).is_err(), "only the admin adds keys");
    let (statement, _) = thief.key("boss").unwrap();
    assert!(thief.add(&statement).is_err());
    thief.add("13").unwrap();
    store.add("15").unwrap();
    store.add(&thief.key("ann").unwrap().0).unwrap();
    assert!(store.add("17").is_err());
    thief.add("17").unwrap();
    assert_eq!(TOOL.ask(&mut store, "state", "").unwrap(), "17 3");
    clean(&file, &folder);
}

#[test]
fn keys_come_first_or_never() {
    let (file, folder) = (file("late"), std::path::PathBuf::from(file("late-keys")));
    std::fs::write(&file, "5\n").unwrap();
    let mut store = Store::<Numbers>::with_keys(&file, folder.clone());
    let (statement, added) = store.key("boss").unwrap();
    assert!(!added && store.add(&statement).is_err());
    store.add("6").unwrap();
    for name in ["../boss", ".boss", "", "a/b", "a b"] {
        assert!(store.key(name).is_err(), "{name}");
    }
    let secret = std::fs::metadata(folder.join("boss")).unwrap();
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&secret.permissions()) & 0o777, 0o600);
    std::fs::write(folder.join("boss"), "broken").unwrap();
    assert!(store.key("boss").is_err());
    clean(&file, &folder);
}

#[test]
fn many_signatures_are_verified_and_one_wrong_one_is_found() {
    let (file, folder, mut store) = signed("many");
    let numbers: Vec<String> = (0..5_000).map(|i| (2 * i + 101).to_string()).collect();
    assert_eq!(store.add(&numbers.join("\n")).unwrap(), 5_000);
    let start = std::time::Instant::now();
    assert_eq!(TOOL.ask(&mut Store::with_keys(&file, folder.clone()), "state", "").unwrap(), "10099 5000");
    eprintln!("5000 signatures: {:?}", start.elapsed());
    let text = std::fs::read_to_string(&file).unwrap();
    let at = text.rfind("~").unwrap() + 1;
    let digit = if text.as_bytes()[at] == b'0' { "1" } else { "0" };
    std::fs::write(&file, format!("{}{digit}{}", &text[..at], &text[at + 1..])).unwrap();
    let error = Store::<Numbers>::with_keys(&file, folder.clone()).read().map(|_| ()).unwrap_err();
    assert!(error.contains("line 5002"), "{error}");
    clean(&file, &folder);
}

#[test]
fn a_snapshot_is_the_same_as_the_document() {
    let (file, cache) = (file("cache"), std::path::PathBuf::from(file("cache-folder")));
    let store = || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone());
    let numbers = |store: &mut Store<Numbers>| -> Result<Vec<u64>, String> {
        let numbers = store.read()?;
        assert_eq!(*numbers.settled, numbers.all.len());
        Ok((0..numbers.all.len()).map(|at| numbers.all[at]).collect())
    };
    let write = |numbers: &[u64]| {
        let text: String = numbers.iter().map(|number| format!("{number}\n")).collect();
        std::fs::write(&file, text).unwrap();
    };
    let mut kept = store();
    let mut wanted: Vec<u64> = Vec::new();
    for round in 0..30 {
        match round % 5 {
            0..3 => {
                let more: Vec<u64> = (1..=900 * (round % 7) + 1).map(|i| wanted.last().unwrap_or(&0) + i).collect();
                let lines: Vec<String> = more.iter().map(u64::to_string).collect();
                let count = if round % 2 == 0 { kept.add(&lines.join("\n")) } else { store().add(&lines.join("\n")) };
                assert_eq!(count.unwrap(), lines.len());
                wanted.extend(more);
            }
            3 => {
                wanted.truncate(wanted.len() / 2);
                write(&wanted);
            }
            _ => {
                wanted.iter_mut().for_each(|number| *number += 1);
                write(&wanted);
            }
        }
        assert!(numbers(&mut kept).unwrap() == wanted, "kept, round {round}");
        assert!(numbers(&mut store()).unwrap() == wanted, "opened, round {round}");
    }
    let is_snapshot = |path: &std::path::PathBuf| path.extension().is_some_and(|end| end == "lines");
    let saved = || {
        let files = std::fs::read_dir(&cache).unwrap().map(|entry| entry.unwrap().path());
        files.filter(is_snapshot).collect::<Vec<_>>()
    };
    assert!(saved().len() == 1, "{:?}", saved());
    let (path, bytes) = (saved().remove(0), std::fs::read(&saved()[0]).unwrap());
    for length in [0, 1, 7, 100, bytes.len() / 2, bytes.len() - 8, bytes.len() - 1] {
        std::fs::write(&path, &bytes[..length]).unwrap();
        assert!(numbers(&mut store()).unwrap() == wanted, "cut to {length}");
    }
    std::fs::write(&path, vec![255; bytes.len()]).unwrap();
    assert!(numbers(&mut store()).unwrap() == wanted);
    std::fs::write(&file, (0..5000).map(|i| format!("{}\n", i + 1)).collect::<String>() + "x\n").unwrap();
    assert!(store().read().is_err() && store().read().is_err());
    std::fs::remove_file(&file).unwrap();
    std::fs::remove_dir_all(&cache).unwrap();
}

#[test]
fn a_wrong_signature_is_found_wherever_it_is() {
    let (file, folder, mut store) = signed("places");
    let lines: Vec<String> = (0..2 * CHECKS as u64 + 10).map(|i| (2 * i + 101).to_string()).collect();
    store.add(&lines.join("\n")).unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    let count = text.lines().count();
    for number in [3, CHECKS - 1, CHECKS, CHECKS + 1, CHECKS + 2, CHECKS + 3, 2 * CHECKS + 1, count] {
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        let last = lines[number - 1].pop().unwrap();
        lines[number - 1].push(if last == '0' { '1' } else { '0' });
        std::fs::write(&file, lines.join("\n") + "\n").unwrap();
        let open = || Store::<Numbers>::with_keys(&file, folder.clone()).with_cache(folder.join("cache"));
        for _ in 0..2 {
            let error = open().read().map(|_| ()).unwrap_err();
            assert!(error.contains(&format!("line {number}")), "{number}: {error}");
        }
    }
    clean(&file, &folder);
}

#[test]
fn a_line_without_an_end_is_none() {
    let (file, folder, mut store) = signed("cut");
    store.add("101").unwrap();
    let start = std::fs::read_to_string(&file).unwrap();
    store.add("102").unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    let open = || Store::<Numbers>::with_keys(&file, folder.clone()).with_cache(folder.join("cache"));
    for length in start.len()..text.len() {
        std::fs::write(&file, &text[..length]).unwrap();
        assert_eq!(open().read().unwrap().last(), 101, "{length}");
        let mut next = open();
        next.add("102").unwrap();
        assert_eq!(next.read().unwrap().last(), 102);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text, "{length}");
    }
    std::fs::write(&file, [text.as_bytes(), &[0, 255, 0]].concat()).unwrap();
    let mut kept = open();
    kept.add("103\n105").unwrap();
    assert!(std::fs::read_to_string(&file).unwrap().starts_with(&text));
    let before = TAKEN_IN.get();
    assert_eq!(kept.read().unwrap().last(), 105);
    assert_eq!(TAKEN_IN.get(), before, "it knows what it added");
    assert_eq!(open().read().unwrap().last(), 105);
    let now = std::fs::read_to_string(&file).unwrap() + "106";
    std::fs::write(&file, &now).unwrap();
    let supposed = open().suppose("state", "\n107\n 109\n").unwrap();
    assert_eq!((supposed.last(), *supposed.settled), (109, supposed.all.len()));
    let error = open().suppose("state", "107\n1").map(|_| ()).unwrap_err();
    assert_eq!(error, "statement 2: too small");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), now);
    clean(&file, &folder);
}

#[test]
fn only_what_is_new_is_read() {
    let (file, cache) = (file("new"), std::path::PathBuf::from(file("new-folder")));
    let store = || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone());
    let taken = |work: &mut dyn FnMut()| {
        let before = TAKEN_IN.get();
        work();
        TAKEN_IN.get() - before
    };
    let write = |count: u64| std::fs::write(&file, (1..=count).map(|i| format!("{i}\n")).collect::<String>()).unwrap();
    let mut kept = store();
    let last = |wanted: u64, most: usize| {
        let lines = taken(&mut || assert_eq!(store().read().unwrap().last(), wanted));
        assert!(lines <= most, "another process, {wanted}: {lines}");
        lines
    };
    write(20_000);
    assert_eq!(last(20_000, 20_000), 20_000);
    last(20_000, 0);
    assert_eq!(taken(&mut || _ = store().add("20001\n20002").unwrap()), 2);
    last(20_002, 2);
    last(20_002, 2);
    let more = |from: u64, count: u64| (from..from + count).map(|i| format!("{i}\n")).collect::<String>();
    assert!(taken(&mut || _ = kept.add(&more(20_003, 9000)).unwrap()) <= 9002);
    last(29_002, 0);
    assert_eq!(taken(&mut || _ = kept.add("29003").unwrap()), 1);
    assert_eq!(taken(&mut || assert_eq!(kept.read().unwrap().last(), 29_003)), 0, "what it added itself");
    assert!(kept.add("5").is_err() && kept.add("29004\n5").is_err());
    assert_eq!(kept.read().unwrap().last(), 29_003);
    write(29_010);
    assert_eq!(taken(&mut || assert_eq!(kept.read().unwrap().last(), 29_010)), 7);
    assert!(taken(&mut || _ = store().add(&more(29_011, 9000)).unwrap()) <= 9008);
    kept.reopen();
    assert_eq!(taken(&mut || assert_eq!(kept.read().unwrap().last(), 38_010)), 0);
    write(29_010);
    std::fs::remove_dir_all(&cache).unwrap();
    std::fs::write(&cache, "no folder").unwrap();
    assert_eq!([last(29_010, 29_010), last(29_010, 29_010)], [29_010; 2]);
    store().remember("ann", "lost");
    assert_eq!(store().remembered("ann"), "");
    std::fs::remove_file(&cache).unwrap();
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn nothing_is_added_if_its_private_text_cant_be_kept() {
    let file = file("unkept");
    std::fs::write(&file, "ann \"one\"\n").unwrap();
    std::fs::create_dir_all(format!("{file}.private")).unwrap();
    let mut store = Store::<Notes>::with_keys(&file, "nowhere".into());
    let error = store.add("ann \"two\"\nann \"~secret\"").unwrap_err();
    assert!(error.ends_with("nothing was added"), "{error}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "ann \"one\"\n");
    std::fs::remove_dir(format!("{file}.private")).unwrap();
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn notes_are_kept_apart_and_leave_nothing_else() {
    use std::os::unix::fs::PermissionsExt;
    let (file, cache) = (file("notes"), std::path::PathBuf::from(file("notes-folder")));
    let store = || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone());
    std::fs::write(&file, "1\n").unwrap();
    store().remember("ann", "one");
    store().remember("bob", "two");
    store().remember("ann", "three");
    assert_eq!(["ann", "bob", "eve"].map(|who| store().remembered(who)), ["three", "two", ""]);
    let files: Vec<_> = std::fs::read_dir(&cache).unwrap().map(|entry| entry.unwrap().metadata().unwrap()).collect();
    assert_eq!(files.len(), 2);
    assert!(files.iter().all(|about| about.permissions().mode() & 0o77 == 0));
    assert_eq!(std::fs::metadata(&cache).unwrap().permissions().mode() & 0o77, 0);
    clean(&file, &cache);
}

#[test]
fn signed_documents_go_on_from_a_snapshot() {
    let (file, folder, mut store) = signed("signed-cache");
    let cache = folder.join("cache");
    let lines: Vec<String> = (1..5000).map(|i| (2 * i + 1).to_string()).filter(|n| n != "13").collect();
    store.add(&lines.join("\n")).unwrap();
    let open = || Store::<Numbers>::with_keys(&file, folder.clone()).with_cache(cache.clone());
    assert_eq!(open().read().unwrap().last(), 9999);
    open().add("10001").unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, format!("{text}10003 ~{}\n", "0".repeat(128))).unwrap();
    assert!(open().read().is_err());
    std::fs::write(&file, &text).unwrap();
    assert_eq!(Store::<Numbers>::with_keys(&file, folder.clone()).read().unwrap().last(), 10001);
    clean(&file, &folder);
}

#[test]
fn a_shell_takes_no_quotes_away() {
    for (tool, words, wanted) in [
        ("add", &["note", "n", "by", "ann", "it is late"][..], "note n by ann \"it is late\""),
        ("add", &["note n by ann \"it is late\""], "note n by ann \"it is late\""),
        ("add", &["note n", "\"it is late\""], "\"note n\" \"it is late\""),
        ("add", &["retract n by ann"], "retract n by ann"),
        ("say", &["it is", "late"], "it is late"),
        ("note", &["n", "by", "ann", "it is late"], "n by ann \"it is late\""),
    ] {
        assert_eq!(joined(tool, words), wanted);
    }
}

#[test]
fn a_batch_answers_in_order() {
    let _alone = SAYS.lock();
    let file = file("batch");
    std::fs::write(&file, "").unwrap();
    let mut store = Store::new(&file);
    let requests: String = (1..=300).map(|i| format!("add {i}\n{}", "state\n".repeat(i % 90))).collect();
    let mut wanted = Vec::new();
    for i in 1..=300 {
        wanted.push(r#"{"added":1}"#.to_string());
        wanted.extend(std::iter::repeat_n(format!("[{i},{i}]"), i % 90));
    }
    assert_eq!(TOOL.batch(&mut store, &requests), wanted.join("\n"));
    let mixed = TOOL.batch(&mut store, "add 5\n\nnothing x\nbatch state\nstate");
    let mixed: Vec<Value> = mixed.lines().map(|line| line.parse().unwrap()).collect();
    let codes: Vec<&Value> = mixed[..3].iter().map(|said| &said["error"]).collect();
    assert_eq!(codes, ["refused", "no_tool", "batch_in_batch"]);
    assert!(mixed.len() == 4 && mixed[3] == json!([300, 300]), "{mixed:?}");
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn answers_are_short() {
    let same = |value: Value, said: &str| assert_eq!(crate::plain::plain(&value), said);
    same(json!({"cost": 0, "late": false, "lacks": [], "open": true, "who": "ann"}), "cost 0, open, who ann");
    same(json!({"steps": [{"by": "ann", "n": 1}, {"by": "b b", "n": null}]}), r#"steps [by n: ann 1; "b b" -]"#);
    same(json!({"a": ["x", "-", "y,z"], "b": {"c": 1}}), r#"a [x "-" "y,z"], b (c 1)"#);
    same(json!({"a": []}), "nothing");
    let many = |value: Value| json!({"all": vec![value; 5000]});
    assert!(crate::plain::plain(&many(json!(1))).ends_with("1 1 and 4900 more]"));
    assert!(crate::plain::plain(&many(json!({"a": 1, "b": "x"}))).ends_with("1 x; 1 x and 4900 more]"));
    same(json!(["x".repeat(500)]), &"x".repeat(500));
    same(json!("x".repeat(507)), &format!("\"{} .. and 7 more bytes\"", "x".repeat(500)));
    assert!(events::name(&"x".repeat(100), 100).is_ok() && events::name(&"x".repeat(101), 100).is_err());
    let said = crate::plain::plain(&json!({"text": "{e9}\" ".repeat(90_000)}));
    assert!(said.len() < 1500 && said.ends_with("more bytes\""), "{said}");
}

#[test]
fn an_answer_says_what_it_leaves_out() {
    let data = |value| crate::plain::data(value, &crate::private::Private::new("nowhere"));
    let all =
        json!({"cost":0,"late":false,"lacks":[],"none":{"a":null},"open":true,"steps":[{"by":"ann","n":null}, null]});
    assert_eq!(data(all), json!({"cost":0,"open":true,"steps":[{"by":"ann"}, null]}));
    let many = data(json!({"all":vec![1; 5000]}));
    assert_eq!((many["all"].as_array().unwrap().len(), &many["all"][100]), (101, &json!({"cut":4900})));
    assert_eq!(data(json!(["서".repeat(501)]))[0], json!({"start":"서".repeat(500),"cut":3}));
}

#[test]
fn an_error_is_one_value_with_a_code() {
    let known = json!({"error":"no_tool","tool":"x"});
    assert_eq!(crate::fault(&known.to_string()), known);
    for (said, wanted) in [
        ("a: b", json!({"error":"refused","because":"a: b"})),
        ("order_reserved: x by y", json!({"error":"order_reserved","because":"x by y"})),
        ("statement 12: no kind", json!({"error":"refused","because":"no kind","statement":12})),
        (
            "statement 2: ledger_changed: ask again",
            json!({"error":"ledger_changed","because":"ask again","statement":2}),
        ),
        ("{\"cost\":1}", json!({"error":"refused","because":"{\"cost\":1}"})),
    ] {
        assert_eq!(crate::fault(said), wanted);
    }
}

// Run by the next test: a call as a program gets it.
#[test]
fn call_child() {
    let Ok(args) = std::env::var("LINES_CALL_CHILD") else { return };
    println!();
    let done = TOOL.run(args.split_terminator('|').map(String::from).collect());
    std::process::exit(i32::from(done != std::process::ExitCode::SUCCESS));
}

#[test]
fn a_program_prints_only_values() {
    let path = file("values");
    std::fs::write(&path, "5\n7").unwrap();
    let call = |args: &str, input: &str| {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["tests::call_child", "--exact", "--nocapture", "--test-threads=1", "-q"]);
        command.env("LINES_CALL_CHILD", args).env("LINES_CACHE", format!("{path}.cache"));
        let pipes = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = pipes.spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let done = child.wait_with_output().unwrap();
        let values = |text: Vec<u8>| -> Vec<Value> {
            let text = String::from_utf8(text).unwrap();
            let lines = text.lines().filter(|line| !line.is_empty() && !line.starts_with("running "));
            lines.map(|line| line.parse().unwrap_or_else(|_| panic!("{args}: {line}"))).collect()
        };
        (done.status.success(), values(done.stdout), values(done.stderr))
    };
    let unfinished = json!({"warning":"last_line_not_counted","file":path,"count":1});
    assert_eq!(call(&format!("{path}|state"), ""), (true, vec![json!([5, 1])], vec![unfinished]));
    let removed = json!({"warning":"last_line_taken_out","file":path,"count":1});
    let (done, said, warned) = call(&format!("{path}|add|6"), "");
    assert!(done && said == [json!({"added":1})] && warned.contains(&removed), "{said:?} {warned:?}");
    let help = call("", "").1.remove(0);
    assert!(help["calls"].as_array().is_some_and(|calls| calls.len() == TOOL.questions.len()), "{help}");
    for (args, code) in
        [("nothing", "no_tool"), ("say", "no_argument"), ("add|x", "refused"), ("forget|x", "no_such_text")]
    {
        let (done, said, _) = call(&format!("{path}|{args}"), "");
        assert!(!done && said.len() == 1 && said[0]["error"] == code, "{args}: {said:?}");
    }
    let (done, said, _) = call(&format!("{path}|batch|-"), "state\nadd x\nbatch state\n");
    assert!(done && said.len() == 3 && said[0] == json!([6, 2]) && said[1]["error"] == "refused", "{said:?}");
    assert_eq!(call(&format!("{path}|batch|-"), "").1, Vec::<Value>::new());
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn nothing_prints_prose() {
    let prints = [
        "println!(\"{}\", fault(&error));",
        "eprintln!(\"{}\", json!({\"warning\":code,\"file\":file,\"count\":count}));",
        "eprintln!(\"{}\", serde_json::json!({\"round\": round, \"seed\": seed, \"test\": test}));",
        "println!(\"{{\\\"round\\\":{round},\\\"seed\\\":{seed},\\\"result\\\":{result:?}}}\");",
    ];
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src")).unwrap() {
        let path = entry.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        let used = text.split("#[test]").next().unwrap().lines().map(str::trim);
        for line in used.filter(|line| line.contains("println!(") && !path.ends_with("tests.rs")) {
            assert!(prints.contains(&line), "{path:?} prints: {line}");
        }
    }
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

#[test]
fn a_store_with_only_marks_never_tells_a_private_text() {
    let path = file("only-marks");
    let private = format!("{path}.private");
    let open = || Store::<Notes>::with_keys(&path, "nowhere".into());
    let mut guarded = open().with_only_marks();
    for (mut store, text) in [(open(), "one secret"), (open().with_only_marks(), "two secret")] {
        store.add(&format!("a \"~{text}\"")).unwrap();
    }
    guarded.add("b \"~three secret\"").unwrap();
    let log = std::fs::read_to_string(&path).unwrap();
    assert_eq!(NOTES.ask(&mut open(), "all", "").unwrap().matches(" secret").count(), 3, "who has the folder reads it");
    assert_eq!(NOTES.data(&mut open(), "all", "").unwrap().matches(" secret").count(), 3);
    let batch = NOTES.batch(&mut guarded, "all\nall\nbatch all");
    let none = NOTES.data(&mut guarded, "none", "").unwrap_err();
    let marks: Vec<_> = log.split("\"~").skip(1).map(|rest| &rest[..32]).collect();
    for said in [NOTES.data(&mut guarded, "all", "").unwrap(), NOTES.ask(&mut guarded, "all", "").unwrap(), batch] {
        assert!(marks.len() == 3 && marks.iter().all(|mark| said.contains(mark)), "{said}");
        assert!(!said.contains("secret") && !none.contains("secret"), "{said}");
    }
    [path, private].iter().for_each(|file| std::fs::remove_file(file).unwrap());
}

#[test]
fn a_forgotten_text_is_nowhere_and_the_document_holds() {
    let folder = std::path::PathBuf::from(file("forget"));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("notes").to_str().unwrap().to_string();
    let open = || Store::<Notes>::with_keys(&path, folder.join("keys")).with_cache(folder.join("cache"));
    let mut store = open();
    store.key("ann").unwrap();
    let many: String = (0..2000).map(|i| format!("n{i} \"text {i}\"\n")).collect();
    let secret = "Call Ann at 555 0100, ~ any day";
    store.add(&format!("{many}a \"~{secret}\"\nb \"~{secret}\"\nc \"~keep this\"")).unwrap();
    let log = || std::fs::read_to_string(&path).unwrap();
    let marks =
        |log: String| log.lines().filter(|l| l.contains("\"~")).map(|l| l[2..37].to_string()).collect::<Vec<_>>();
    let before = marks(log());
    assert!(
        !log().contains("555 0100") && before.len() == 3 && before[0] != before[1],
        "two marks of one text can't be matched"
    );

    let said = NOTES.ask(&mut open(), "all", "").unwrap();
    assert_eq!(said.matches(secret).count(), 2, "everybody who has the file can read it");
    assert!(NOTES.ask(&mut store, "forget", "Call Ann").is_err(), "a part of a text isn't enough");
    let seal = |text: &str| crate::private::Private::seal(text).map(|(statement, _)| statement.into_owned());
    assert!(seal("c \"Call ~555 0100~ first\"").unwrap_err().contains("only a whole text"));
    let plain = "c \"It takes ~5 or ~6 days\"";
    assert_eq!(seal(plain).unwrap(), plain, "nothing is hidden here");
    let _alone = SAYS.lock();
    assert_eq!(NOTES.batch(&mut store, &format!("forget {secret}")), r#"{"forgot":2}"#);
    for mut store in [store, open()] {
        let said = NOTES.ask(&mut store, "all", "").unwrap();
        assert!(!said.contains("555 0100") && said.contains("keep this") && said.contains(before[0].trim_matches('"')));
        assert_eq!(store.read().unwrap().starts.len(), 2003);
    }
    assert!(!all_files(&folder).contains("555 0100"), "not in the snapshots either");
    std::fs::remove_dir_all(folder.join("cache")).unwrap();
    open().add("d \"more\"").unwrap();
    assert_eq!(marks(log()), before);
    std::fs::remove_dir_all(&folder).unwrap();
}

fn shared(name: &str) -> (std::path::PathBuf, String, impl Fn(&str) -> Store<Notes>) {
    let folder = std::path::PathBuf::from(file(name));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("notes").to_str().unwrap().to_string();
    let (document, keys) = (path.clone(), folder.clone());
    let of = move |who: &str| Store::<Notes>::with_keys(&document, keys.join(who));
    assert!(of("boss").key("boss").unwrap().1);
    for who in ["ann", "bob"] {
        let (statement, _) = of(who).key(who).unwrap();
        of("boss").add(&statement).unwrap();
    }
    (folder, path, of)
}

#[test]
fn only_who_signed_a_text_or_the_admin_can_forget_it() {
    let (folder, path, of) = shared("who");
    let forget = |who: &str, text: &str| NOTES.ask(&mut of(who), "forget", text);
    let refused = |who: &str, text: &str| {
        let before = std::fs::read(format!("{path}.private")).unwrap();
        assert!(forget(who, text).unwrap_err().contains("signed_by_others"), "{who}: {text}");
        assert_eq!(std::fs::read(format!("{path}.private")).unwrap(), before);
    };
    of("ann").add("ann \"~both\"\nann \"~hers\"\nann \"~hers\"\nann \"~old\"\nanybody \"~free\"").unwrap();
    of("bob").add("bob \"~both\"\nbob \"~his\"").unwrap();
    refused("bob", "hers");
    refused("ann", "his");
    refused("nobody", "hers");
    for name in ["ann", "bob", "boss"] {
        of("eve").key(name).unwrap();
    }
    refused("eve", "hers");
    assert_eq!(forget("ann", "hers").unwrap(), "forgot 2");
    assert!(forget("ann", "hers").unwrap_err().contains("no_such_text"));

    assert_eq!(forget("bob", "both").unwrap(), "forgot 1, signed_by_others 1");
    assert_eq!(NOTES.ask(&mut of("bob"), "all", "").unwrap().matches("both").count(), 1);
    refused("bob", "both");
    assert_eq!(forget("boss", "both").unwrap(), "forgot 1");
    assert_eq!(forget("boss", "his").unwrap(), "forgot 1");
    assert_eq!(forget("nobody", "free").unwrap(), "forgot 1");

    let (statement, _) = of("new").key("ann").unwrap();
    of("boss").add(&statement).unwrap();
    refused("ann", "old");
    assert_eq!(forget("new", "old").unwrap(), "forgot 1");
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_forged_line_or_mark_gives_no_right_to_forget_and_takes_none() {
    let (folder, path, of) = shared("forged-marks");
    let forget = |who: &str| NOTES.ask(&mut of(who), "forget", "hers");
    of("ann").add("ann \"~hers\"").unwrap();
    let log = || std::fs::read_to_string(&path).unwrap();
    let right = log();
    let at = right.find("\"~").unwrap() + 2;
    let mark = &right[at..at + 32];
    let line = right.lines().last().unwrap();
    let lines = right.strip_suffix(&format!("{line}\n")).unwrap();
    for wrong in [
        format!("{right}bob \"~{mark}\"\n"),
        format!("{right}{}\n", line.replacen("ann", "bob", 1)),
        format!("{lines}{}\n", line.replacen("ann", "bob", 1)),
        format!("{lines}bob \"~{mark}\"\n{line}\n"),
        format!("{lines}anybody \"~{mark}\"\n{line}\n"),
    ] {
        std::fs::write(&path, &wrong).unwrap();
        assert!(forget("bob").is_err(), "{wrong}");
        assert!(std::fs::read_to_string(format!("{path}.private")).unwrap().contains("hers"), "{wrong}");
    }
    std::fs::write(&path, &right).unwrap();
    of("bob").add(&format!("bob \"see ~{mark}\"\nanybody \"see ~{mark}\"\nbob \"~{mark}\"")).unwrap();
    assert_eq!(log().matches(mark).count(), 3);
    assert!(forget("bob").unwrap_err().contains("signed_by_others"));
    assert_eq!(forget("ann").unwrap(), "forgot 1", "Bob can't keep her from it");
    of("ann").add("ann \"~hers\"").unwrap();
    std::fs::write(&path, lines).unwrap();
    assert_eq!(forget("bob").unwrap(), "forgot 1");
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn without_keys_everybody_can_forget_even_if_the_document_is_wrong() {
    let path = file("no-keys");
    std::fs::write(&path, "").unwrap();
    let mut store = Store::<Notes>::with_keys(&path, "none".into());
    store.add("ann \"~one\"\nbob \"~one\"\nbob \"~two\"").unwrap();
    assert_eq!(NOTES.ask(&mut store, "forget", "one").unwrap(), "forgot 2");
    std::fs::write(&path, b"wrong \xff\n").unwrap();
    assert_eq!(NOTES.ask(&mut store, "forget", "two").unwrap(), "forgot 1");
    std::fs::remove_file(format!("{path}.private")).unwrap();
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn a_private_text_cant_be_changed_and_a_wrong_addition_leaves_none() {
    let path = file("private");
    let private = format!("{path}.private");
    _ = std::fs::remove_file(&private);
    std::fs::write(&path, "").unwrap();
    let open = || Store::<Notes>::with_keys(&path, "none".into());
    for wrong in ["a \"~one\"\nwrong", "a \"~one\" b", "a \"~o\"ne\"", "a \"~\""] {
        assert!(open().add(wrong).is_err(), "{wrong}");
        assert!(std::fs::read_to_string(&private).unwrap_or_default().is_empty(), "{wrong}");
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    open().add(&format!("a \"~{}\"", "long ".repeat(9000))).unwrap();
    assert!(NOTES.ask(&mut open(), "all", "").unwrap().len() < 600, "a private text is as short as others");
    std::fs::remove_file(&private).unwrap();
    std::fs::write(&path, "").unwrap();
    open().add("a \"~yes\"").unwrap();
    let kept = std::fs::read_to_string(&private).unwrap();
    std::fs::write(&private, kept.replace("yes", "no!")).unwrap();
    let said = NOTES.ask(&mut open(), "all", "").unwrap();
    assert!(!said.contains("no!"), "{said}");
    std::fs::remove_file(&private).unwrap();
    assert!(!NOTES.ask(&mut open(), "all", "").unwrap().contains("yes"), "a lost file is all forgotten");
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn agents_that_add_and_forget_at_once_lose_nothing_else() {
    let path = file("at-once");
    std::fs::write(&path, "").unwrap();
    let open = || Store::<Notes>::with_keys(&path, "none".into());
    thread::scope(|scope| {
        for agent in 0..6 {
            scope.spawn(move || {
                for i in 0..40 {
                    open().add(&format!("x \"~{agent} {i}\"")).unwrap();
                    if i % 2 == 0 {
                        assert_eq!(open().forget(&format!("{agent} {i}")), Ok((1, 0)));
                    }
                }
            });
        }
    });
    let said = NOTES.ask(&mut open(), "all", "").unwrap();
    for (agent, i) in (0..6).flat_map(|agent| (0..40).map(move |i| (agent, i))) {
        assert_eq!(said.contains(&format!("\"{agent} {i}\"")), i % 2 == 1, "{agent} {i}");
    }
    std::fs::remove_file(format!("{path}.private")).unwrap();
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn a_call_and_an_answer_are_one_line() {
    let calls: Vec<_> = crate::calls(" why a \n\ncount\nfind  b c").collect();
    assert_eq!(calls, [("why", "a"), ("count", ""), ("find", " b c")]);
    assert_eq!(crate::line(Ok("[1]".into())), "[1]");
    assert_eq!(crate::line(Err("a\nb".into())), r#"{"because":"a\nb","error":"refused"}"#);
}

#[test]
fn what_is_over_is_found_again() {
    let mut log = crate::Log::<(u32, String)>::default();
    let all: Vec<_> = (0..3000u32).map(|n| (format!("k{n}"), (n, format!("thing {n}")))).collect();
    let save = |log: &mut crate::Log<_>| {
        let path = std::env::temp_dir().join(format!("log-{}", std::process::id()));
        crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        let mut again = crate::Log::default();
        crate::array::open(&mut again.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(path).unwrap();
        again
    };
    for (key, thing) in &all {
        if thing.0 % 1000 == 500 {
            log = save(&mut log);
        }
        assert!(!log.has(key));
        let groups = [&*format!("g{}", thing.0 % 7), &*format!("g{}", thing.0 / 100), "all"];
        if thing.0 % 2 == 0 {
            let prepared = crate::Log::prepare(thing).unwrap();
            assert!(!log.has(key));
            log.commit(key, groups, prepared);
        } else {
            log.push(key, groups, thing).unwrap();
        }
    }
    assert!(all.iter().all(|(key, thing)| log.get(key).as_ref() == Some(thing)));
    assert!(log.get("k3000").is_none() && log.get("g1").is_none() && log.of(0, "g7").next().is_none());
    assert_eq!(log.all().collect::<Vec<_>>(), all);
    let of = |is_in: &dyn Fn(u32) -> bool| all.iter().rev().filter(|(_, t)| is_in(t.0)).cloned().collect::<Vec<_>>();
    assert_eq!(log.of(0, "g3").collect::<Vec<_>>(), of(&|n| n % 7 == 3));
    assert_eq!(log.of(1, "g3").collect::<Vec<_>>(), of(&|n| n / 100 == 3));
    assert_eq!(log.of(2, "all").collect::<Vec<_>>(), of(&|_| true));
}

#[test]
fn names_with_the_same_hash_are_kept_apart() {
    let mut log = crate::Log::<u32>::default();
    let name = |n: u32| format!("n{n}");
    for n in 0..200_000 {
        assert!(!log.has(&name(n)));
        log.push(&name(n), [&name(n), "", ""], &n).unwrap();
    }
    assert!((0..200_000).all(|n| log.get(&name(n)) == Some(n) && log.of(0, &name(n)).map(|(_, n)| n).eq([n])));
}

#[test]
fn a_map_on_disk_is_like_one_in_memory() {
    let path = std::env::temp_dir().join(format!("map-{}", std::process::id()));
    let (mut map, mut wanted) = (crate::Map::<u64>::default(), std::collections::BTreeMap::new());
    let mut dice = Dice(1);
    for step in 0..6000u64 {
        let key = format!("k{}", dice.roll(400));
        if dice.roll(3) == 0 {
            map.remove(&key);
            wanted.remove(&key);
        } else {
            if step % 2 == 0 {
                map.insert(key.as_str().into(), step);
            } else {
                map.update(key.as_str().into(), |there| {
                    assert_eq!(*there, wanted.get(&key).copied());
                    *there = Some(step);
                });
            }
            wanted.insert(key.clone(), step);
        }
        if step % 700 == 350 {
            crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
            map = crate::Map::default();
            crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
            std::fs::remove_file(&path).unwrap();
        }
        let from = format!("k{}", dice.roll(400));
        assert_eq!(map.get(&from), wanted.get(&from).copied());
        assert_eq!(map.has(&from), wanted.contains_key(&from));
        if step % 20 == 0 {
            let there: Vec<_> = map.from(&from).map(|(key, value)| (key.to_string(), value)).collect();
            assert_eq!(there, wanted.range(from..).map(|(k, v)| (k.clone(), *v)).collect::<Vec<_>>());
        }
    }
}

#[test]
fn slow_work_is_saved() {
    let (file, cache) = (file("slow"), std::path::PathBuf::from(file("slow-folder")));
    let store = || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone());
    let is_saved = || all_files(&cache).len() > 1;
    for (start, added) in [("1\n", SLOW), ("777777\n", "777778")] {
        std::fs::write(&file, start).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        if start.len() > 2 {
            store().read().unwrap();
        } else {
            store().add(added).unwrap();
        }
        assert!(is_saved(), "{start:?} and {added}");
        assert_eq!(store().read().unwrap().all.len(), if start.len() > 2 { 1 } else { 2 });
        clean(&file, &cache);
    }
}

#[test]
fn nobody_vouches_for_a_changed_start() {
    let (file, cache) = (file("vouch"), std::path::PathBuf::from(file("vouch-folder")));
    let store = || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone());
    let first = |store: &mut Store<Numbers>| store.read().map(|d| (d.all[0], d.all.len())).unwrap();
    std::fs::write(&file, (0..3000).map(|i| format!("{}\n", i + 10)).collect::<String>()).unwrap();
    assert_eq!(first(&mut store()), (10, 3000));
    let mut kept = store();
    assert_eq!(first(&mut kept), (10, 3000));
    store().add("4000").unwrap();
    assert_eq!(first(&mut store()), (10, 3001));
    for (round, start) in ["07", "08", "09"].into_iter().enumerate() {
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, text.replacen(&text[..2], start, 1)).unwrap();
        if round == 1 {
            store().add(&format!("{}", 5000 + round)).unwrap();
        }
        let wanted = (start.parse().unwrap(), 3001 + usize::from(round > 0));
        assert_eq!((first(&mut store()), first(&mut kept)), (wanted, wanted));
        assert_eq!(first(&mut store()), wanted);
    }
    store().add("5500").unwrap();
    assert_eq!(first(&mut kept).1, 3003);
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text.replace("\n5500\n", "\n6001\n")).unwrap();
    let last = |store: &mut Store<Numbers>| store.read().map(|d| d.all[d.all.len() - 1]).unwrap();
    assert_eq!((last(&mut store()), last(&mut store()), last(&mut kept)), (6001, 6001, 6001));
    clean(&file, &cache);
}

#[test]
fn a_table_of_events_is_a_language() {
    use crate::events::{By, Event, signer, usage, words};
    let events = [
        Event("pay WHO NAME N [WHO] [HASH]", By::Word(1), "pays"),
        Event("day", By::Admin, "a day"),
        Event("check HEX", By::Nobody, "adds a program"),
    ];
    assert_eq!(usage(&events), "pay WHO NAME N [WHO] [HASH], day, check HEX");
    for (line, count) in [("", 0), ("# day", 0), ("day # x", 1), ("pay a b 1", 4), ("pay a b.c-1 x/y d e/f", 6)] {
        assert_eq!(words(&events, line).map(|words| words.len()), Ok(count), "{line}");
    }
    for (line, wrong) in [
        ("pays a b 1", "no event pays"),
        ("pay a b", "write it as `pay WHO"),
        ("pay a b 1 c d e", "write it as `pay WHO"),
        ("day 2", "write it as `day`"),
        ("pay a/b c 1", "a/b isn't a name"),
        ("pay a b 1 c/d", "c/d isn't a name"),
    ] {
        assert!(words(&events, line).is_err_and(|e| e.starts_with(wrong)), "{line}");
    }
    let signed = |line| match signer(&events, line) {
        Signer::Name(who) => who.to_string(),
        Signer::Admin => "ADMIN".into(),
        Signer::Nobody => "NOBODY".into(),
    };
    let by = ["pay a b 1", "pay", "day", "what a b", "check 00", "", "# pay a"].map(signed);
    assert_eq!(by, ["a", "ADMIN", "ADMIN", "ADMIN", "NOBODY", "NOBODY", "NOBODY"]);
    let mut dice = Dice(1);
    let lines: BTreeSet<String> = (0..200).map(|_| dice.event(&events, &mut |word| word.to_lowercase())).collect();
    assert!(lines.iter().all(|line| words(&events, line).is_ok()), "{lines:?}");
    assert!(lines.contains("day") && lines.iter().any(|line| line.ends_with("who hash")), "{lines:?}");
}

#[test]
fn rounds_are_the_same_whoever_plays_them() {
    let play = |round, dice: &mut Dice| [1, round, dice.roll(1000)];
    let first = rounds(1000, play);
    assert_eq!((first[0], first[1], first), (1000, 499_500, rounds(1000, play)));
    assert!((450_000..550_000).contains(&first[2]), "{first:?}");
    assert_eq!(Dice::for_round(1729).0, 3667222633622701546);
    assert_eq!(Dice::for_round(u64::MAX).0, 0);
    let total = rounds(20_000, |r, dice| {
        let seed = (r + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        assert_eq!(dice.0, seed);
        assert_eq!(Dice::for_round(r).0, seed);
        [1, r]
    });
    assert_eq!(total, [20_000, 199_990_000]);
    for failed in [0, 25, 49] {
        let original = std::panic::catch_unwind(|| {
            rounds(50, |round, dice| {
                dice.roll(10);
                if round == failed {
                    std::panic::panic_any(round);
                }
                [1]
            })
        })
        .unwrap_err();
        assert_eq!(original.downcast_ref::<u64>(), Some(&failed));
    }
}

#[derive(Default)]
struct Count<const EACH: u64, const CODE: usize> {
    text: Option<Text>,
    count: Whole<u64>,
}

impl<const EACH: u64, const CODE: usize> Document for Count<EACH, CODE> {
    const SOURCE: &'static str = ["", "one", "two"][CODE];

    fn new(text: Text) -> Self {
        Count { text: Some(text), count: Whole::default() }
    }

    fn text(&mut self) -> &mut Text {
        self.text.as_mut().unwrap()
    }

    fn check(&self, _: &str) -> Result<(), String> {
        Ok(())
    }

    fn add(&mut self, _: u64, _: &str) -> Result<(), String> {
        *self.count += EACH;
        Ok(())
    }

    fn parts(&mut self) -> Vec<&mut dyn Part> {
        vec![&mut self.count]
    }

    fn signer<'a>(&self, _: &'a str) -> Signer<'a> {
        Signer::Nobody
    }
}

#[test]
fn a_snapshot_is_only_for_the_code_that_made_it() {
    let (file, cache) = (file("code"), std::env::temp_dir().join(format!("lines-code-{}.cache", std::process::id())));
    std::fs::write(&file, "a\n".repeat(5000)).unwrap();
    fn count<const EACH: u64, const CODE: usize>(file: &str, cache: &std::path::Path) -> u64 {
        let mut store = Store::<Count<EACH, CODE>>::with_keys(file, "nowhere".into()).with_cache(cache.into());
        *store.read().unwrap().count
    }
    let saved =
        || std::fs::read_dir(&cache).unwrap().flatten().filter(|f| f.path().extension() == Some("lines".as_ref()));
    for (read, expected) in [
        (count::<1, 0> as fn(&str, &std::path::Path) -> u64, (5000, 1)),
        (count::<1, 1>, (5000, 2)),
        (count::<1, 2>, (5000, 3)),
        (count::<2, 1>, (10000, 4)),
        (count::<1, 1>, (5000, 4)),
    ] {
        assert_eq!((read(&file, &cache), saved().count()), expected);
    }
    let program = std::env::current_exe().unwrap();
    let has_program = |code: String| code.contains(program.to_str().unwrap());
    assert!(has_program(snapshot::code::<Count<1, 0>>().unwrap()));
    assert!(!has_program(snapshot::code::<Count<1, 1>>().unwrap()));
    std::fs::remove_dir_all(&cache).unwrap();
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn who_is_stopped_halfway_has_added_nothing() {
    let path = file("halfway");
    std::fs::write(&path, "1\n").unwrap();
    let statements = format!("{SLOW}\n777778\n");
    let text = || std::fs::read_to_string(&path).unwrap();
    let writer = std::thread::spawn({
        let (path, statements) = (path.clone(), statements.clone());
        move || Store::<Numbers>::with_keys(&path, "nowhere".into()).add(&statements).unwrap()
    });
    while !writer.is_finished() {
        let now = text();
        assert!(now == "1\n" || now == format!("1\n{statements}"), "{now}");
    }
    assert_eq!((writer.join().unwrap(), text()), (2, format!("1\n{statements}")));
    std::fs::remove_file(&path).unwrap();
}

static SAYS: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn an_answer_is_out_at_once_and_what_it_says_is_kept() {
    let _alone = SAYS.lock();
    let path = file("kept-before");
    let both = [path.clone(), format!("{path}.private")];
    let number = |about: std::fs::Metadata| std::os::unix::fs::MetadataExt::ino(&about);
    let waits = || {
        let written = crate::WRITTEN.lock().unwrap();
        let written: Vec<u64> = written.iter().map(|file| number(file.metadata().unwrap())).collect();
        both.iter().filter(|path| written.contains(&number(std::fs::metadata(path).unwrap()))).count()
    };
    let mut store = Store::<Notes>::with_keys(&path, "nowhere".into());
    store.add("a \"~one\"").unwrap();
    assert_eq!((say("added 1".into()), SAID.load(Relaxed)), ("added 1".into(), NOBODY));
    assert_eq!(waits(), 0, "nobody waits for an answer");
    SAID.store(0, Relaxed);
    store.add("b \"~two\"").unwrap();
    assert_eq!(waits(), 2);
    assert_eq!(say("added 1".into()), "added 1");
    assert!(SAID.swap(NOBODY, Relaxed) >= "added 1\n".len());
    assert_eq!(waits(), 0);
    both.iter().for_each(|path| std::fs::remove_file(path).unwrap());
}

#[test]
fn large_batches_drain_by_capacity_and_keep_order_across_flushes() {
    let path = file("drained");
    let sink = File::create(&path).unwrap();
    let (out, said) = sync_channel(WAITING);
    let mut output = Output { out, writer: thread::spawn(move || give_out(&said, sink)), bytes: 0 };
    let mut expected = String::new();
    for size in [WINDOW - 1, 1, WINDOW + 1, 0, 3] {
        let mut answer = String::with_capacity(size);
        if size > WINDOW {
            answer.push_str(&"가".repeat(size / 3));
        } else if size > 0 {
            answer.push('x');
        }
        expected.push_str(&answer);
        expected.push('\n');
        output.send(answer, Vec::new());
        if size == 1 || size > WINDOW {
            assert_eq!(output.bytes, 0);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        }
    }
    drop(output.out);
    output.writer.join().unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn disconnected_output_releases_a_large_sender() {
    let (out, said) = sync_channel(WAITING);
    let writer = thread::spawn(move || drop(said));
    let mut output = Output { out, writer, bytes: 0 };
    output.send("x".repeat(WINDOW), Vec::new());
    output.send("x".repeat(WINDOW), Vec::new());
    output.writer.join().unwrap();
}

#[test]
fn no_name_looks_like_another_one() {
    for name in ["bob", "Bob-2.x", "김철수"] {
        assert_eq!(events::name(name, 100), Ok(name));
    }
    let others = [
        "b\u{43e}b",
        "\u{1100}\u{1175}\u{11b7}",
        "b\u{f3}b",
        "bo\u{301}b",
        "\u{ff42}ob",
        "bo\u{200b}b",
        "a_b",
        "\u{3163}",
    ];
    for name in others {
        assert!(events::name(name, 100).unwrap_err().contains("can look like these"), "{name}");
    }
}

#[test]
fn a_later_snapshot_is_a_copy_and_others_are_told() {
    let (file, cache) = (file("copied"), std::path::PathBuf::from(file("copied-folder")));
    let store = || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone());
    let numbers = |from: u64, to: u64| (from..to).map(|n| format!("{n}\n")).collect::<String>();
    let saved = || snapshot::open::<Numbers>(&cache, &file).unwrap();
    store().add(&numbers(1, 10000)).unwrap();
    let before = saved();
    let mut adds = store();
    adds.add(&numbers(10000, 19000)).unwrap();
    let after = saved();
    assert_eq!((before.read.lines, after.read.lines), (9999, 18999));
    let start = |state: &crate::store::State<Numbers>| state.saved.as_ref().unwrap().places.last().unwrap()[0];
    assert_eq!(start(&before), start(&after), "each part has the place that it had");
    let is_told = || {
        let stamp = store().stamp().unwrap();
        snapshot::is_vouched::<Numbers>(&cache, &file, stamp, &saved().read.start())
    };
    adds.add("19000").unwrap();
    assert!(!is_told());
    drop(adds);
    assert!(is_told());
    clean(&file, &cache);
}

#[test]
fn only_what_is_new_is_written() {
    let path = |n: usize| std::env::temp_dir().join(format!("lines-new-{}-{n}", std::process::id()));
    let (mut many, mut copies) = ([crate::Array::<u64>::default(), crate::Array::default()], 0);
    let mut wanted = [Vec::new(), Vec::new()];
    let mut saved: Option<crate::array::Saved> = None;
    let mut dice = crate::dice::Dice(7);
    for round in 0..60 {
        for (array, wanted) in many.iter_mut().zip(&mut wanted) {
            for _ in 0..dice.roll(900) * round.min(1) {
                array.push(round);
                wanted.push(round);
            }
            for _ in 0..dice.roll(4).min(wanted.len() as u64) {
                let at = dice.roll(wanted.len() as u64) as usize;
                (array[at], wanted[at]) = (round + 1000, round + 1000);
            }
        }
        let before = saved.is_some().then(|| std::fs::read(path(round as usize - 1)).unwrap());
        let here = path(round as usize);
        let [a, b] = &mut many;
        let mut save = |copied| {
            if let Some(bytes) = before.as_ref().filter(|_| copied) {
                std::fs::write(&here, bytes).unwrap();
            }
            let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(!copied).open(&here);
            let file = file.unwrap();
            crate::array::save(&mut [a, b], &file, saved.as_ref().filter(|_| copied)).map(|()| file)
        };
        let file = match saved.is_some().then(|| save(true)) {
            Some(Ok(file)) => {
                copies += 1;
                file
            }
            _ => save(false).unwrap(),
        };
        saved = Some(crate::array::open(&mut [a, b], file).unwrap());
        for (array, wanted) in many.iter().zip(&wanted) {
            assert!(array.len() == wanted.len() && (0..wanted.len()).all(|at| array[at] == wanted[at]), "{round}");
        }
        if let Some(before) = before {
            assert!(std::fs::read(path(round as usize - 1)).unwrap() == before);
        }
    }
    assert!((50..59).contains(&copies), "{copies}");
    (0..60).for_each(|n| std::fs::remove_file(path(n)).unwrap());
}

#[test]
fn a_snapshot_with_wrong_places_is_refused() {
    let path = std::env::temp_dir().join(format!("lines-wrong-places-{}", std::process::id()));
    let (mut a, mut b) = (crate::Array::<u64>::filled(1, 8), crate::Array::<u64>::filled(2, 8));
    crate::array::save(&mut [&mut a, &mut b], &std::fs::File::create(&path).unwrap(), None).unwrap();
    let right = std::fs::read(&path).unwrap();
    let mut open = |places: [u64; 4]| {
        let mut bytes = right.clone();
        bytes[..32].copy_from_slice(bytemuck::cast_slice(&places));
        std::fs::write(&path, bytes).unwrap();
        crate::array::open(&mut [&mut a, &mut b], std::fs::File::open(&path).unwrap()).map(|_| (a[7], b.len()))
    };
    let [k4, k8] = [4096, 8192];
    assert_eq!(open([k4, k4 + 64, k8, k8 + 64]).unwrap(), (1, 8));
    assert_eq!(open([k4, k4 + 64, k4, k8 + 64]).map_err(|_| ()), Err(()), "they overlap");
    for wrong in [
        [0, 64, k8, k8 + 64],
        [k4, k8 + 8, k8, k8 + 64],
        [k4, k4 + 64, k8 + 8, k8 + 64],
        [k4, k4 + 64, k8, k4],
        [k4, k4 + 64, k8, k8 + 72],
        [k4, k4 + 64, k8, k8 + 56],
        [k4, k4 + 60, k8, k8 + 64],
    ] {
        assert!(open(wrong).is_err(), "{wrong:?}");
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn one_reads_a_long_document_for_all() {
    let (file, cache) = (file("all"), std::path::PathBuf::from(file("all-folder")));
    std::fs::write(&file, (0..3000).map(|i| format!("{}\n", i + 10)).collect::<String>()).unwrap();
    let read = || {
        let mut store = Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone());
        let before = TAKEN_IN.get();
        assert_eq!(store.read().unwrap().all.len(), 3000);
        TAKEN_IN.get() - before
    };
    let work: Vec<_> = std::thread::scope(|scope| {
        let all: Vec<_> = (0..8).map(|_| scope.spawn(read)).collect();
        all.into_iter().map(|one| one.join().unwrap()).collect()
    });
    assert_eq!(work.iter().sum::<usize>() as u64, 3000, "{work:?}");
    clean(&file, &cache);
}

#[test]
fn versioned_reads_follow_complete_lines_across_writers_and_reopens() {
    use std::io::Write;
    let path = file("versioned");
    std::fs::write(&path, "1\n").unwrap();
    let mut store = Store::<Numbers>::new(&path);
    let (doc, first) = store.read_versioned().unwrap();
    assert_eq!(doc.last(), 1);
    assert_eq!(first.len(), 64);
    assert_eq!(store.read_versioned().unwrap().1, first);
    Store::<Numbers>::new(&path).add("2").unwrap();
    let (doc, second) = store.read_versioned().unwrap();
    assert_eq!(doc.last(), 2);
    assert_ne!(first, second);
    store.reopen();
    assert_eq!(store.read_versioned().unwrap().1, second);
    let mut out = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    out.write_all(b"3").unwrap();
    assert_eq!(store.read_versioned().unwrap().1, second);
    out.write_all(b"\n").unwrap();
    let (doc, third) = store.read_versioned().unwrap();
    assert_eq!(doc.last(), 3);
    assert_ne!(second, third);
    let (prepared, revision) = store.ready_versioned([]).unwrap();
    assert_eq!((prepared.last(), revision), (3, third));
    Store::<Numbers>::new(&path).add("4").unwrap();
    let (prepared, revision) = store.ready_versioned([]).unwrap();
    assert_eq!(prepared.last(), 4);
    assert_eq!(store.read_versioned().unwrap().1, revision);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn retained_prefix_ignores_appends_but_rejects_rewrites_and_refreshes() {
    let path = file("retained");
    std::fs::write(&path, "1\n").unwrap();
    let mut s = Store::<Numbers>::new(&path);
    let (_, first) = s.read_versioned().unwrap();
    assert!(s.retained("unknown").unwrap().is_none());
    Store::<Numbers>::new(&path).add("2\n3").unwrap();
    for _ in 0..3 {
        let doc = s.retained(&first).unwrap().unwrap();
        assert_eq!((doc.last(), *doc.settled), (1, 1));
    }
    let (live, second) = s.read_versioned().unwrap();
    assert_eq!(live.last(), 3);
    assert!(s.retained(&first).unwrap().is_none());
    std::fs::write(&path, "4\n5\n6\n7\n").unwrap();
    assert!(s.retained(&second).unwrap().is_none());
    std::fs::write(&path, "1\n").unwrap();
    assert!(s.retained(&second).unwrap().is_none());
    s.reopen();
    assert!(s.retained(&first).unwrap().is_none());
    assert_eq!(s.read_versioned().unwrap().1, first);
    s.add("2").unwrap();
    assert!(s.retained(&first).unwrap().is_none());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn random_access_keeps_statement_boundaries_for_short_and_long_reads() {
    let path = file("line-bounds");
    let signature = format!(" ~{}", "ab".repeat(64));
    for n in [
        0, 1, 125, 126, 254, 255, 256, 257, 510, 511, 512, 513, 8191, 8446, 8447, 8448, 8449, 8702, 8703, 8704, 8705,
        16639, 16640,
    ] {
        let body = format!("{}가😃", "x".repeat(n));
        let prefix = "before\n";
        let at = prefix.len() as u64;
        let more = format!("{body}{signature}\r\nkey {}\n{body}", "y".repeat(n));
        let full = format!("{prefix}{more}");
        std::fs::write(&path, &full).unwrap();
        let seam = prefix.len() + n;
        for text in [
            Text::File(std::fs::File::open(&path).unwrap()),
            Text::Memory(full.clone()),
            Text::Supposed(
                Box::new(Text::Memory(format!("{}discard", &full[..seam]))),
                seam as u64,
                full[seam..].into(),
            ),
        ] {
            assert_eq!(text.line(at).unwrap(), body);
            assert_eq!(text.line(at + (body.len() + signature.len() + 2) as u64).unwrap(), "");
            assert_eq!(text.line((full.len() - body.len()) as u64).unwrap(), body);
            assert_eq!(text.line(full.len() as u64).unwrap(), "");
            assert_eq!(text.line(at + n as u64 + 1).unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn hex_preserves_every_byte_and_leading_zero() {
    let bytes: Vec<u8> = (0..=255).collect();
    let expected: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(crate::to_hex(&[]), "");
    assert_eq!(crate::to_hex(&bytes), expected);
    assert_eq!(crate::sign::from_hex::<256>(&expected).unwrap().as_slice(), bytes);
}

#[test]
fn a_snapshot_copy_must_have_room_before_the_next_array() -> std::io::Result<()> {
    use crate::array::{Array, open, save};
    use std::fs::File;
    let path = file("snapshot-room");
    let mut first = Array::<u64>::filled(1, 128);
    let mut last = Array::<u64>::default();
    save(&mut [&mut first, &mut last], &File::create(&path)?, None)?;
    let saved = open(&mut [&mut first, &mut last], File::open(&path)?)?;
    std::fs::remove_file(path)?;
    first.extend(&[0; 384]);
    last.extend(&[0; 1024]);
    assert!(saved.can_reuse(&[&mut first, &mut last]));
    assert!(!saved.can_reuse(&[&mut first]));
    first.push(0);
    assert!(!saved.can_reuse(&[&mut first, &mut last]));
    Ok(())
}

#[test]
fn table_regions_survive_growth_and_copied_snapshots() -> std::io::Result<()> {
    use std::fs::{File, OpenOptions};
    let path = |i| std::env::temp_dir().join(format!("table-regions-{}-{i}", std::process::id()));
    let mut table = Table::default();
    let mut saved: Option<crate::array::Saved> = None;
    let mut next = 0;
    let ends = [
        24576u32, 24577, 28672, 28673, 30720, 30721, 36864, 36865, 43008, 43009, 49152, 49153, 61440, 61441, 73728,
        73729, 86016, 86017, 98304, 98305,
    ];
    for (i, end) in ends.into_iter().enumerate() {
        for n in next..end {
            let key = format!("id-{n}");
            assert!(table.find(&key, |id| id == n).is_none());
            assert_eq!(table.push(&key), n);
        }
        let copy = saved.as_ref().filter(|old| old.can_reuse(&table.parts()));
        if copy.is_some() {
            std::fs::copy(path(i - 1), path(i))?;
        }
        let file = OpenOptions::new().read(true).write(true).create_new(copy.is_none()).open(path(i))?;
        crate::array::save(&mut table.parts(), &file, copy)?;
        table = Table::default();
        saved = Some(crate::array::open(&mut table.parts(), File::open(path(i))?)?);
        if i > 0 {
            std::fs::remove_file(path(i - 1))?;
        }
        for n in 0..end {
            assert_eq!(table.find(&format!("id-{n}"), |id| id == n), Some(n), "after {end} entries");
        }
        assert_eq!(table.find("id-0", |_| false), None);
        next = end;
    }
    std::fs::remove_file(path(ends.len() - 1))
}

#[test]
fn versioned_writes_reject_valid_but_stale_batches_before_appending() {
    let file = file("versioned-write");
    std::fs::write(&file, "1\n").unwrap();
    let mut writer = Store::<Numbers>::new(&file);
    let initial = writer.read_versioned().unwrap().1;
    Store::<Numbers>::new(&file).add("2").unwrap();
    assert!(writer.add_at("3\n4", &initial).unwrap_err().starts_with("ledger_changed"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n2\n");
    let second = writer.read_versioned().unwrap().1;
    assert!(writer.add_at("3\n2", &second).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n2\n");
    let last = writer.add_at("3\n4", &second).unwrap();
    assert_eq!(Store::<Numbers>::new(&file).read_versioned().unwrap().1, last);
    assert!(writer.add_at("5", &second).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n2\n3\n4\n");
    std::fs::remove_file(file).unwrap();
}

#[test]
fn a_packed_array_can_double_before_the_next_part_must_move() -> std::io::Result<()> {
    use crate::array::{Array, open, save};
    let path = file("double-room");
    let mut first = Array::<u8>::filled(7, 8192);
    let mut second = Array::<u8>::filled(8, 2);
    save(&mut [&mut first, &mut second], &std::fs::File::create(&path)?, None)?;
    let saved = open(&mut [&mut first, &mut second], std::fs::File::open(&path)?)?;
    std::fs::remove_file(path)?;
    first.extend(&[9; 8192]);
    assert!(saved.can_reuse(&[&mut first, &mut second]));
    first.push(9);
    assert!(!saved.can_reuse(&[&mut first, &mut second]));
    assert_eq!(second[0], 8);
    Ok(())
}

#[test]
fn a_batched_reader_can_finish_or_recover_without_overwriting_newer_work() {
    let (file, cache) = (file("batched-read"), std::path::PathBuf::from(file("batched-read-folder")));
    let store =
        || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone()).with_batched_snapshots();
    let append = |start: u64, count: u64| {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&file).unwrap();
        f.write_all((start..start + count).map(|n| format!("{n}\n")).collect::<String>().as_bytes()).unwrap();
    };
    let saved = || snapshot::open::<Numbers>(&cache, &file).unwrap().read.lines;
    append(1, 32768);
    let mut first = store();
    assert_eq!(first.read().unwrap().last(), 32768);
    assert_eq!(saved(), 32768);
    append(32769, 1024);
    let (_, rev) = first.read_versioned().unwrap();
    first.finish_snapshot();
    assert_eq!(saved(), 33792);
    let mut second = store();
    assert_eq!(second.read_versioned().unwrap().1, rev);
    append(33793, 1024);
    assert_eq!(second.read().unwrap().last(), 34816);
    append(34817, 1024);
    let mut live = store();
    assert_eq!(live.read().unwrap().last(), 35840);
    second.finish_snapshot();
    assert_eq!(saved(), 35840);
    append(35841, 1024);
    assert_eq!(live.read().unwrap().last(), 36864);
    let writer = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
    writer.lock().unwrap();
    let prior = saved();
    live.finish_snapshot();
    assert_eq!(saved(), prior);
    drop(writer);
    let mut next = store();
    assert_eq!(next.read().unwrap().last(), 36864);
    assert_eq!(saved(), 36864);
    append(36865, 1024);
    assert_eq!(next.read().unwrap().last(), 37888);
    drop(next);
    assert_eq!(store().read().unwrap().last(), 37888);
    assert_eq!(saved(), 37888);
    clean(&file, &cache);
}

#[test]
fn streamed_batches_count_statements_and_discard_the_failed_prefix() {
    let file = file("streamed");
    let mut store = Store::<Numbers>::new(&file);
    assert_eq!(store.add("  \n1\r\n2\n\n3").unwrap(), 3);
    assert_eq!(store.add("4\n   \n5\n4\n7").unwrap_err(), "statement 3: too small; nothing was added");
    assert_eq!(store.read().unwrap().last(), 3);
    assert_eq!(store.add("2\n4").unwrap_err(), "too small");
    assert_eq!(store.add("4\n5\n").unwrap(), 2);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n2\n3\n4\n5\n");
    std::fs::remove_file(file).unwrap();
}

#[test]
fn appended_line_endings_and_replayed_revisions_match_across_signer_changes() {
    let (file, folder, mut store) = signed("line-endings");
    let prefix = std::fs::read(&file).unwrap();
    let start = store.read_versioned().unwrap().1;
    let batch = "2\r\n5\n \n13\r\n14\n19";
    let revision = store.add_at(batch, &start).unwrap();
    let bytes = std::fs::read(&file).unwrap();
    let suffix = std::str::from_utf8(&bytes[prefix.len()..]).unwrap();
    assert_eq!(suffix.lines().count(), 5);
    assert_eq!(suffix.lines().nth(2), Some("13"));
    assert!(suffix.ends_with('\n') && !suffix.contains('\r'));
    let mut replay = Store::<Numbers>::with_keys(&file, folder.clone());
    assert_eq!(replay.read_versioned().unwrap().1, revision);
    std::fs::write(&file, &prefix).unwrap();
    let mut one = Store::<Numbers>::with_keys(&file, folder.clone());
    for line in ["2", "5", "13", "14", "19"] {
        one.add(line).unwrap();
    }
    assert_eq!(one.read_versioned().unwrap().1, revision);
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    clean(&file, &folder);
}

#[test]
fn appending_after_crlf_keeps_the_exact_prefix_and_the_last_unterminated_input() {
    let file = file("mixed-newlines");
    std::fs::write(&file, "1\r\n2\r\n").unwrap();
    let mut store = Store::<Numbers>::new(&file);
    assert_eq!(store.add("3\r\n\n4\n5").unwrap(), 3);
    let (_, rev) = store.read_versioned().unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\r\n2\r\n3\n4\n5\n");
    store.reopen();
    assert_eq!(store.read_versioned().unwrap().1, rev);
    assert!(store.add_at("6\n7\r8", &rev).is_err());
    assert_eq!(store.read_versioned().unwrap().1, rev);
    std::fs::remove_file(file).unwrap();
}

#[test]
fn a_growing_index_moves_the_tail_without_changing_the_source() -> std::io::Result<()> {
    use crate::array::{Array, open, save};
    use std::fs::{self, File};

    let original = file("prefix-original");
    let draft = file("prefix-draft");
    let (mut history, mut index, mut tail) =
        (Array::<u8>::filled(1, 522240), Array::<u8>::filled(2, 1024), Array::<u8>::filled(3, 16384));
    save(&mut [&mut history, &mut index, &mut tail], &File::create(&original)?, None)?;
    let saved = open(&mut [&mut history, &mut index, &mut tail], File::open(&original)?)?;
    assert_eq!(saved.places[1][0], 1 << 20);
    let before = fs::read(&original)?;
    history[4097] = 4;
    history.push(5);
    index[0] = 6;
    index.extend(&[7; 3073]);
    tail[8192] = 8;
    tail.push(9);
    assert!(saved.can_reuse(&[&mut history, &mut index, &mut tail]));
    fs::copy(&original, &draft)?;
    let copy = File::options().read(true).write(true).open(&draft)?;
    save(&mut [&mut history, &mut index, &mut tail], &copy, Some(&saved))?;
    let updated = open(&mut [&mut history, &mut index, &mut tail], copy)?;
    assert_eq!(updated.places[1][0], saved.places[1][0]);
    assert!(updated.places[2][0] > saved.places[2][0]);
    assert_eq!((history[4097], history[522239], history[522240]), (4, 1, 5));
    assert_eq!((index[0], index[1023], index[4096]), (6, 2, 7));
    assert_eq!((tail[0], tail[8192], tail[16383], tail[16384]), (3, 8, 3, 9));
    assert_eq!(fs::read(&original)?, before);
    fs::remove_file(original)?;
    fs::remove_file(draft)
}

#[test]
fn warm_reads_recheck_replaced_history_before_accepting_a_short_append() {
    let path = file("warm-read");
    let replacement = file("warm-replaced");
    let mut s = Store::<Numbers>::with_keys(&path, "nowhere".into());
    std::fs::write(&path, "1\n2\n").unwrap();
    let original = s.read_versioned().unwrap().1;
    for _ in 0..8 {
        assert_eq!(s.read_versioned().unwrap().1, original);
    }
    std::fs::write(&replacement, "3\n4\n5").unwrap();
    std::fs::rename(&replacement, &path).unwrap();
    let (doc, revision) = s.read_versioned().unwrap();
    assert_ne!(revision, original);
    assert_eq!(doc.all[0], 3);
    assert_eq!(doc.last(), 4);
    std::fs::write(&path, "3\n4\n5\n").unwrap();
    assert_eq!(s.read().unwrap().last(), 5);
    assert!(s.retained(&original).unwrap().is_none());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn verified_prefix_still_replays_the_tail_and_expires_on_replacement() {
    let path = file("retained-live");
    let mut s = Store::<Numbers>::with_keys(&path, "nowhere".into());
    std::fs::write(&path, "1\n").unwrap();
    let first = s.read_versioned().unwrap().1;
    std::fs::write(&path, "1\n2\n3").unwrap();
    assert_eq!(s.retained(&first).unwrap().unwrap().last(), 1);
    let (doc, second) = s.read_versioned().unwrap();
    assert_eq!(doc.last(), 2);
    assert_ne!(first, second);
    std::fs::write(&path, "1\n2\n3\n").unwrap();
    assert_eq!(s.retained(&second).unwrap().unwrap().last(), 2);
    std::fs::write(&path, "4\n5\n6\n7\n").unwrap();
    let (doc, third) = s.read_versioned().unwrap();
    assert_eq!(doc.all[0], 4);
    assert_eq!(doc.last(), 7);
    std::fs::write(&path, "4\n5\n6\n7\nbad\n").unwrap();
    assert!(s.retained(&third).unwrap().is_some());
    assert!(s.read().is_err());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn peer_checkpoint_covers_only_shared_bytes() {
    let (path, cache) = (file("peer-tail"), std::path::PathBuf::from(file("peer-cache")));
    let store = || Store::<Numbers>::with_keys(&path, "nowhere".into()).with_cache(cache.clone());
    let prefix = (1..=3000).map(|i| format!("{i}\n")).collect::<String>();
    std::fs::write(&path, &prefix).unwrap();
    let mut peer = store();
    let mut reader = store();
    peer.read().unwrap();
    reader.read().unwrap();
    std::fs::write(&path, format!("{prefix}4002\n")).unwrap();
    peer.read().unwrap();
    let rev = reader.read_versioned().unwrap().1;
    std::fs::write(&path, format!("{prefix}4002\n4003\n")).unwrap();
    peer.read().unwrap();
    assert_eq!(reader.retained(&rev).unwrap().unwrap().last(), 4002);
    let next = reader.read_versioned().unwrap().1;
    std::fs::write(&path, format!("{prefix}4001\n4003\n4004\n")).unwrap();
    store().read().unwrap();
    assert!(reader.retained(&next).unwrap().is_none());
    assert_eq!(reader.read().unwrap().all[3000], 4001);
    std::fs::write(&path, format!("{prefix}4000\n")).unwrap();
    store().read().unwrap();
    assert_eq!(reader.read().unwrap().last(), 4000);
    clean(&path, &cache);
}

#[test]
fn large_snapshot_gaps_fit_appends_up_to_the_aligned_boundary() -> std::io::Result<()> {
    use crate::array::{Array, open, save};
    use std::fs::{self, File};
    let path = file("large-gap");
    for (size, room) in [(524288, 524288), (524289, 524288 + 4095), (4 << 20, 2 << 20), (8 << 20, 4 << 20)] {
        let mut data = Array::<u8>::filled(1, size);
        let mut tail = Array::<u8>::filled(2, 16);
        save(&mut [&mut data, &mut tail], &File::create(&path)?, None)?;
        let saved = open(&mut [&mut data, &mut tail], File::open(&path)?)?;
        fs::remove_file(&path)?;
        assert_eq!(saved.places[1][0] - saved.places[0][1], room as u64);
        data.extend(&vec![3; room]);
        assert!(saved.can_reuse(&[&mut data, &mut tail]));
        data.push(4);
        assert!(!saved.can_reuse(&[&mut data, &mut tail]));
        assert_eq!((data[size - 1], data[size], data[size + room], tail[0]), (1, 3, 4, 2));
    }
    Ok(())
}

#[test]
fn first_publication_keeps_a_bounded_gap_then_expands_on_growth() -> std::io::Result<()> {
    use crate::array::{Array, open, save, save_initial};
    use std::fs::{self, File};
    let path = file("first-publication");
    let mut large = Array::<u8>::filled(7, 4 << 20);
    let mut last = Array::<u8>::filled(9, 10);
    save_initial(&mut [&mut large, &mut last], &File::create(&path)?)?;
    let old = open(&mut [&mut large, &mut last], File::open(&path)?)?;
    fs::remove_file(&path)?;
    large.extend(&vec![8; 512 << 10]);
    assert!(old.can_reuse(&[&mut large, &mut last]));
    large.push(6);
    assert!(!old.can_reuse(&[&mut large, &mut last]));
    save(&mut [&mut large, &mut last], &File::create(&path)?, None)?;
    let new = open(&mut [&mut large, &mut last], File::open(&path)?)?;
    fs::remove_file(path)?;
    assert!(new.places[1][0] - new.places[0][1] >= large.len() as u64 / 2);
    assert_eq!((large[0], large[4 << 20], large[large.len() - 1], last[0]), (7, 8, 6, 9));
    Ok(())
}

#[test]
fn live_prefix_publication_respects_mode_and_checks_the_private_tail() {
    for sync in [false, true] {
        for (batched, width) in [(false, 128), (false, 1023), (false, 1024), (true, 127), (true, 128), (true, 1024)] {
            let should_publish = width >= if batched { 128 } else { 1024 };
            let path = file(&format!("live-prefix-{batched}-{sync}-{width}"));
            let cache = std::path::PathBuf::from(file(&format!("live-prefix-cache-{batched}-{sync}-{width}")));
            let store = || {
                let mut s = Store::<Numbers>::with_keys(&path, "nowhere".into()).with_cache(cache.clone());
                s.slow_refresh = Some(false);
                s
            };
            let prefix = (1..=1024).map(|i| format!("{i:0w$}\n", w = width - 1)).collect::<String>();
            assert_eq!(prefix.len(), width * 1024);
            std::fs::write(&path, &prefix).unwrap();
            let mut writer = if sync { store().with_sync() } else { store() };
            if batched {
                writer = writer.with_batched_snapshots();
            }
            let mut reader = store();
            let first = writer.read_versioned().unwrap().1;
            assert_eq!(reader.read_versioned().unwrap().1, first);
            let published = || snapshot::is_vouched::<Numbers>(&cache, &path, store().stamp().unwrap(), &first);
            let checks = FULL_CHECKS.get();
            writer.add("2000").unwrap();
            assert_eq!(published(), should_publish);
            assert_eq!(reader.retained(&first).unwrap().unwrap().last(), 1024);
            let rev = reader.read_versioned().unwrap().1;
            assert_eq!(rev, writer.read_versioned().unwrap().1);
            assert_eq!(FULL_CHECKS.get(), checks + usize::from(!should_publish));
            assert!(writer.add("2100\n2099").is_err());
            assert_eq!(reader.read_versioned().unwrap().1, rev);
            // A writer that has read no line after the snapshot.
            writer.reopen();
            std::fs::write(&path, format!("{prefix}1999\n")).unwrap();
            writer.add("3000").unwrap();
            assert_eq!(published(), should_publish);
            assert!(reader.retained(&rev).unwrap().is_none());
            let (doc, latest) = reader.read_versioned().unwrap();
            assert_eq!((doc.all[1024], doc.last()), (1999, 3000));
            assert_eq!(latest, writer.read_versioned().unwrap().1);
            drop(writer);
            clean(&path, &cache);
        }
    }
}

#[test]
fn live_prefix_survives_solo_writes_late_readers_and_multiple_writers() {
    let path = file("peer-lifetime");
    let cache = std::path::PathBuf::from(file("peer-lifetime-cache"));
    let store = || {
        let mut s = Store::<Numbers>::with_keys(&path, "nowhere".into()).with_cache(cache.clone());
        s.slow_refresh = Some(false);
        s
    };
    let prefix = (1..=1024).map(|i| format!("{i:01023}\n")).collect::<String>();
    std::fs::write(&path, prefix).unwrap();
    let mut writer = store().with_sync();
    let first = writer.read_versioned().unwrap().1;
    let published = || snapshot::is_vouched::<Numbers>(&cache, &path, store().stamp().unwrap(), &first);
    writer.add("2000").unwrap();
    assert!(published());
    let mut left = store();
    let mut right = store().with_sync();
    assert_eq!(left.read().unwrap().last(), 2000);
    assert_eq!(right.read().unwrap().last(), 2000);
    writer.add("2001").unwrap();
    assert!(published());
    drop(left);
    writer.add("2002").unwrap();
    assert!(published());
    right.add("2003").unwrap();
    assert!(published());
    right.reopen();
    writer.add("2004").unwrap();
    assert!(published());
    assert_eq!(right.read().unwrap().last(), 2004);
    writer.add("2005").unwrap();
    assert!(published());
    drop(right);
    writer.add("2006").unwrap();
    assert!(published());
    drop(writer);
    assert!(published());
    assert_eq!(store().read().unwrap().last(), 2006);
    clean(&path, &cache);
}

#[test]
fn live_prefix_reuses_its_own_file_and_rejects_partial_or_stale_records() {
    use std::os::unix::fs::MetadataExt;
    let path = file("live-reuse");
    let cache = std::path::PathBuf::from(file("live-reuse-cache"));
    let store = || {
        let mut s = Store::<Numbers>::with_keys(&path, "nowhere".into()).with_cache(cache.clone());
        s.slow_refresh = Some(false);
        s
    };
    let prefix = (1..=1024).map(|i| format!("{i:01023}\n")).collect::<String>();
    std::fs::write(&path, &prefix).unwrap();
    let mut writer = store().with_sync();
    let first = writer.read_versioned().unwrap().1;
    let published = || snapshot::is_vouched::<Numbers>(&cache, &path, store().stamp().unwrap(), &first);
    writer.add("2000").unwrap();
    let marker = std::fs::read_dir(&cache)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "start"))
        .unwrap();
    let ino = || std::fs::metadata(&marker).unwrap().ino();
    let initial = ino();
    let old = std::fs::read(&marker).unwrap();
    assert_eq!(old.len(), 32);
    writer.add("2001").unwrap();
    assert_eq!(ino(), initial);
    let new = std::fs::read(&marker).unwrap();
    assert_ne!(old, new);
    assert!(published());
    for bad in [old.clone(), new[..31].to_vec(), [new.as_slice(), b"!"].concat(), [&old[..16], &new[16..]].concat()] {
        std::fs::write(&marker, bad).unwrap();
        assert!(!published());
    }
    let other = cache.join("unrelated");
    std::fs::hard_link(&marker, &other).unwrap();
    let before = std::fs::read(&other).unwrap();
    writer.add("2002").unwrap();
    assert_ne!(ino(), initial);
    assert_eq!(std::fs::read(&other).unwrap(), before);
    assert!(published());
    std::fs::remove_file(&marker).unwrap();
    writer.add("2003").unwrap();
    assert!(published());
    assert_eq!(store().read().unwrap().last(), 2003);
    std::fs::write(&path, format!("{}2004\n", prefix.replacen("0001\n", "0002\n", 1))).unwrap();
    assert!(store().read().is_err());
    drop(writer);
    clean(&path, &cache);
}

#[test]
fn live_prefix_moves_to_the_new_checkpoint_after_a_slow_write() {
    let path = file("live-slow");
    let cache = std::path::PathBuf::from(file("live-slow-cache"));
    let prefix = (1..=1024).map(|i| format!("{i:01023}\n")).collect::<String>();
    std::fs::write(&path, prefix).unwrap();
    let store = || Store::<Numbers>::with_keys(&path, "nowhere".into()).with_cache(cache.clone());
    let mut writer = store().with_sync();
    let first = writer.read_versioned().unwrap().1;
    writer.slow_refresh = Some(true);
    writer.add("2000").unwrap();
    let latest = writer.read_versioned().unwrap().1;
    let stamp = writer.stamp().unwrap();
    assert!(!snapshot::is_vouched::<Numbers>(&cache, &path, stamp, &first));
    assert!(snapshot::is_vouched::<Numbers>(&cache, &path, stamp, &latest));
    assert_eq!(store().read_versioned().unwrap().1, latest);
    drop(writer);
    clean(&path, &cache);
}

#[test]
fn simultaneous_readers_verify_a_large_external_append_once_and_recheck_private_bytes() {
    use std::io::Write;
    let path = file("external-append");
    let cache = std::path::PathBuf::from(file("external-append-cache"));
    let store = || {
        let mut s = Store::<Numbers>::with_keys(&path, "nowhere".into()).with_cache(cache.clone());
        s.slow_refresh = Some(false);
        s
    };
    let prefix = (1..=1024).map(|i| format!("{i:01023}\n")).collect::<String>();
    std::fs::write(&path, &prefix).unwrap();
    let first = store().read_versioned().unwrap().1;
    let mut kept = store();
    assert_eq!(kept.read().unwrap().last(), 1024);
    let append = |line: &[u8]| std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(line).unwrap();
    append(b"2000\n");
    let barrier = std::sync::Barrier::new(8);
    let reader = || {
        let mut s = store();
        barrier.wait();
        assert_eq!(s.read().unwrap().last(), 2000);
        FULL_CHECKS.get()
    };
    thread::scope(|scope| {
        let readers: Vec<_> = (0..8).map(|_| scope.spawn(reader)).collect();
        assert_eq!(readers.into_iter().map(|r| r.join().unwrap()).sum::<usize>(), 1);
    });
    assert_eq!(kept.read().unwrap().last(), 2000);
    std::fs::write(&path, format!("{prefix}2001\n")).unwrap();
    append(b"3000\n");
    assert_eq!(store().read().unwrap().last(), 3000);
    assert!(snapshot::is_vouched::<Numbers>(&cache, &path, kept.stamp().unwrap(), &first));
    assert_eq!(kept.read().unwrap().all[1024], 2001);
    std::fs::write(&path, format!("{}{:01023}\n2001\n3000\n4000\n", &prefix[..1023 * 1024], 1999)).unwrap();
    assert_eq!(store().read().unwrap().all[1023], 1999);
    assert!(!snapshot::is_vouched::<Numbers>(&cache, &path, kept.stamp().unwrap(), &first));
    clean(&path, &cache);
}

#[test]
fn batched_readers_skip_replay_only_on_an_accepted_current_snapshot() {
    for initial in [1, 13] {
        let file = file(&format!("peer-{initial}"));
        let cache = std::path::PathBuf::from(format!("{file}.cache"));
        let store =
            || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone()).with_batched_snapshots();
        std::fs::write(&file, format!("{initial}\n")).unwrap();
        let mut reader = store();
        assert_eq!(reader.read().unwrap().last(), initial);
        let append =
            |s: &str| std::fs::OpenOptions::new().append(true).open(&file).unwrap().write_all(s.as_bytes()).unwrap();
        append(&(14..4110).map(|i| format!("{i}\n")).collect::<String>());
        let revision = store().read_versioned().unwrap().1;
        TAKEN_IN.set(0);
        assert_eq!(reader.read_versioned().unwrap().1, revision);
        assert_eq!(TAKEN_IN.get(), if initial == 13 { 4096 } else { 0 });
        assert_eq!(reader.read().unwrap().last(), 4109);
        append(&(4110..8206).map(|i| format!("{i}\n")).collect::<String>());
        assert_eq!(store().read().unwrap().last(), 8205);
        append("8206\n");
        TAKEN_IN.set(0);
        assert_eq!(reader.read().unwrap().last(), 8206);
        assert_eq!(TAKEN_IN.get(), 4097);
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir_all(cache).unwrap();
    }
}

#[test]
fn simultaneous_live_readers_share_only_published_refreshes() {
    for (count, width, publish) in [(8192, 1, true), (1024, 1, true), (8, 1023, false)] {
        let path = file(&format!("parallel-refresh-{count}"));
        let cache = std::path::PathBuf::from(format!("{path}.cache"));
        std::fs::write(&path, "1\n").unwrap();
        let mut readers: Vec<_> = (0..8)
            .map(|_| {
                let mut reader = Store::<Numbers>::with_keys(&path, "nowhere".into())
                    .with_cache(cache.clone())
                    .with_batched_snapshots();
                reader.slow_refresh = Some(false);
                assert_eq!(reader.read().unwrap().last(), 1);
                reader
            })
            .collect();
        let mut out = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        out.write_all((2..count + 2).map(|i| format!("{i:0width$}\n")).collect::<String>().as_bytes()).unwrap();
        drop(out);
        let barrier = std::sync::Barrier::new(readers.len());
        let total = thread::scope(|scope| {
            let handles: Vec<_> = readers
                .iter_mut()
                .map(|reader| {
                    scope.spawn(|| {
                        TAKEN_IN.set(0);
                        barrier.wait();
                        assert_eq!(reader.read().unwrap().last(), count as u64 + 1);
                        TAKEN_IN.get()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).sum::<usize>()
        });
        assert_eq!(total, if publish { count } else { count * readers.len() });
        assert_eq!(snapshot::open::<Numbers>(&cache, &path).is_ok(), publish);
        clean(&path, &cache);
    }
}

#[test]
fn receipts_observe_only_the_complete_settled_batch() {
    let file = file("versioned-receipt");
    std::fs::write(&file, "1\n").unwrap();
    let mut writer = Store::<Numbers>::new(&file).with_sync();
    let initial = writer.read_versioned().unwrap().1;
    assert!(writer.add_at_with("2\n1", &initial, |_| panic!("invalid batch")).is_err());
    let batch: String = (2..=8192).map(|n| format!("{n}\n")).collect();
    let (next, receipt) = writer.add_at_with(&batch, &initial, |d| (d.last(), *d.settled)).unwrap();
    assert_eq!(receipt, (8192, 8192));
    assert!(writer.add_at_with("8193", &initial, |_| panic!("stale revision")).is_err());
    let (last, receipt) = writer.add_at_with("8193", &next, |_| Err::<(), _>("unavailable")).unwrap();
    assert_eq!(receipt, Err("unavailable"));
    let mut reader = Store::<Numbers>::new(&file);
    let (doc, revision) = reader.read_versioned().unwrap();
    assert_eq!((doc.last(), *doc.settled, revision), (8193, 8193, last));
    std::fs::remove_file(file).unwrap();
}

#[test]
fn reader_publications_preserve_writer_evidence_but_verify_all_intervening_bytes() {
    let path = file("writer-checkpoint");
    let cache = std::path::PathBuf::from(file("writer-checkpoint-cache"));
    let store = || {
        let mut s = Store::<Numbers>::with_keys(&path, "nowhere".into()).with_cache(cache.clone());
        s.slow_refresh = Some(false);
        s
    };
    let prefix = (1..=1024).map(|i| format!("{i:01023}\n")).collect::<String>();
    std::fs::write(&path, &prefix).unwrap();
    let mut writer = store().with_sync();
    let first = writer.read_versioned().unwrap().1;
    let mut reader = store().with_batched_snapshots();
    assert_eq!(reader.read_versioned().unwrap().1, first);
    let checks = FULL_CHECKS.get();
    for start in [2000, 4000] {
        let batch: String = (start..start + 1024).map(|n| format!("{n}\n")).collect();
        writer.add(&batch).unwrap();
        assert_eq!(reader.read().unwrap().last(), start + 1023);
        assert_eq!(reader.read_versioned().unwrap().1, writer.read_versioned().unwrap().1);
    }
    writer.add("6000").unwrap();
    let previous = reader.read_versioned().unwrap().1;
    assert_eq!(FULL_CHECKS.get(), checks);
    assert!(snapshot::is_vouched::<Numbers>(&cache, &path, writer.stamp().unwrap(), &first));

    let data = std::fs::read_to_string(&path).unwrap();
    let edited = data.replacen("\n2000\n", "\n1999\n", 1);
    assert_ne!(data, edited);
    std::fs::write(&path, edited).unwrap();
    snapshot::vouch::<Numbers>(&cache, &path, writer.stamp().unwrap(), &first, &mut None);
    assert!(reader.retained(&previous).unwrap().is_none());
    assert_eq!(reader.read().unwrap().all[1024], 1999);
    assert_eq!(reader.read_versioned().unwrap().1, store().read_versioned().unwrap().1);
    drop(writer);
    clean(&path, &cache);
}

#[test]
fn prefix_verification_does_not_take_the_replay_leaders_slot() {
    let path = file("separate-verification");
    let cache = std::path::PathBuf::from(format!("{path}.cache"));
    std::fs::write(&path, "1\n").unwrap();
    let checking = snapshot::verify_prefix(&cache, &path).unwrap();
    assert!(snapshot::lead_refresh(&cache, &path).unwrap().is_some());
    drop(checking);
    clean(&path, &cache);
}

#[test]
fn batched_notes_round_trip_at_worker_boundaries_and_survive_one_failed_path() {
    let path = file("many-notes");
    let cache = std::path::PathBuf::from(file("many-notes-cache"));
    std::fs::write(&path, "1\n").unwrap();
    let store = || Store::<Numbers>::with_keys(&path, "nowhere".into()).with_cache(cache.clone());
    let names: Vec<_> = (0..129).map(|i| format!("maker-{i}")).collect();
    store().remember_many(std::iter::empty::<(&str, String)>());
    assert!(!cache.exists());
    store().remember("blocked", "old");
    let blocked = std::fs::read_dir(&cache).unwrap().next().unwrap().unwrap().path();
    std::fs::remove_file(&blocked).unwrap();
    std::fs::create_dir(&blocked).unwrap();
    let read = store().note_reader();
    for count in [31, 32, 33, 129] {
        let mut keys = names[..count].to_vec();
        keys[count / 2] = "blocked".into();
        store().remember_many(keys.iter().map(|name| (name.as_str(), format!("새 {count}\n{name}"))));
        for name in &keys {
            let expected = if name == "blocked" { String::new() } else { format!("새 {count}\n{name}") };
            assert_eq!(store().remembered(name), expected);
            assert_eq!(read(name), expected);
        }
    }
    assert!(std::fs::read_dir(&cache).unwrap().all(|e| e.unwrap().path().extension().unwrap() == "note"));
    std::fs::remove_dir(blocked).unwrap();
    clean(&path, &cache);
}

#[test]
fn borrowed_parts_share_the_revision_validation_and_settled_receipt() {
    let file = file("parts-receipt");
    std::fs::write(&file, "1\n").unwrap();
    let mut writer = Store::<Numbers>::new(&file).with_sync();
    let first = writer.read_versioned().unwrap().1;
    for parts in [&[][..], &["", " \n"], &["2\n3", "4", "1"], &["2", "3", "4\r5"]] {
        assert!(writer.add_parts_at_with(parts, &first, |_| panic!("invalid parts")).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n");
        assert_eq!(writer.read_versioned().unwrap().1, first);
    }
    let parts = ["", "2\r\n3", " \n", "4", "5\n6\n"];
    let (next, receipt) = writer.add_parts_at_with(&parts, &first, |d| (d.last(), *d.settled)).unwrap();
    assert_eq!(receipt, (6, 6));
    assert!(writer.add_parts_at_with(&["7", "8"], &first, |_| panic!("stale")).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n2\n3\n4\n5\n6\n");
    let mut reader = Store::<Numbers>::new(&file);
    assert_eq!(reader.read_versioned().unwrap().1, next);
    std::fs::remove_file(file).unwrap();
}

#[test]
fn samples_follow_part_boundaries_and_only_publish_on_success() {
    let file = file("part-samples");
    std::fs::write(&file, "1\n").unwrap();
    let mut writer = Store::<Numbers>::new(&file);
    let first = writer.read_versioned().unwrap().1;
    assert!(writer.add_parts_observed(&["2", "1"], &first, |d| d.last(), |_, _| panic!("invalid")).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n");
    let parts = ["", "2\r\n3", " \n", "4", "5\n6\n", ""];
    let (_, receipt) =
        writer.add_parts_observed(&parts, &first, |d| d.last(), |d, samples| (*d.settled, samples.to_vec())).unwrap();
    assert_eq!(receipt, (6, vec![1, 1, 3, 3, 4, 6, 6]));
    assert!(writer.add_parts_observed(&["7"], &first, |_| panic!("stale"), |_, _| ()).is_err());
    std::fs::remove_file(file).unwrap();
}

#[test]
fn batched_refresh_defers_private_packing_until_publication_and_recovers_a_partial_line() {
    let path = file("batch-pack");
    let cache = std::path::PathBuf::from(format!("{path}.cache"));
    let mut reader =
        Store::<Numbers>::with_keys(&path, "nowhere".into()).with_cache(cache.clone()).with_batched_snapshots();
    reader.slow_refresh = Some(false);
    let mut out = std::fs::OpenOptions::new().create(true).append(true).open(&path).unwrap();
    let rows = |start: u64, end: u64| (start..end).map(|i| format!("{i}\n")).collect::<String>();
    out.write_all(rows(1, 32769).as_bytes()).unwrap();
    assert_eq!(reader.read().unwrap().last(), 32768);
    PART_CALLS.set(0);
    for start in [32769, 34817] {
        let end = (start + 2048).min(36864);
        out.write_all(rows(start, end).as_bytes()).unwrap();
        assert_eq!(reader.read().unwrap().last(), end - 1);
        assert_eq!(PART_CALLS.get(), 0);
    }
    out.write_all(b"36864").unwrap();
    assert_eq!(reader.read().unwrap().last(), 36863);
    assert_eq!(PART_CALLS.get(), 0);
    out.write_all(b"\n").unwrap();
    let (_, revision) = reader.read_versioned().unwrap();
    let publication = PART_CALLS.get();
    assert!(publication > 0);
    assert_eq!(snapshot::open::<Numbers>(&cache, &path).unwrap().read.lines, 36864);
    assert_eq!(Store::<Numbers>::with_keys(&path, "nowhere".into()).read_versioned().unwrap().1, revision);
    PART_CALLS.set(0);
    out.write_all(rows(36865, 41027).as_bytes()).unwrap();
    assert_eq!(reader.read().unwrap().last(), 41026);
    assert_eq!(PART_CALLS.get(), publication);
    assert_eq!(snapshot::open::<Numbers>(&cache, &path).unwrap().read.lines, 41026);
    drop(out);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir_all(cache).unwrap();
}

#[test]
fn external_appends_reuse_only_the_current_unshared_marker() {
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    let path = file("external-marker");
    let cache = std::path::PathBuf::from(file("external-marker-cache"));
    let mut reader = Store::<Numbers>::with_keys(&path, "nowhere".into()).with_cache(cache.clone());
    reader.slow_refresh = Some(false);
    std::fs::write(&path, (1..=1024).map(|i| format!("{i:01023}\n")).collect::<String>()).unwrap();
    let first = reader.read_versioned().unwrap().1;
    let mut append = |n| {
        writeln!(std::fs::OpenOptions::new().append(true).open(&path).unwrap(), "{n}").unwrap();
        assert_eq!(reader.read().unwrap().last(), n);
        assert!(snapshot::is_vouched::<Numbers>(&cache, &path, reader.stamp().unwrap(), &first));
    };
    append(2000);
    let marker = std::fs::read_dir(&cache)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "start"))
        .unwrap();
    let ino = || std::fs::metadata(&marker).unwrap().ino();
    let initial = ino();
    append(2001);
    assert_eq!(initial, ino());
    let moved = cache.join("moved");
    std::fs::rename(&marker, &moved).unwrap();
    let before = std::fs::read(&moved).unwrap();
    append(2002);
    assert_ne!(initial, ino());
    assert_eq!(before, std::fs::read(&moved).unwrap());
    let linked = cache.join("linked");
    std::fs::hard_link(&marker, &linked).unwrap();
    let before = std::fs::read(&linked).unwrap();
    append(2003);
    assert_eq!(before, std::fs::read(&linked).unwrap());
    drop(reader);
    clean(&path, &cache);
}

const REPLIES: Tool<Numbers> = Tool {
    name: "replies",
    statement: || "N".into(),
    questions: &[
        Question::new("sized", "bytes", "a reply of this many bytes", |_, n| {
            Ok("x".repeat(n.parse().map_err(|_| "not a number")?).into())
        }),
        Question::new("say", "word", "the same word", |_, word| Ok(word.into())),
        Question::new("two", "word", "two lines", |_, word| Ok(format!("{word}\n둘").into())),
    ],
};

const CHILD: &str = "LINES_REPLY_CHILD";

#[test]
fn reply_child() {
    let Ok(place) = std::env::var(CHILD) else { return };
    let mut out = std::io::stdout();
    out.write_all(b"\n\x02\n").and_then(|()| out.flush()).unwrap();
    if std::env::var_os("LINES_REPLY_JOINED").is_some() {
        let requests = std::io::read_to_string(std::io::stdin()).unwrap();
        let replies = REPLIES.batch(&mut Store::new(&place), &requests);
        writeln!(out, "{replies}").unwrap();
    } else {
        let _ = REPLIES.run(vec![place, "batch".into(), "-".into()]);
    }
    eprintln!("peak {}", peak());
    std::process::exit(0);
}

pub(crate) fn peak() -> u64 {
    let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    usage.ru_maxrss as u64 * unit
}

struct Replied {
    out: Vec<u8>,
    first: std::time::Duration,
    total: std::time::Duration,
    peak: u64,
}

fn replied(requests: &str, joined: bool, delay: u64, keep: bool) -> Replied {
    let place = file("replies");
    std::fs::write(&place, "").unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["tests::reply_child", "--exact", "--nocapture", "--test-threads=1"]).env(CHILD, &place);
    if joined {
        command.env("LINES_REPLY_JOINED", "1");
    }
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut said = BufReader::new(child.stdout.take().unwrap());
    let mut line = Vec::new();
    while line != b"\x02\n" {
        line.clear();
        assert_ne!(said.read_until(b'\n', &mut line).unwrap(), 0, "no marker");
    }
    let start = Instant::now();
    child.stdin.take().unwrap().write_all(requests.as_bytes()).unwrap();
    let (mut out, mut first, mut length) = (Vec::new(), None, 0);
    let mut part = vec![0; 64 << 10];
    loop {
        let read = said.read(&mut part).unwrap();
        if read == 0 {
            break;
        }
        first.get_or_insert_with(|| start.elapsed());
        length += read;
        if keep {
            out.extend_from_slice(&part[..read]);
        }
        thread::sleep(Duration::from_micros(delay));
    }
    let total = start.elapsed();
    let done = child.wait_with_output().unwrap();
    assert!(done.status.success() && length > 0);
    let errors = String::from_utf8(done.stderr).unwrap();
    let peak = errors.lines().find_map(|line| line.strip_prefix("peak ")).unwrap().parse().unwrap();
    std::fs::remove_file(place).unwrap();
    Replied { out, first: first.unwrap(), total, peak }
}

#[test]
fn streamed_and_joined_replies_carry_the_same_bytes() {
    let mixed = "sized 0\nsized 300000\n\ntwo 서울\nsay 부산\nnothing x\nbatch say 1\nsized 64\n";
    let long = "x".repeat(300000);
    let tools = ["sized", "say", "two", "add", "forget", "batch", "key"];
    let refused = [json!({"error":"no_tool","tool":"nothing","tools":tools}), json!({"error":"batch_in_batch"})];
    let said = [json!(""), json!(long), json!("서울\n둘"), json!("부산")];
    let last = [json!("x".repeat(64))];
    let wanted = said.iter().chain(&refused).chain(&last);
    let wanted: String = wanted.map(|said| format!("{said}\n")).collect();
    for joined in [false, true] {
        let got = replied(mixed, joined, 0, true);
        assert_eq!(String::from_utf8(got.out).unwrap(), wanted, "{joined}");
    }
}

#[test]
fn a_bundle_that_cannot_be_kept_is_answered_by_its_error() {
    let path = file("unkept");
    let (out, said) = sync_channel(WAITING);
    let (done, drained) = sync_channel(4);
    let (_reader, pipe) = std::io::pipe().unwrap();
    let pipe = File::from(std::os::fd::OwnedFd::from(pipe));
    out.send(("a".to_string(), Vec::new(), Some(done.clone()))).unwrap();
    out.send(("b".to_string(), Vec::new(), None)).unwrap();
    out.send(("c".to_string(), vec![pipe], Some(done))).unwrap();
    out.send(("d".to_string(), Vec::new(), None)).unwrap();
    drop(out);
    give_out(&said, File::create(&path).unwrap());
    assert_eq!(drained.try_iter().count(), 2);
    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!((lines.len(), lines[0], lines[3]), (4, "a", "d"), "{text}");
    assert!(lines[1] == lines[2] && lines[1].starts_with(r#"{"error":"done_but_not_synced","said":"#), "{text}");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_closed_output_takes_the_rest_without_holding_the_sender() {
    struct Closed;
    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }
    let (out, said) = sync_channel(WAITING);
    let writer = thread::spawn(move || give_out(&said, Closed));
    let mut output = Output { out, writer, bytes: 0 };
    for _ in 0..100 {
        output.send("x".repeat(WINDOW / 3), Vec::new());
    }
    drop(output.out);
    output.writer.join().unwrap();
}

#[test]
#[ignore = "a measurement"]
fn reply_cost() {
    const REPEATS: usize = 5;
    for (count, named) in [(1000, "1k"), (100_000, "100k")] {
        for size in [64, 4096] {
            let requests = format!("sized {size}\n").repeat(count);
            for (speed, delay) in [("fast", 0), ("slow", 200)] {
                for (way, joined) in [("off", false), ("joined", true)] {
                    let runs: Vec<Replied> = (0..REPEATS).map(|_| replied(&requests, joined, delay, false)).collect();
                    let values: [(&str, &str, Vec<u128>); 3] = [
                        ("first", "us", runs.iter().map(|run| run.first.as_micros()).collect()),
                        ("total", "us", runs.iter().map(|run| run.total.as_micros()).collect()),
                        ("rss", "bytes", runs.iter().map(|run| u128::from(run.peak)).collect()),
                    ];
                    for (what, unit, mut values) in values {
                        let name = format!("replies.{named}.{size}.{speed}.{way}.{what}");
                        println!("raw {name} {values:?}");
                        values.sort();
                        println!("measured {name} {} {unit}", values[REPEATS / 2]);
                    }
                }
            }
        }
    }
}

const DICE_CHILD: &str = "LINES_DICE_CHILD";
const DICE_ROUND: &str = "LINES_DICE_ROUND";
const DICE_ROUNDS: u64 = 20_000;

fn dice_round(round: u64, dice: &mut Dice) -> [u64; 2] {
    let sum = (0..2000).map(|_| dice.roll(1000)).sum();
    assert!(round != 1729 || std::env::var_os("LINES_DICE_FAILS").is_none(), "round fails");
    [1, sum]
}

#[test]
fn dice_child() {
    let Ok(way) = std::env::var(DICE_CHILD) else { return };
    match way.as_str() {
        "together" => {
            let workers = thread::available_parallelism().map_or(1, |n| n.get());
            let all = std::sync::Barrier::new(workers);
            rounds(workers as u64, |round, _| -> [u64; 0] {
                all.wait();
                panic!("round {round} fails")
            });
        }
        "full" => {
            assert_eq!(rounds(DICE_ROUNDS, dice_round)[0], DICE_ROUNDS);
        }
        _ => crate::dice::replay(DICE_ROUND, DICE_ROUNDS, dice_round),
    }
    eprintln!("peak {}", peak());
}

fn diced(way: &str, round: Option<&str>, fails: bool) -> (std::process::Output, Duration) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["tests::dice_child", "--exact", "--nocapture", "--test-threads=1"]).env(DICE_CHILD, way);
    command.env_remove(DICE_ROUND).env_remove("LINES_DICE_FAILS").env("RUST_BACKTRACE", "0");
    if let Some(round) = round {
        command.env(DICE_ROUND, round);
    }
    if fails {
        command.env("LINES_DICE_FAILS", "1");
    }
    let start = Instant::now();
    let done = command.output().unwrap();
    (done, start.elapsed())
}

fn failures(errors: &str) -> Vec<(u64, u64, String)> {
    let mut failures: Vec<_> = errors
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .map(|v| (v["round"].as_u64().unwrap(), v["seed"].as_u64().unwrap(), v["test"].as_str().unwrap().to_string()))
        .collect();
    failures.sort();
    failures
}

#[test]
fn failures_at_the_same_time_each_name_their_round_on_a_line_of_their_own() {
    let (done, _) = diced("together", None, false);
    let errors = String::from_utf8(done.stderr).unwrap();
    let workers = thread::available_parallelism().map_or(1, |n| n.get()) as u64;
    let wanted: Vec<_> = (0..workers).map(|r| (r, Dice::for_round(r).0, "tests::dice_child".to_string())).collect();
    assert!(!done.status.success());
    assert_eq!(failures(&errors), wanted, "{errors}");
    assert_eq!(errors.matches("panicked at src/tests.rs:").count() as u64, workers, "{errors}");
}

fn said(round: Option<&str>) -> (bool, String) {
    let (done, _) = diced("replay", round, false);
    (done.status.success(), String::from_utf8(done.stdout).unwrap() + &String::from_utf8(done.stderr).unwrap())
}

#[test]
fn a_replayed_round_is_the_round_of_the_full_run_and_the_full_run_stays_whole() {
    for round in [0, 1729, DICE_ROUNDS - 1] {
        let (seed, mut dice) = (Dice::for_round(round).0, Dice::for_round(round));
        let [one, sum] = dice_round(round, &mut dice);
        let line = format!("{{\"round\":{round},\"seed\":{seed},\"result\":[{one}, {sum}]}}");
        let (ok, text) = said(Some(&round.to_string()));
        assert!(ok && text.contains(&line), "{text}");
    }
    let (ok, text) = said(None);
    assert!(ok && !text.contains("\"round\""), "{text}");
    for wrong in ["20000", "-1", "x", ""] {
        let (ok, text) = said(Some(wrong));
        assert!(!ok && text.contains("LINES_DICE_ROUND must be an integer in 0..20000"), "{text}");
    }
    let (full, _) = diced("full", Some("1729"), false);
    assert!(full.status.success() && !String::from_utf8(full.stderr).unwrap().contains("\"round\""));
}

#[test]
#[ignore = "a measurement"]
fn replay_cost() {
    for (name, way, round) in [("full", "full", None), ("one", "replay", Some("1729"))] {
        for fails in [false, true] {
            let name = format!("dice.{name}.{}", if fails { "failing" } else { "passing" });
            let runs: Vec<_> = (0..7).map(|_| diced(way, round, fails)).collect();
            assert!(runs.iter().all(|(done, _)| done.status.success() != fails));
            let mut times: Vec<u128> = runs.iter().map(|(_, time)| time.as_micros()).collect();
            println!("raw {name}.us {times:?}");
            times.sort();
            println!("measured {name}.us {} us", times[3]);
            let done = &runs[0].0;
            if fails {
                println!("measured {name}.output_bytes {} bytes", done.stdout.len() + done.stderr.len());
            } else {
                let errors = String::from_utf8_lossy(&done.stderr);
                let peak = errors.lines().find_map(|line| line.strip_prefix("peak ")).unwrap();
                println!("measured {name}.rss {peak} bytes");
            }
        }
    }
}

fn said_before(word: &str, most: usize) -> Result<&str, String> {
    let ok = |c| matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '.' | '가'..='힣');
    if word.len() <= most && word.chars().all(ok) {
        return Ok(word);
    }
    Err(format!(
        "{} isn't a name: use a-z, A-Z, 가-힣, digits, `-` and `.`, at most {most}; other letters can look like these",
        crate::short(word)
    ))
}

fn prefix_first(word: &str, most: usize) -> Result<&str, String> {
    let wrong = |b: &u8| b.is_ascii() && !(b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'));
    if word.len() >= 32 && word.as_bytes()[..16].iter().any(wrong) {
        return Err(events::not_a_name(word, most));
    }
    events::name(word, most)
}

#[test]
fn name_errors_are_those_of_the_straightforward_rule_at_every_place() {
    for len in [31, 32, 33, 100, 231, 500, 501] {
        for bad in ["_", " ", "\0", "ᄀ", "а", "é", "가", "힣"] {
            for fill in ["a", "가a", "9.-"] {
                let base: String = fill
                    .chars()
                    .cycle()
                    .scan(0, |n, c| {
                        *n += c.len_utf8();
                        (*n <= len).then_some(c)
                    })
                    .collect();
                let base = format!("{base}{}", "z".repeat(len - base.len()));
                for place in [0, len / 2, len.saturating_sub(bad.len())] {
                    let at = base.floor_char_boundary(place);
                    let end = base.ceil_char_boundary((at + bad.len()).min(len));
                    let tail = len.saturating_sub(at + bad.len()).min(base.len() - end);
                    let word = format!("{}{bad}{}", &base[..at], &base[base.len() - tail..]);
                    for most in [NAME, LONG_NAME] {
                        assert_eq!(events::name(&word, most), said_before(&word, most), "{word:?}");
                        assert_eq!(prefix_first(&word, most), said_before(&word, most), "{word:?}");
                    }
                }
            }
        }
    }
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
        let check = if EARLY { prefix_first } else { events::name };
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

fn pays(long: bool, last: Option<&str>) -> String {
    let lines: String = (0..20_000)
        .map(|i| {
            if long == (i % 10 != 0) {
                format!("pay {}{i} {} 5\n", "n".repeat(227), "w".repeat(90))
            } else {
                format!("pay id{i} ann 5\n")
            }
        })
        .collect();
    lines + last.unwrap_or_default()
}

fn replayed<const EARLY: bool>(path: &str) -> Result<(u64, u64), String> {
    let mut store = Store::<Pays<EARLY>>::with_keys(path, "nowhere".into());
    store.read().map(|pays| (*pays.lines, pays.letters))
}

#[test]
fn a_ledger_says_the_same_with_the_names_checked_prefix_first() {
    let path = file("pays-same");
    let bad = format!("pay _{} ann 5\n", "n".repeat(230));
    let korean = format!("pay {}_ 김 5\n", "가".repeat(100));
    for long in [false, true] {
        for last in [None, Some(&bad), Some(&korean)] {
            std::fs::write(&path, pays(long, last.map(|s| s.as_str()))).unwrap();
            let (now, early) = (replayed::<false>(&path), replayed::<true>(&path));
            assert_eq!(now, early);
            assert_eq!(now.is_ok(), last.is_none());
            assert!(now.map_or_else(|error| error.contains("line 20001: "), |said| said.0 == 20_000));
        }
    }
    std::fs::remove_file(path).unwrap();
}

fn middle_and_high(name: &str, mut took: Vec<f64>, unit: &str) {
    took.sort_by(f64::total_cmp);
    println!("measured {name}.median {} {unit}", took[took.len() / 2]);
    println!("measured {name}.p95 {} {unit}", took[took.len() * 95 / 100]);
}

#[test]
#[ignore = "a measurement"]
fn name_cost() {
    let words = [
        ("short.valid", "ann.kim".to_string()),
        ("long.valid", "n".repeat(231)),
        ("korean.valid", "김".repeat(77)),
        ("long.bad_first", format!("_{}", "n".repeat(230))),
        ("long.bad_last", format!("{}_", "n".repeat(230))),
    ];
    for (kind, word) in &words {
        let lines = format!("pay {word} ann 5");
        let mut took: [Vec<f64>; 4] = Default::default();
        for _ in 0..200 {
            for (way, check) in [events::name, prefix_first].into_iter().enumerate() {
                let start = Instant::now();
                for _ in 0..1000 {
                    let _ = std::hint::black_box(check(std::hint::black_box(word), LONG_NAME));
                }
                took[way].push(start.elapsed().as_nanos() as f64 / 1000.0);
            }
            let start = Instant::now();
            for _ in 0..1000 {
                let mut space = [""; 4];
                let line = std::hint::black_box(&lines);
                let events = [Event("pay NAME WHO N", By::Admin, "")];
                let _ = std::hint::black_box(events::words_in(&events, line, &mut space));
            }
            took[2].push(start.elapsed().as_nanos() as f64 / 1000.0);
        }
        let [now, early, words_in, _] = took;
        middle_and_high(&format!("name.{kind}.now"), now, "ns");
        middle_and_high(&format!("name.{kind}.prefix_first"), early, "ns");
        middle_and_high(&format!("name.{kind}.words_in"), words_in, "ns");
    }
    let path = file("pays-cost");
    let bad = format!("pay _{} ann 5\n", "n".repeat(230));
    for (kind, long) in [("mostly_short", false), ("mostly_long", true)] {
        for (end, last) in [("valid", None), ("bad", Some(bad.as_str()))] {
            std::fs::write(&path, pays(long, last)).unwrap();
            let mut took: [Vec<f64>; 2] = Default::default();
            for pair in 0..40 {
                for way in [pair % 2, 1 - pair % 2] {
                    let start = Instant::now();
                    let said = if way == 0 { replayed::<false>(&path) } else { replayed::<true>(&path) };
                    took[way].push(start.elapsed().as_nanos() as f64 / 1000.0);
                    assert_eq!(said.is_ok(), last.is_none());
                }
            }
            let [now, early] = took;
            middle_and_high(&format!("replay.{kind}.{end}.now"), now, "us");
            middle_and_high(&format!("replay.{kind}.{end}.prefix_first"), early, "us");
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Keep {
    Now,
    Density,
    Aged,
    Aged2,
    Gdsf,
}

const KEEPS: [(&str, Keep); 5] = [
    ("now", Keep::Now),
    ("density", Keep::Density),
    ("aged", Keep::Aged),
    ("aged2", Keep::Aged2),
    ("gdsf", Keep::Gdsf),
];

fn kept_under(files: &[(u64, u64)], trace: &[usize], limit: u64, keep: Keep, touch: bool) -> (Vec<u64>, u64) {
    let mut held: Vec<(SystemTime, SystemTime, u64, usize)> = Vec::new();
    let (mut took, mut most) = (Vec::with_capacity(trace.len()), 0);
    let (mut inflated, mut floor) = (vec![0.0; files.len()], 0.0f64);
    let dense = |file: usize| files[file].0 as f64 / files[file].1 as f64;
    for (step, &file) in trace.iter().enumerate() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000 + step as u64);
        if let Some(entry) = held.iter_mut().find(|entry| entry.3 == file) {
            if touch {
                entry.1 = now;
                inflated[file] = floor + dense(file);
            }
            took.push(0);
            continue;
        }
        let (cost, bytes) = files[file];
        took.push(cost);
        held.push((now, now, bytes, file));
        inflated[file] = floor + dense(file);
        if keep == Keep::Now {
            snapshot::order(&mut held, now);
        } else {
            held.sort();
            let end = held.len().saturating_sub(2);
            let worth = |entry: &(SystemTime, SystemTime, u64, usize)| {
                let density = dense(entry.3);
                let age = now.duration_since(entry.1).unwrap().as_secs_f64() + 1.0;
                match keep {
                    Keep::Aged => density / age,
                    Keep::Aged2 => density / (age * age),
                    Keep::Gdsf => inflated[entry.3],
                    _ => density,
                }
            };
            held[..end].sort_by(|a, b| worth(a).total_cmp(&worth(b)));
        }
        let (mut bytes, mut count, mut left) = (0, 0, Vec::new());
        for &entry in held.iter().rev() {
            if snapshot::keeps(count, entry.2, limit.saturating_sub(bytes)) {
                bytes += entry.2;
                count += 1;
                left.push(entry);
            } else {
                floor = floor.max(inflated[entry.3]);
            }
        }
        held = left;
        most = most.max(bytes);
    }
    (took, most)
}

fn bits(set: u128) -> impl Iterator<Item = usize> {
    (0..128).filter(move |at| set >> at & 1 != 0)
}

fn maximal(pool: &[(u64, usize)], room: u64, slots: usize, left_out: u64, kept: u128, out: &mut impl FnMut(u128)) {
    let all: u64 = pool.iter().map(|entry| entry.0).sum();
    if all <= room && pool.len() <= slots {
        if slots == pool.len() || left_out > room - all {
            out(pool.iter().fold(kept, |kept, entry| kept | 1 << entry.1));
        }
        return;
    }
    let (size, at) = pool[0];
    if size <= room && slots > 0 {
        maximal(&pool[1..], room - size, slots - 1, left_out, kept | 1 << at, out);
    }
    maximal(&pool[1..], room, slots, left_out.min(size), kept, out);
}

fn room_for(files: &[(u64, u64)], limit: u64) -> u64 {
    let mut sizes: Vec<u64> = files.iter().map(|file| file.1).collect();
    sizes.sort_by(|a, b| b.cmp(a));
    limit.max(sizes.iter().take(2).sum())
}

fn least_replay(files: &[(u64, u64)], trace: &[usize], limit: u64) -> u64 {
    let limit = room_for(files, limit);
    let mut states = std::collections::HashMap::from([(0u128, 0u64)]);
    for (step, &file) in trace.iter().enumerate() {
        let alive = trace[step + 1..].iter().fold(0u128, |alive, &next| alive | 1 << next);
        let mut next = std::collections::HashMap::new();
        for (held, cost) in states {
            let mut put = |key, cost: u64| {
                let least = next.entry(key).or_insert(cost);
                *least = cost.min(*least);
            };
            if held >> file & 1 != 0 {
                put(held & alive, cost);
                continue;
            }
            let cost = cost + files[file].0;
            let mut pool: Vec<_> = bits((held | 1 << file) & alive).map(|at| (files[at].1, at)).collect();
            pool.sort_by(|a, b| b.cmp(a));
            maximal(&pool, limit, 64, u64::MAX, 0, &mut |held| put(held, cost));
        }
        states = next;
    }
    states.into_values().min().unwrap()
}

fn brute(files: &[(u64, u64)], trace: &[usize], limit: u64, held: u32) -> u64 {
    let Some((&file, rest)) = trace.split_first() else { return 0 };
    if held >> file & 1 != 0 {
        return brute(files, rest, limit, held);
    }
    let size = |set: u32| bits(set.into()).map(|at| files[at].1).sum::<u64>();
    let pool = held | 1 << file;
    let kept = (0..=pool).filter(|&set| set & !pool == 0 && size(set) <= limit);
    files[file].0 + kept.map(|set| brute(files, rest, limit, set)).min().unwrap()
}

#[test]
fn the_least_replay_is_that_of_every_way_tried_and_no_order_beats_it() {
    for [_, _] in [rounds(300, |_, dice| {
        let files: Vec<(u64, u64)> = (0..5).map(|_| (1 + dice.roll(100), 1 + dice.roll(8))).collect();
        let trace: Vec<usize> = (0..9).map(|_| dice.roll(5) as usize).collect();
        let limit = dice.roll(24);
        let least = least_replay(&files, &trace, limit);
        assert_eq!(least, brute(&files, &trace, room_for(&files, limit), 0), "{files:?} {trace:?} {limit}");
        for (_, keep) in KEEPS {
            assert!(kept_under(&files, &trace, limit, keep, true).0.iter().sum::<u64>() >= least, "{keep:?}");
        }
        [0, 0]
    })] {}
}

const KEPT_CHILD: &str = "LINES_KEPT_CHILD";

#[test]
fn kept_child() {
    let Ok(plan) = std::env::var(KEPT_CHILD) else { return };
    let plan = std::fs::read_to_string(plan).unwrap();
    let mut lines = plan.lines();
    let cache = std::path::PathBuf::from(lines.next().unwrap());
    let ledgers: Vec<&str> = lines.by_ref().take(6).collect();
    let start = Instant::now();
    for step in lines {
        let (at, held) = step.split_once(' ').unwrap();
        let at: usize = at.parse().unwrap();
        fn read<D: Document>(path: &str, cache: Option<&std::path::Path>) {
            let mut store = Store::<D>::with_keys(path, "nowhere".into());
            if let Some(cache) = cache {
                store = store.with_cache(cache.into());
            }
            std::hint::black_box(store.read().unwrap());
        }
        let cache = (held == "held").then_some(cache.as_path());
        if at.is_multiple_of(2) { read::<Numbers>(ledgers[at], cache) } else { read::<Pays<false>>(ledgers[at], cache) }
    }
    eprintln!("replay_ms {}\npeak {}", start.elapsed().as_millis(), peak());
}

fn kept_for_real(files: &[(u64, u64)], limit: u64, texts: &[String]) {
    let (cache, plan) = (std::path::PathBuf::from(file("kept-cache")), file("kept-plan"));
    let ledgers: Vec<String> = (0..texts.len()).map(|at| file(&format!("kept-{at}"))).collect();
    for (at, (path, text)) in ledgers.iter().zip(texts).enumerate() {
        std::fs::write(path, text).unwrap();
        let cache = cache.clone();
        if at.is_multiple_of(2) {
            Store::<Numbers>::with_keys(path, "nowhere".into()).with_cache(cache).read().unwrap();
        } else {
            Store::<Pays<false>>::with_keys(path, "nowhere".into()).with_cache(cache).read().unwrap();
        }
    }
    let order: Vec<usize> = traces(files)
        .into_iter()
        .filter(|(name, _)| ["skewed", "hot_and_sweep", "shift"].contains(name))
        .flat_map(|(_, order)| order)
        .collect();
    for (name, keep) in KEEPS {
        let took = kept_under(files, &order, limit, keep, true).0;
        let steps: String = order
            .iter()
            .zip(took)
            .map(|(at, took)| format!("{} {}\n", at * 5 % 6, if took == 0 { "held" } else { "gone" }))
            .collect();
        std::fs::write(&plan, format!("{}\n{}\n{steps}", cache.display(), ledgers.join("\n"))).unwrap();
        let mut said: [Vec<u64>; 2] = Default::default();
        for _ in 0..3 {
            let done = Command::new(std::env::current_exe().unwrap())
                .args(["tests::kept_child", "--exact", "--nocapture", "--test-threads=1"])
                .env(KEPT_CHILD, &plan)
                .output()
                .unwrap();
            assert!(done.status.success(), "{done:?}");
            let errors = String::from_utf8(done.stderr).unwrap();
            for (at, word) in ["replay_ms ", "peak "].into_iter().enumerate() {
                said[at].push(errors.lines().find_map(|line| line.strip_prefix(word)).unwrap().parse().unwrap());
            }
        }
        said.iter_mut().for_each(|said| said.sort());
        println!("measured snapshots.real.{name}.total_ms {} ms", said[0][0]);
        println!("measured snapshots.real.{name}.rss_bytes {} bytes", said[1][1]);
    }
    for path in ledgers.iter().chain([&plan]) {
        std::fs::remove_file(path).unwrap();
    }
    std::fs::remove_dir_all(cache).unwrap();
}

fn recording_cost() {
    use std::os::unix::fs::FileExt;
    let folder = std::path::PathBuf::from(file("record-folder"));
    std::fs::create_dir_all(&folder).unwrap();
    let paths: Vec<_> = (0..64).map(|at| folder.join(format!("{at}.lines"))).collect();
    paths.iter().for_each(|path| std::fs::write(path, [1; 8]).unwrap());
    let written = std::fs::OpenOptions::new().write(true).open(&paths[0]).unwrap();
    let mut best = [u128::MAX; 3];
    for _ in 0..500 {
        let start = Instant::now();
        written.write_all_at(&[2; 8], 8).unwrap();
        best[0] = best[0].min(start.elapsed().as_nanos());
        let start = Instant::now();
        snapshot::tidy(&folder, 1 << 28).unwrap();
        best[1] = best[1].min(start.elapsed().as_nanos());
        let start = Instant::now();
        for path in &paths {
            let mut cost = [0; 8];
            std::fs::File::open(path).unwrap().read_exact_at(&mut cost, 0).unwrap();
            std::hint::black_box(cost);
        }
        best[2] = best[2].min(start.elapsed().as_nanos());
    }
    println!("measured snapshots.record.write_ns {} ns", best[0]);
    println!("measured snapshots.record.tidy_of_64.now_ns {} ns", best[1]);
    println!("measured snapshots.record.tidy_of_64.costs_read_ns {} ns", best[2]);
    std::fs::remove_dir_all(folder).unwrap();
}

fn traces(costs: &[(u64, u64)]) -> Vec<(&'static str, Vec<usize>)> {
    let files = costs.len();
    let mut dense: Vec<usize> = (0..files).collect();
    dense.sort_by(|&a, &b| (costs[b].0 * costs[a].1).cmp(&(costs[a].0 * costs[b].1)));
    let orphaned =
        (0..files * 16).map(|i| dense[i % (files / 2) + if i < files * 8 { 0 } else { files / 2 }]).collect();
    let forward: Vec<usize> = (0..files * 8).map(|i| i % files).collect();
    let reverse = forward.iter().map(|&i| files - 1 - i).collect();
    let twice = (0..files * 4).flat_map(|i| [i % files; 2]).collect();
    let mut dice = Dice(7);
    let random = (0..files * 8).map(|_| dice.roll(files as u64) as usize).collect();
    let skewed = (0..files * 8)
        .map(|_| if dice.roll(5) == 0 { dice.roll(files as u64) as usize } else { dice.roll(4) as usize * 3 })
        .collect();
    let hot_and_sweep = (0..files * 8).map(|i| if i % 2 == 0 { i / 2 % 4 } else { i / 2 % files }).collect();
    vec![
        ("forward", forward),
        ("reverse", reverse),
        ("twice", twice),
        ("random", random),
        ("skewed", skewed),
        ("hot_and_sweep", hot_and_sweep),
        ("shift", (0..files * 16).map(|i| i % (files / 2) + if i < files * 8 { 0 } else { files / 2 }).collect()),
        ("orphaned", orphaned),
    ]
}

#[test]
fn every_replacement_order_keeps_the_limit_and_the_two_latest() {
    let files: Vec<(u64, u64)> = (0..12).map(|i| (1 + i * i, 4096 << (i % 3))).collect();
    for (_, trace) in traces(&files) {
        for (_, keep) in KEEPS {
            for touch in [false, true] {
                let (took, most) = kept_under(&files, &trace, 40_960, keep, touch);
                assert!(most <= 40_960 && took.len() == trace.len(), "{keep:?}");
                let (alone, _) = kept_under(&files, &[0, 1, 0, 1], 0, keep, touch);
                assert_eq!(alone[2..], [0, 0], "{keep:?}");
            }
        }
    }
}

#[test]
fn an_evicted_snapshot_changes_no_answer_and_no_ledger_byte() {
    let cache = std::path::PathBuf::from(file("evicted-folder"));
    let paths: Vec<String> = (0..3).map(|i| file(&format!("evicted-{i}"))).collect();
    let ask = |path: &str| {
        let mut store = Store::<Numbers>::with_keys(path, "nowhere".into()).with_cache(cache.clone());
        TOOL.ask(&mut store, "state", "").unwrap()
    };
    let snapshots = || {
        let all = std::fs::read_dir(&cache).unwrap().map(|entry| entry.unwrap().path());
        all.filter(|path| path.extension().is_some_and(|end| end == "lines")).count()
    };
    let before: Vec<(String, Vec<u8>)> = paths
        .iter()
        .map(|path| {
            std::fs::write(path, (1..3000).map(|n| format!("{n}\n")).collect::<String>()).unwrap();
            (ask(path), std::fs::read(path).unwrap())
        })
        .collect();
    assert_eq!(snapshots(), 3);
    snapshot::tidy(&cache, 0).unwrap();
    assert_eq!(snapshots(), 2);
    for (path, (answer, bytes)) in paths.iter().zip(before) {
        assert_eq!((ask(path), std::fs::read(path).unwrap()), (answer, bytes));
        std::fs::remove_file(path).unwrap();
    }
    std::fs::remove_dir_all(cache).unwrap();
}

fn derived<D: Document>(text: &str) -> (u64, u64) {
    let (path, cache) = (file("derived"), std::path::PathBuf::from(file("derived-folder")));
    std::fs::write(&path, text).unwrap();
    let cost = (0..9)
        .map(|_| {
            let mut store = Store::<D>::with_keys(&path, "nowhere".into());
            let start = Instant::now();
            store.read().unwrap();
            start.elapsed().as_micros() as u64
        })
        .min()
        .unwrap();
    Store::<D>::with_keys(&path, "nowhere".into()).with_cache(cache.clone()).ready(["state"]).unwrap();
    let all = std::fs::read_dir(&cache).unwrap().map(|entry| entry.unwrap().path());
    let saved = all.filter(|path| path.extension().is_some_and(|end| end == "lines")).collect::<Vec<_>>();
    let [saved] = &saved[..] else { panic!("{saved:?}") };
    let bytes = std::os::unix::fs::MetadataExt::blocks(&saved.metadata().unwrap()) * 512;
    std::fs::remove_dir_all(cache).unwrap();
    std::fs::remove_file(path).unwrap();
    (cost.max(1), bytes)
}

#[test]
#[ignore = "a measurement"]
fn replacement_cost() {
    let (mut files, mut texts) = (Vec::new(), Vec::new());
    for lines in [10_000, 40_000, 160_000] {
        let numbers: String = (1..=lines).map(|n| format!("{n}\n")).collect();
        let pays: String = (0..lines).map(|i| format!("pay id{i} ann 5\n")).collect();
        for (kind, (cost, bytes)) in
            [("numbers", derived::<Numbers>(&numbers)), ("pays", derived::<Pays<false>>(&pays))]
        {
            println!("raw snapshots.{kind}.{lines} replay_us {cost} disk_bytes {bytes}");
            files.push((cost, bytes));
        }
        texts.extend([numbers, pays]);
    }
    let files: Vec<(u64, u64)> = (0..24).map(|i| files[i * 5 % 6]).collect();
    let limit = files.iter().map(|file| file.1).sum::<u64>() / 3;
    for (name, keep) in KEEPS {
        let (mut all, mut peak) = (Vec::new(), 0);
        for (trace, order) in traces(&files) {
            for (seen, touch) in [("atime", true), ("noatime", false)] {
                let (mut took, most) = kept_under(&files, &order, limit, keep, touch);
                println!("measured snapshots.{trace}.{seen}.{name}.sum_us {} us", took.iter().sum::<u64>());
                all.extend_from_slice(&took);
                took.sort();
                println!("measured snapshots.{trace}.{seen}.{name}.p95_us {} us", took[took.len() * 95 / 100]);
                peak = peak.max(most);
            }
        }
        println!("measured snapshots.all.{name}.sum_us {} us", all.iter().sum::<u64>());
        all.sort();
        println!("measured snapshots.all.{name}.p95_us {} us", all[all.len() * 95 / 100]);
        println!("measured snapshots.all.{name}.disk_bytes {peak} bytes");
    }
    let mut least = 0;
    for (trace, order) in traces(&files) {
        let sum = least_replay(&files, &order, limit);
        println!("measured snapshots.{trace}.optimal.sum_us {sum} us");
        least += 2 * sum;
    }
    println!("measured snapshots.all.optimal.sum_us {least} us");
    let dear = [files[files.iter().enumerate().max_by_key(|(_, file)| file.0).unwrap().0]; 64];
    let abandoned: Vec<(u64, u64)> = dear.into_iter().chain([files[0]; 3]).collect();
    let order: Vec<usize> = (0..64).chain((0..90).map(|i| 64 + i % 3)).collect();
    for (name, keep) in KEEPS {
        for (seen, touch) in [("atime", true), ("noatime", false)] {
            let mut took = kept_under(&abandoned, &order, 1 << 30, keep, touch).0;
            println!("measured snapshots.abandoned.{seen}.{name}.sum_us {} us", took.iter().sum::<u64>());
            took.sort();
            println!("measured snapshots.abandoned.{seen}.{name}.p95_us {} us", took[took.len() * 95 / 100]);
        }
    }
    println!("measured snapshots.abandoned.optimal.sum_us {} us", least_replay(&abandoned, &order, 1 << 30));
    kept_for_real(&files, limit, &texts);
    recording_cost();
}

#[test]
#[ignore = "a measurement"]
fn tidy_of_a_full_folder_cost() {
    let cache = std::path::PathBuf::from(file("full-folder"));
    let path = file("full-folder-ledger");
    std::fs::write(&path, "1\n").unwrap();
    let held = snapshot::alone(&cache, &path).unwrap();
    drop(snapshot::verify_prefix(&cache, &path).unwrap());
    let written = |name: String, seconds: u64| {
        let file = std::fs::File::create(cache.join(name)).unwrap();
        std::io::Write::write_all(&mut &file, b"told").unwrap();
        file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(seconds)).unwrap();
    };
    (0..5200).for_each(|at| written(format!("{at}.note"), 10_000 - at));
    (0..70).for_each(|at| written(format!("{at}.lines"), 100 - at));
    let files = || std::fs::read_dir(&cache).unwrap().map(|entry| entry.unwrap().path()).collect::<Vec<_>>();
    // A lock keeps the time it was made: opening it again writes nothing.
    for lock in files().iter().filter(|path| path.extension().is_some_and(|end| end == "lock")) {
        std::fs::File::open(lock).unwrap().set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
    }
    let before = files();
    let start = Instant::now();
    snapshot::tidy(&cache, 1 << 28).unwrap();
    let took = start.elapsed().as_micros();
    let after = files();
    let locks = |all: &[std::path::PathBuf]| {
        all.iter().filter(|path| path.extension().is_some_and(|end| end == "lock")).count()
    };
    let bytes: u64 = after.iter().map(|path| std::fs::metadata(path).unwrap().len()).sum();
    println!("measured tidy.full.visited {} files", before.len());
    println!("measured tidy.full.removed {} files", before.len() - after.len());
    println!("measured tidy.full.locks_removed {} files", locks(&before) - locks(&after));
    println!("measured tidy.full.left_bytes {bytes} bytes");
    println!("measured tidy.full.us {took} us");
    drop(held);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir_all(cache).unwrap();
}

#[test]
fn cost_per_byte_alone_keeps_dear_snapshots_that_are_never_read_again() {
    let files: Vec<(u64, u64)> = (0..67).map(|i| (if i < 64 { 100_000 } else { 10 }, 4096)).collect();
    let trace: Vec<usize> = (0..64).chain((0..90).map(|i| 64 + i % 3)).collect();
    let later = |keep| kept_under(&files, &trace, 1 << 30, keep, true).0[64..].iter().sum::<u64>();
    assert_eq!((later(Keep::Now), later(Keep::Density)), (30, 900));
    assert_eq!(least_replay(&files, &trace, 1 << 30), 64 * 100_000 + 30);
    for (name, keep) in &KEEPS[1..] {
        assert!(later(*keep) > 30, "{name} {}", later(*keep));
    }
}

type Marks = Vec<(&'static str, Instant)>;

thread_local! { static MARKS: std::cell::RefCell<Option<Marks>> = const { std::cell::RefCell::new(None) }; }

pub(crate) fn mark(at: &'static str) {
    MARKS.with_borrow_mut(|marks| marks.iter_mut().for_each(|marks| marks.push((at, Instant::now()))));
}

fn marked<R>(work: impl FnOnce() -> R) -> (R, Marks) {
    MARKS.set(Some(Vec::new()));
    let made = work();
    (made, MARKS.take().unwrap())
}

fn between(marks: &Marks, from: &str, to: &str) -> f64 {
    let at = |name| marks.iter().find(|mark| mark.0 == name).unwrap().1;
    at(to).duration_since(at(from)).as_nanos() as f64 / 1000.0
}

struct Bank {
    text: Text,
    amounts: Array<u64>,
    total: Whole<u64>,
}

impl Document for Bank {
    fn new(text: Text) -> Self {
        Bank { text, amounts: Array::default(), total: Whole::default() }
    }

    fn text(&mut self) -> &mut Text {
        &mut self.text
    }

    fn check(&self, line: &str) -> Result<(), String> {
        let mut space = [""; 4];
        let words = events::words_in(&PAYS, line, &mut space)?;
        events::name(words[1], LONG_NAME)?;
        words[3].parse::<u64>().map(|_| ()).map_err(|_| "not an amount".into())
    }

    fn add(&mut self, _: u64, line: &str) -> Result<(), String> {
        self.check(line)?;
        let amount = line.rsplit(' ').next().unwrap().parse().unwrap();
        self.amounts.push(amount);
        *self.total += amount;
        Ok(())
    }

    fn parts(&mut self) -> Vec<&mut dyn Part> {
        vec![&mut self.amounts, &mut self.total]
    }

    fn signer<'a>(&self, line: &'a str) -> Signer<'a> {
        events::signer(&PAYS, line)
    }
}

const RECEIPTS: [&str; 3] = ["summary", "detail", "none"];

fn receipt(kind: &str, bank: &Bank, claims: usize) -> String {
    match kind {
        "summary" => format!("{} {}", bank.amounts.len(), *bank.total),
        "detail" => {
            (bank.amounts.len() - claims..bank.amounts.len()).map(|at| format!("{at} {}\n", bank.amounts[at])).collect()
        }
        _ => String::new(),
    }
}

fn claims(who: &str, count: usize) -> String {
    (0..count).map(|i| format!("pay {who}-{i} ann {}\n", 1 + i % 100)).collect()
}

struct Till {
    folder: std::path::PathBuf,
    path: String,
    start: Vec<u8>,
}

impl Till {
    fn new(name: &str) -> Self {
        let folder = std::path::PathBuf::from(file(&format!("till-{name}")));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("ledger").to_str().unwrap().to_string();
        std::fs::write(&path, "").unwrap();
        let mut till = Till { folder, path, start: Vec::new() };
        till.store().key("boss").unwrap();
        till.start = std::fs::read(&till.path).unwrap();
        till
    }

    fn store(&self) -> Store<Bank> {
        Store::with_keys(&self.path, self.folder.join("keys")).with_cache(self.folder.join("cache")).with_sync()
    }
}

#[test]
fn a_payout_is_marked_in_the_order_of_its_work_and_only_when_asked() {
    let till = Till::new("marks");
    let mut store = till.store();
    store.slow_refresh = Some(true);
    let revision = store.read_versioned().unwrap().1;
    let ((next, said), marks) =
        marked(|| store.add_at_with(&claims("a", 3), &revision, |bank| receipt("detail", bank, 3)).unwrap());
    let names: Vec<_> = marks.iter().map(|mark| mark.0).collect();
    assert_eq!(names, ["start", "locked", "refreshed", "applied", "projected", "written", "synced", "done"]);
    assert_eq!(said, "0 1\n1 2\n2 3\n");
    store.slow_refresh = Some(false);
    store.add_at_with(&claims("b", 1), &next, |_| ()).unwrap();
    assert!(MARKS.with_borrow(Option::is_none));
    let stale = store.add_at_with(&claims("c", 1), &revision, |_| ()).unwrap_err();
    assert!(stale.starts_with("ledger_changed"), "{stale}");
    let mut again = till.store();
    again.slow_refresh = Some(false);
    let bank = again.read().unwrap();
    assert_eq!(bank.amounts.iter().copied().collect::<Vec<_>>(), [1, 2, 3, 1]);
    assert_eq!(*bank.total, 7);
    std::fs::remove_dir_all(till.folder).unwrap();
}

const PHASES: [(&str, &str, &str); 7] = [
    ("lock", "start", "locked"),
    ("refresh", "locked", "refreshed"),
    ("verify", "refreshed", "applied"),
    ("receipt", "applied", "projected"),
    ("write", "projected", "written"),
    ("sync", "written", "synced"),
    ("publish", "synced", "done"),
];

const CONTENDED: &str = "LINES_PAYOUT_CHILD";
const WRITERS: usize = 2;
const BATCHES: usize = 16;
const BATCH: usize = 512;
const BEFORE: usize = 4096;

#[test]
fn payout_child() {
    let Ok(case) = std::env::var(CONTENDED) else { return };
    let words: Vec<&str> = case.split(' ').collect();
    let (readers, kind, folder) = (words[0].parse::<usize>().unwrap(), words[1], std::path::PathBuf::from(words[2]));
    let path = folder.join("ledger").to_str().unwrap().to_string();
    let till = Till { folder, path, start: Vec::new() };
    let writing = std::sync::atomic::AtomicUsize::new(WRITERS);
    let start = Instant::now();
    let (waits, holds, stale, reads) = thread::scope(|scope| {
        let writers: Vec<_> = (0..WRITERS)
            .map(|writer| {
                let (till, writing) = (&till, &writing);
                scope.spawn(move || {
                    let mut store = till.store();
                    let (mut waits, mut holds, mut stale) = (Vec::new(), Vec::new(), 0);
                    for batch in 0..BATCHES {
                        let claims = claims(&format!("w{writer}b{batch}"), BATCH);
                        loop {
                            let revision = store.read_versioned().unwrap().1;
                            let (added, marks) =
                                marked(|| store.add_at_with(&claims, &revision, |bank| receipt(kind, bank, BATCH)));
                            waits.push(between(&marks, "start", "locked"));
                            match added {
                                Ok(said) => {
                                    std::hint::black_box(said);
                                    holds.push(between(&marks, "locked", "done"));
                                    break;
                                }
                                Err(error) => {
                                    assert!(error.starts_with("ledger_changed"), "{error}");
                                    stale += 1;
                                }
                            }
                        }
                    }
                    writing.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    (waits, holds, stale)
                })
            })
            .collect();
        let readers: Vec<_> = (0..readers)
            .map(|_| {
                let (till, writing) = (&till, &writing);
                scope.spawn(move || {
                    let mut store = till.store();
                    let mut waits = Vec::new();
                    while writing.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                        let (seen, marks) = marked(|| store.read().map(|bank| bank.amounts.len()));
                        assert_eq!((seen.unwrap() - BEFORE) % BATCH, 0, "a batch is seen whole");
                        waits.push(between(&marks, "reading", "read-locked"));
                        thread::sleep(Duration::from_millis(1));
                    }
                    waits
                })
            })
            .collect();
        let (mut waits, mut holds, mut stale) = (Vec::new(), Vec::new(), 0);
        for writer in writers {
            let (more, held, again) = writer.join().unwrap();
            waits.extend(more);
            holds.extend(held);
            stale += again;
        }
        let reads: Vec<f64> = readers.into_iter().flat_map(|reader| reader.join().unwrap()).collect();
        (waits, holds, stale, reads)
    });
    let took = start.elapsed().as_nanos() as f64;
    let peak = peak();
    let mut again = till.store();
    let text = std::fs::read_to_string(&till.path).unwrap();
    let ids: BTreeSet<&str> = text.lines().filter_map(|line| line.strip_prefix("pay ")?.split(' ').next()).collect();
    let all = BEFORE + WRITERS * BATCHES * BATCH;
    let amounts = |count: usize| (0..count).map(|i| 1 + i as u64 % 100).sum::<u64>();
    let bank = again.read().unwrap();
    assert_eq!((ids.len(), bank.amounts.len()), (all, all));
    assert_eq!(*bank.total, amounts(BEFORE) + (WRITERS * BATCHES) as u64 * amounts(BATCH));
    let line = text.lines().filter(|line| line.starts_with("pay "));
    assert!(line.enumerate().all(|(at, line)| line.split(' ').nth(3).unwrap().parse() == Ok(bank.amounts[at])));
    let at = |mut all: Vec<f64>, percent: usize| {
        all.sort_by(f64::total_cmp);
        all[all.len() * percent / 100]
    };
    let paid = (WRITERS * BATCHES * BATCH) as f64;
    let said = [
        ("writer.ns_per_claim", took / paid, "ns"),
        ("writer.wait_p50_us", at(waits.clone(), 50), "us"),
        ("writer.wait_p95_us", at(waits, 95), "us"),
        ("writer.held_p50_us", at(holds.clone(), 50), "us"),
        ("writer.held_p95_us", at(holds, 95), "us"),
        ("writer.stale", stale as f64, "retries"),
        ("reader.us_per_read", took / 1000.0 / reads.len() as f64, "us"),
        ("reader.wait_p50_us", at(reads.clone(), 50), "us"),
        ("reader.wait_p95_us", at(reads, 95), "us"),
        ("rss_bytes", peak as f64, "bytes"),
    ];
    for (name, value, unit) in said {
        eprintln!("said {name} {value} {unit}");
    }
}

#[test]
#[ignore = "a measurement"]
fn payout_cost() {
    for count in [512, 4096, 32768] {
        let till = Till::new("phases");
        let batch = claims("a", count);
        for kind in RECEIPTS {
            let mut best = [f64::MAX; PHASES.len() + 1];
            for _ in 0..if count > 4096 { 5 } else { 15 } {
                std::fs::write(&till.path, &till.start).unwrap();
                _ = std::fs::remove_dir_all(till.folder.join("cache"));
                let mut store = till.store();
                let revision = store.read_versioned().unwrap().1;
                let (_, marks) =
                    marked(|| store.add_at_with(&batch, &revision, |bank| receipt(kind, bank, count)).unwrap());
                for (best, (_, from, to)) in best.iter_mut().zip(PHASES) {
                    *best = best.min(between(&marks, from, to));
                }
                best[PHASES.len()] = best[PHASES.len()].min(between(&marks, "start", "done"));
            }
            for (name, best) in PHASES.map(|phase| phase.0).into_iter().chain(["all"]).zip(best) {
                println!("measured payout.{count}.{kind}.{name}_us {best} us");
            }
        }
        std::fs::remove_dir_all(till.folder).unwrap();
    }
    for readers in [1, 8] {
        for kind in RECEIPTS {
            let mut runs = std::collections::BTreeMap::<(String, String), Vec<f64>>::new();
            for _ in 0..5 {
                let till = Till::new("contended");
                till.store().add(&claims("before", BEFORE)).unwrap();
                let done = Command::new(std::env::current_exe().unwrap())
                    .args(["tests::payout_child", "--exact", "--nocapture", "--test-threads=1"])
                    .env(CONTENDED, format!("{readers} {kind} {}", till.folder.display()))
                    .output()
                    .unwrap();
                assert!(done.status.success(), "{done:?}");
                let said = String::from_utf8(done.stderr).unwrap();
                for line in said.lines().filter_map(|line| line.strip_prefix("said ")) {
                    let [name, value, unit] = line.split(' ').collect::<Vec<_>>()[..] else { panic!("{line}") };
                    runs.entry((name.into(), unit.into())).or_default().push(value.parse().unwrap());
                }
                std::fs::remove_dir_all(till.folder).unwrap();
            }
            for ((name, unit), mut values) in runs {
                values.sort_by(f64::total_cmp);
                println!("measured payout.readers{readers}.{kind}.{name} {} {unit}", values[values.len() / 2]);
            }
        }
    }
}

#[test]
fn a_line_that_is_too_long_is_read_and_not_added() {
    // In JSON a byte has six at worst.
    assert_eq!(Numbers::LONGEST_LINE, (4 << 20) / 8);
    let folder = std::path::PathBuf::from(file("longest"));
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("notes").to_str().unwrap().to_string();
    let note = |bytes: usize| format!("a \"{}\"", "x".repeat(bytes - 4));
    std::fs::write(&path, note(1001) + "\n").unwrap();
    let open = || Store::<Notes>::with_keys(&path, folder.join("keys"));
    let mut store = open();
    let refused = |store: &mut Store<Notes>, bytes: usize| {
        let (before, now) = (std::fs::read(&path).unwrap(), store.read_versioned().unwrap().1);
        let (long, private) = (note(bytes), format!("b \"~secret\"\n{}", note(bytes)));
        for why in [
            store.add(&long).unwrap_err(),
            store.add(&private).unwrap_err(),
            store.add_if(&long, |_| Ok(())).unwrap_err(),
            store.add_at(&long, &now).unwrap_err(),
            store.add_parts_at_with(&[&note(9), &long], &now, |_| ()).unwrap_err(),
        ] {
            assert!(why.contains("line_too_long: at most 1000 bytes"), "{why}");
        }
        assert!(store.add(&note(bytes).replace('"', "")).unwrap_err().contains("no note"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!std::fs::read_to_string(format!("{path}.private")).unwrap_or_default().contains("secret"));
    };
    refused(&mut store, 1001);
    assert!(store.suppose("all", &note(1001)).is_err() && store.suppose("all", &note(1000)).is_ok());
    store.add(&note(1000)).unwrap();
    assert_eq!(open().read().unwrap().starts.len(), 2);

    // With keys the signature counts too.
    std::fs::write(&path, "").unwrap();
    let mut store = open();
    store.key("ann").unwrap();
    refused(&mut store, 1000 - 130 + 1);
    store.add(&note(1000 - 130)).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap().lines().last().unwrap().len(), 1000);
    assert_eq!(open().read().unwrap().starts.len(), 1);
    std::fs::remove_dir_all(folder).unwrap();
}
