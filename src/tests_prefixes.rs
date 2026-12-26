use super::*;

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
