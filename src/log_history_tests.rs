use super::*;

#[cfg(test)]
#[test]
fn history_is_per_group_across_snapshot_reopens_and_prefixes() {
    let path = std::env::temp_dir().join(format!("prior-{}", std::process::id()));
    for kind in 0..3 {
        let mut log = Log::<u64>::default();
        for (i, prefix) in ["가", "가나", "", "가나", "가", "가나", ""].into_iter().enumerate() {
            let mut groups = ["other"; 3];
            groups[kind] = prefix;
            let key = format!("{prefix}.{i}");
            let previous = log.commit_with_history(&key, groups, Log::prepare(&(i as u64)).unwrap(), kind);
            let expected =
                [Prior::Empty, Prior::Empty, Prior::Empty, Prior::One(1), Prior::One(0), Prior::Many, Prior::One(2)];
            assert_eq!(previous, expected[i]);
            crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
            log = Log::default();
            crate::array::open(&mut log.parts(), std::fs::File::open(&path).unwrap()).unwrap();
            std::fs::remove_file(&path).unwrap();
            assert_eq!(log.get(&key), Some(i as u64));
            assert_eq!(log.next_number(), i as u32 + 1);
            assert_eq!(log.entry(i as u32), Some((key, i as u64)));
            assert_eq!(log.entry(log.next_number()), None);
            assert_eq!(log.entry(u32::MAX), None);
        }
        assert!(log.rows_of(kind, "가나").eq([5, 3, 1]));
        assert!(log.rows_of(kind, "absent").next().is_none());
        assert!(log.of(kind, "가나").map(|(_, n)| n).eq([5, 3, 1]));
        assert!(log.of(kind, "가").map(|(_, n)| n).eq([4, 0]));
        assert!(log.of(kind, "").map(|(_, n)| n).eq([6, 2]));
    }
}

