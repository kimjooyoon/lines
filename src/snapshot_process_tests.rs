use super::retention::trim;
use super::*;

#[cfg(test)]
#[test]
fn writers_beside_tidy_lose_no_note() {
    use std::sync::atomic::AtomicBool;
    const CHILD: &str = "LINES_TEST_TIDY";
    if let Some(folder) = std::env::var_os(CHILD).map(PathBuf::from) {
        while folder.join("document").exists() {
            _ = tidy(&folder, BYTES);
        }
        return;
    }
    let mut failed = 0;
    for processes in [1, 2] {
        let folder = std::env::temp_dir().join(format!("beside-{processes}-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let document = folder.join("document");
        fs::write(&document, "").unwrap();
        let document = document.to_str().unwrap();
        let snapshot = |n: usize| fs::write(folder.join(format!("{}.lines", n % KEPT)), [1; 8]).unwrap();
        (0..KEPT).for_each(snapshot);
        let mut child = (processes == 2).then(|| {
            let mut test = std::process::Command::new(std::env::current_exe().unwrap());
            test.args(["--exact", &crate::tests::test_name(module_path!(), "writers_beside_tidy_lose_no_note")])
                .env(CHILD, &folder);
            test.stdout(std::process::Stdio::null()).spawn().unwrap()
        });
        let (done, lost) = (AtomicBool::new(false), AtomicUsize::new(0));
        let note = "told".repeat(1 << 14);
        std::thread::scope(|scope| {
            for _ in 0..if child.is_none() { 4 } else { 0 } {
                scope.spawn(|| {
                    while !done.load(Relaxed) {
                        _ = tidy(&folder, BYTES);
                    }
                });
            }
            let writers: Vec<_> = (0..8)
                .map(|writer| {
                    let (folder, lost, snapshot, note) = (&folder, &lost, &snapshot, &note);
                    scope.spawn(move || {
                        for round in 0..250 {
                            let name = format!("{writer}-{round}");
                            snapshot(round);
                            remember_many(folder, document, std::iter::once((name.as_str(), note)));
                            if note_reader(Some(folder.clone()), document)(&name) != *note {
                                lost.fetch_add(1, Relaxed);
                            }
                        }
                    })
                })
                .collect();
            let joined: Vec<_> = writers.into_iter().map(|writer| writer.join()).collect();
            done.store(true, Relaxed);
            joined.into_iter().for_each(|writer| writer.unwrap());
        });
        fs::remove_file(document).unwrap();
        if let Some(child) = &mut child {
            assert!(child.wait().unwrap().success());
        }
        fs::remove_dir_all(folder).unwrap();
        let lost = lost.into_inner();
        eprintln!("lost {lost} of 2000 notes with {processes} process(es)");
        failed += lost;
    }
    assert_eq!(failed, 0);
}

#[cfg(test)]
const ROLE: &str = "LINES_TEST_ROLE";

#[cfg(test)]
const FOLDER: &str = "LINES_TEST_FOLDER";

#[cfg(test)]
fn role(test: &str, role: &str, folder: &Path) -> std::process::Child {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", &crate::tests::test_name(module_path!(), test)]).env(ROLE, role).env(FOLDER, folder);
    command.stdout(std::process::Stdio::null()).spawn().unwrap()
}

#[cfg(test)]
#[test]
fn tidy_beside_other_processes_never_lets_two_hold_a_lock() {
    const TEST: &str = "tidy_beside_other_processes_never_lets_two_hold_a_lock";
    if let (Ok(part), Some(folder)) = (std::env::var(ROLE), std::env::var_os(FOLDER).map(PathBuf::from)) {
        let document = folder.join("document");
        if part == "tidy" {
            while document.exists() {
                _ = trim::<0>(&folder, 0);
            }
            return;
        }
        let document = document.to_str().unwrap();
        let mut together = 0;
        for _ in 0..1000 {
            let held = if part == "leader" {
                lead_refresh(&folder, document).unwrap()
            } else {
                Some(alone(&folder, document).unwrap())
            };
            if held.is_some() {
                let inside = folder.join("inside");
                if File::create_new(&inside).is_ok() {
                    std::thread::sleep(Duration::from_micros(100));
                    _ = fs::remove_file(inside);
                } else {
                    together += 1;
                }
            }
        }
        assert_eq!(together, 0, "times two processes held the lock at once");
        return;
    }
    let folder = std::env::temp_dir().join(format!("held-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let document = folder.join("document");
    fs::write(&document, "").unwrap();
    let path = document.to_str().unwrap();
    let held = [alone(&folder, path).unwrap(), verify_prefix(&folder, path).unwrap()];
    let locks = || {
        let all = fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().path());
        all.filter(|path| path.extension().is_some_and(|end| end == "lock")).count()
    };
    trim::<0>(&folder, 0).unwrap();
    assert_eq!(locks(), 2, "a held lock was removed");
    drop(held);
    // Another test's child has our open files until its program starts, and holds the locks that long.
    let gone = (0..1000).any(|_| {
        trim::<0>(&folder, 0).unwrap();
        std::thread::sleep(Duration::from_millis(1));
        locks() == 0
    });
    assert!(gone, "a lock nobody holds still takes room");
    let mut tidying = [role(TEST, "tidy", &folder), role(TEST, "tidy", &folder)];
    let holding = ["alone", "alone", "leader"].map(|part| role(TEST, part, &folder));
    let held: Vec<_> = holding.into_iter().map(|mut child| child.wait().unwrap().success()).collect();
    fs::remove_file(document).unwrap();
    assert!(tidying.iter_mut().all(|child| child.wait().unwrap().success()));
    fs::remove_dir_all(folder).unwrap();
    assert_eq!(held, [true; 3]);
}

#[cfg(test)]
#[test]
fn tidy_beside_a_writer_keeps_the_note_it_has_just_rewritten() {
    const TEST: &str = "tidy_beside_a_writer_keeps_the_note_it_has_just_rewritten";
    const OTHERS: usize = 256;
    if let (Ok(_), Some(folder)) = (std::env::var(ROLE), std::env::var_os(FOLDER).map(PathBuf::from)) {
        while folder.join("document").exists() {
            _ = trim::<OTHERS>(&folder, 0);
        }
        return;
    }
    let folder = std::env::temp_dir().join(format!("rewritten-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let document = folder.join("document");
    fs::write(&document, "").unwrap();
    let path = note_paths(document.to_str().unwrap()).unwrap()(&folder, "maker");
    let written = |path: &Path, seconds| {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
        _ = File::open(path).and_then(|file| file.set_modified(at));
    };
    let mut tidying = [role(TEST, "tidy", &folder), role(TEST, "tidy", &folder)];
    let mut lost = 0;
    for round in 0..1000 {
        // Enough newer notes that the old one has to go, and the new one has not.
        for other in (0..OTHERS).map(|other| folder.join(format!("{other}.note"))) {
            if !other.exists() {
                fs::write(&other, "other").unwrap();
                written(&other, 1000);
            }
        }
        remember_many(&folder, document.to_str().unwrap(), std::iter::once(("maker", "old")));
        written(&path, 0);
        std::thread::sleep(Duration::from_micros(round % 40 * 200));
        remember_many(&folder, document.to_str().unwrap(), std::iter::once(("maker", "new")));
        // A tidy that ranked the old note may only now get to removing it.
        std::thread::sleep(Duration::from_millis(8));
        lost += usize::from(fs::read_to_string(&path).unwrap_or_default() != "new");
    }
    fs::remove_file(document).unwrap();
    assert!(tidying.iter_mut().all(|child| child.wait().unwrap().success()));
    fs::remove_dir_all(folder).unwrap();
    assert_eq!(lost, 0, "of 1000 notes just written");
}
