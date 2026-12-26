use super::*;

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
