use super::*;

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

/// Runs `test` in a process of its own, whose writes to a file of 3000 lines fail but for the last
/// ones, up to the line `to`, and reads the file meanwhile.
fn fails_beside_a_reader(test: &str, to: u64) {
    let path = file(test);
    // Enough lines for a snapshot to read again from.
    std::fs::write(&path, numbered(3000)).unwrap();
    let mut writer = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &test_name(module_path!(), test)])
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
