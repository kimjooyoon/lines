use super::*;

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