#[cfg(test)]
#[test]
fn a_key_can_start_its_own_groups_or_join_an_older_one() {
    let mut log = Log::<u64>::default();
    let path = std::env::temp_dir().join(format!("implicit-{}", std::process::id()));
    let reopen = |log: &mut Log<u64>| {
        crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        *log = Log::default();
        crate::array::open(&mut log.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
    };
    log.push("root.a", ["root.a", "root", "root.a"], &1).unwrap();
    log.push("root", ["root", "root", "unrelated"], &2).unwrap();
    assert_eq!(log.groups[0].0.len(), 0);
    reopen(&mut log);
    assert!(log.of(0, "root").map(|(_, v)| v).eq([2]));
    assert!(log.of(1, "root").map(|(_, v)| v).eq([2, 1]));
    assert!(log.of(2, "root").next().is_none());
    assert_eq!(
        log.commit_with_history("root.b", ["root", "root", "root"], Log::prepare(&3).unwrap(), 0),
        Prior::One(2)
    );
    assert_eq!(
        log.commit_with_history("root.c", ["root", "root", "root.a"], Log::prepare(&4).unwrap(), 2),
        Prior::One(1)
    );
    reopen(&mut log);
    assert!(log.of(0, "root").map(|(_, v)| v).eq([4, 3, 2]));
    assert!(log.of(1, "root").map(|(_, v)| v).eq([4, 3, 2, 1]));
    assert!(log.of(2, "root").map(|(_, v)| v).eq([3]));
    assert!(log.of(2, "root.a").map(|(_, v)| v).eq([4, 1]));
    assert_eq!(log.get("root.a"), Some(1));
}

#[test]
fn borrowed_log_views_verify_adjacent_keys_across_reopen_and_append() {
    let path = std::env::temp_dir().join(format!("log-views-{}", std::process::id()));
    let mut log = Log::<(String, u64)>::default();
    let keys = ["a", "ab", "가", "가나", "z"];
    for (i, key) in keys.into_iter().enumerate() {
        if i == 3 {
            crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
            log = Log::default();
            crate::array::open(&mut log.parts(), std::fs::File::open(&path).unwrap()).unwrap();
            std::fs::remove_file(&path).unwrap();
        }
        log.push(key, ["", "", ""], &(key.repeat(80), i as u64)).unwrap();
    }
    let mut read = log.views::<(&str, u64)>();
    for key in ["a", "ab", "없는", "가", "가나", "z", "a", "가나", "가", "ab", "ab", "a", ""] {
        let owned = log.get(key);
        assert_eq!(read(key), owned.as_ref().map(|(v, n)| (v.as_str(), *n)));
    }
    for (i, key) in keys.into_iter().enumerate() {
        let (id, (text, n)) = log.entry_view::<(&str, u64)>(i as u32).unwrap();
        assert_eq!((id, n), (key, i as u64));
        assert_eq!(text, key.repeat(80));
    }
    assert!(log.entry_view::<(&str, u64)>(u32::MAX).is_none());
}

#[test]
fn group_history_crosses_the_small_scan_limit_on_mapped_and_new_rows() {
    let path = std::env::temp_dir().join(format!("log-groups-{}", std::process::id()));
    let mut log = Log::<u64>::default();
    let mut rows = std::collections::BTreeMap::<&str, Vec<u64>>::new();
    for (i, name) in
        ["own", "", "가", "가나", "ab", "own", "abc", "d", "e", "f", "g", "가", "own", ""].into_iter().enumerate()
    {
        let key = if i == 0 { "own".to_string() } else { format!("key{i}") };
        let group = rows.entry(name).or_default();
        let expected = match group.as_slice() {
            [] => Prior::Empty,
            [v] => Prior::One(*v),
            _ => Prior::Many,
        };
        let prepared = Log::prepare(&(i as u64)).unwrap();
        assert_eq!(log.commit_with_history(&key, [name; 3], prepared, i % 3), expected);
        group.push(i as u64);
        if matches!(i, 0 | 2 | 4 | 6 | 10) {
            crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
            log = Log::default();
            crate::array::open(&mut log.parts(), std::fs::File::open(&path).unwrap()).unwrap();
            std::fs::remove_file(&path).unwrap();
        }
        for kind in 0..3 {
            assert!(log.of(kind, "missing").next().is_none());
            for (&k, want) in &rows {
                assert!(log.of(kind, k).map(|(_, v)| v).eq(want.iter().rev().copied()));
            }
        }
    }
}

#[test]
fn reservation_limits_untrusted_hints_and_does_not_create_receipts() {
    let mut log = Log::<u64>::default();
    log.reserve_appends(usize::MAX, usize::MAX);
    assert_eq!(log.next_number(), 0);
    assert!(log.bytes.pending_bytes() <= (1 << 20) + 1024);
    assert!(log.entries.pending_bytes() <= 32768 * size_of::<Entry>());
    assert!(log.parts().iter().map(|part| part.pending_bytes()).sum::<usize>() < 3 << 20);
    log.push("한", ["한"; 3], &7).unwrap();
    assert_eq!(log.entry(0), Some(("한".into(), 7)));
    assert_eq!(log.entry(1), None);
}

#[test]
fn compact_locations_preserve_every_boundary_and_shared_flag() {
    assert_eq!((size_of::<Entry>(), size_of::<History>()), (4, 16));
    let mut wide = Array::default();
    for start in [0, Entry::START, Entry::START + 1, u64::MAX] {
        for key in [0, Entry::KEY, Entry::KEY + 1, u32::MAX] {
            for thing in [0, Entry::THING, Entry::THING + 1, u32::MAX] {
                for flags in [0, 7, 8, u32::MAX] {
                    let len = wide.len();
                    let entry = Entry::new(Location { start, key, thing }, flags, [0, 0], &mut wide);
                    let at = entry.location([0, 0], &wide);
                    assert_eq!((at.start, at.key, at.thing), (start, key, thing));
                    assert_eq!(entry.0 & Entry::SHARED != 0, flags > 7);
                    let large = start > Entry::START || key > Entry::KEY || thing > Entry::THING;
                    assert_eq!(wide.len(), len + usize::from(large));
                }
            }
        }
    }
}

#[test]
fn compact_and_wide_rows_share_history_after_snapshot_append() {
    let path = std::env::temp_dir().join(format!("log-wide-{}", std::process::id()));
    let mut log = Log::<String>::default();
    let mut rows = Vec::new();
    for batch in 0..3 {
        for i in 0..67 {
            let key = format!("{}.{batch}.{i}", "한".repeat(if i % 2 == 0 { 350 } else { 1 }));
            let value = "v".repeat(match i % 6 {
                0 | 1 => 4094,
                2 | 3 => 4093,
                _ => 125,
            });
            log.push(&key, ["g", &key, "z"], &value).unwrap();
            rows.push((key, value));
        }
        assert!(!log.wide.is_empty() && log.wide.len() < log.next_number() as usize);
        assert!(log.entries.iter().any(|e| e.0 & Entry::SHARED != 0 && e.0 & Entry::WIDE == Entry::WIDE));
        crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        log = Log::default();
        crate::array::open(&mut log.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(log.all().eq(rows.iter().cloned()));
        assert!(log.of(0, "g").eq(rows.iter().rev().cloned()));
        let mut read = log.views::<&str>();
        for (key, value) in &rows {
            assert_eq!(read(key), Some(value.as_str()));
            assert_eq!(log.of(1, key).next(), Some((key.clone(), value.clone())));
        }
    }
}

#[test]
fn compact_blocks_restart_after_large_offsets_and_bound_dense_storage() {
    let mut log = Log::<String>::default();
    for i in 0..1024 {
        let id = format!("id{i}");
        log.push(&id, ["a", "b", "c"], &id).unwrap();
    }
    assert_eq!(log.bases.len(), 32);
    assert!(log.wide.is_empty());
    assert_eq!(log.entries.len() * size_of::<Entry>() + log.bases.len() * size_of::<[u64; 2]>(), 4608);
    let large = "a".repeat(16384);
    log.push("large", ["a", "b", "c"], &large).unwrap();
    for i in 1..=Entry::BLOCK {
        let id = format!("other{i}");
        log.push(&id, ["a", "b", "c"], &id).unwrap();
        assert_eq!(log.get(&id), Some(id));
    }
    assert_eq!(log.wide.len(), Entry::BLOCK);
    assert_eq!(log.get("large"), Some(large));
    assert_eq!(log.get("id1023").as_deref(), Some("id1023"));
    let mut read = log.views::<&str>();
    for i in [31, 32, 5, 4, 31, 1023, 0] {
        let id = format!("id{i}");
        assert_eq!(read(&id), Some(id.as_str()));
        assert_eq!(read("missing"), None);
    }
}

#[test]
fn long_keys_and_large_unique_values_use_their_exact_storage_paths() {
    for (width, length, wide) in [
        (500, 8, false),
        (510, 8, false),
        (511, 8, true),
        (12, 126, false),
        (12, 127, false),
        (12, 253, false),
        (12, 254, true),
        (12, 4093, true),
    ] {
        let mut log = Log::<String>::default();
        for i in 0..96 {
            let key = format!("{i:0width$}");
            let value = format!("{i:0length$}");
            log.push(&key, ["p", "m", "s"], &value).unwrap();
            assert_eq!(log.entry(i), Some((key, value)));
        }
        assert_eq!(log.wide.len(), if wide { 96 } else { 0 });
        assert_eq!(
            log.entries.len() * size_of::<Entry>()
                + log.bases.len() * size_of::<[u64; 2]>()
                + log.wide.len() * size_of::<Location>(),
            if wide { 1968 } else { 432 }
        );
    }
}
