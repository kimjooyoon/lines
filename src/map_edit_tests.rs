use super::*;

#[cfg(test)]
#[test]
fn sparse_edits_and_merge_agree_at_the_probe_and_result_limits() {
    let mut map = Map::from_keys((0..1024).map(|i| format!("proof {i:04}").into()));
    let verify = |map: &Map<()>| {
        let n = map.from("proof ").take_while(|(key, _)| key.starts_with("proof ")).count();
        for cap in [0, 1, 63, 64, 65, 128, 959, 960, 961, 1023, 1024, 1025, usize::MAX] {
            assert_eq!(map.prefix_len("proof ", cap), n.min(cap), "count {n} cap {cap}");
        }
    };
    for i in 0..65 {
        map.remove(&format!("proof {i:04}"));
        verify(&map);
    }
    map.parts();
    map.remove("proof missing");
    map.insert("proof 1000".into(), ());
    map.remove("proof 1001");
    map.insert("proof 1001".into(), ());
    map.insert("proof 9999".into(), ());
    map.insert("proof 9998".into(), ());
    map.remove("proof 9998");
    verify(&map);
    for i in 0..200 {
        map.insert(format!("other {i}").into(), ());
    }
    verify(&map);
    map.parts();
    verify(&map);
}

#[cfg(test)]
#[test]
fn ordered_batches_cross_the_mapping_then_merge_edits_and_deletions() {
    let mut map = Map::<String>::default();
    let path = std::env::temp_dir().join(format!("map-batches-{}", std::process::id()));
    let mut expected = BTreeMap::new();
    let long = "가".repeat(12000);
    for (batch, keys) in
        [vec!["", "a", "ab"], vec!["ac", "b", "z"], vec![long.as_str(), "한글"], vec!["ab", "한글", "힣"]]
            .into_iter()
            .enumerate()
    {
        for key in keys {
            let value = format!("{batch}-{key}");
            expected.insert(key, value.clone());
            map.insert(key.into(), value);
        }
        if batch == 1 {
            map.remove("zz");
        }
        if batch == 3 {
            map.remove("a");
            expected.remove("a");
        }
        map.parts();
        if batch == 0 || batch == 3 {
            crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
            map = Map::default();
            crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
            std::fs::remove_file(&path).unwrap();
        }
        assert!(map.from("").eq(expected.iter().map(|(&k, v)| (k, v.clone()))));
        for (&key, value) in &expected {
            assert_eq!(map.get(key).as_ref(), Some(value));
            assert!(map.has(key));
        }
        assert_eq!(map.prefix_len("a", 10), expected.keys().filter(|k| k.starts_with('a')).count());
    }
}

#[cfg(test)]
#[test]
fn interleaved_records_keep_their_values_until_edits_reclaim_them() {
    let mut map = Map::<Vec<u8>>::default();
    let mut expected = BTreeMap::new();
    let path = std::env::temp_dir().join(format!("interleaved-{}", std::process::id()));
    for batch in [2usize, 0, 1] {
        for i in 0..120 {
            let k = format!("{:04}-{}", i * 3 + batch, "x".repeat(249 + i % 3));
            let v = vec![batch as u8; 252 + i % 3];
            map.insert(k.as_str().into(), v.clone());
            expected.insert(k, v);
        }
        let prior = map.saved.bytes.slice(0..map.saved.bytes.len()).to_vec();
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(map.saved.bytes.slice(0..prior.len()), prior);
        assert!(map.from("").eq(expected.iter().map(|(k, v)| (k.as_str(), v.clone()))));
    }
    let initial = map.saved.bytes.len();
    let last = expected.last_key_value().unwrap().0.clone();
    map.insert(last.as_str().into(), vec![42]);
    expected.insert(last, vec![42]);
    map.parts();
    assert!(map.saved.bytes.len() < initial);
    map.remove(expected.first_key_value().unwrap().0);
    expected.pop_first();
    map.parts();
    assert!(map.from("").eq(expected.iter().map(|(k, v)| (k.as_str(), v.clone()))));
}

#[cfg(test)]
#[test]
fn mixed_width_keys_keep_prefix_order_through_repeated_merges() {
    let mut map = Map::default();
    let mut expected = BTreeMap::new();
    for batch in 0..5 {
        for prefix in ["", "a", "a\0", "가", "가나", "가😀", "é", "e\u{301}"] {
            for n in (batch..200).step_by(5) {
                let key = format!("{prefix}{n:03}");
                map.insert(key.as_str().into(), n);
                expected.insert(key, n);
            }
        }
        map.remove("가나000");
        expected.remove("가나000");
        for pass in 0..2 {
            if pass == 1 {
                map.parts();
            }
            for from in ["", "a\0", "가", "가나", "가😀", "한", "e"] {
                let want = expected.iter().filter(|(k, _)| k.as_str() >= from).map(|(k, v)| (k.as_str(), *v));
                assert!(map.from(from).eq(want));
                let count = expected.keys().filter(|k| k.starts_with(from)).count();
                for limit in [1, 100, usize::MAX] {
                    assert_eq!(map.prefix_len(from, limit), count.min(limit));
                }
            }
        }
    }
}

#[test]
fn keeping_keys_copies_whole_mapped_and_appended_records() {
    let long = "한".repeat(85);
    let mut map = Map::<String>::default();
    for key in ["", "a", "b", &long] {
        map.insert(key.into(), key.repeat(512));
    }
    let path = std::env::temp_dir().join(format!("retain-{}", std::process::id()));
    let reopen = |map: &mut Map<String>| {
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        *map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
    };
    reopen(&mut map);
    map.insert("aa".into(), "z".repeat(254));
    map.insert("힣".into(), "v".repeat(255));
    map.retain_keys(|key| key != b"a");
    reopen(&mut map);
    assert_eq!(map.get(&long), Some(long.repeat(512)));
    assert_eq!(map.get(""), Some(String::new()));
    assert_eq!(map.get("a"), None);
    assert_eq!(map.get("aa"), Some("z".repeat(254)));
    assert_eq!(map.get("힣"), Some("v".repeat(255)));
    map.remove("b");
    map.insert("aa".into(), "new".into());
    map.retain_keys(|key| key.starts_with(b"a"));
    assert_eq!(map.from("").collect::<Vec<_>>(), [("aa", "new".to_string())]);
    map.retain_keys(|_| false);
    assert!(map.is_empty() && map.saved.bytes.is_empty());
}

#[test]
fn sparse_runs_cross_mapped_and_appended_entries_before_compaction() {
    let mut map = Map::<Vec<u8>>::default();
    let mut expected = BTreeMap::new();
    let path = std::env::temp_dir().join(format!("map-runs-{}", std::process::id()));
    let reopen = |map: &mut Map<Vec<u8>>| {
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        *map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
    };
    let key = |i: usize| format!("{i:05}{}", "가".repeat(if i.is_multiple_of(31) { 84 } else { 0 }));
    for (round, range) in [(0, 0..4096), (1, 4096..8192), (2, 8192..8256)] {
        for i in range.step_by(2) {
            let value = vec![i as u8; if i % 11 == 0 { 255 } else { i % 23 }];
            map.insert(key(i).into(), value.clone());
            expected.insert(key(i), value);
        }
        if round == 0 {
            reopen(&mut map);
        } else {
            map.parts();
        }
    }
    for round in 0..8 {
        for i in [1, 3, 31, 63, 127, 1023, 2047, 8191, 8255] {
            let k = key(i + round);
            if round % 3 == 1 {
                map.remove(&k);
                expected.remove(&k);
            } else {
                let v = vec![round as u8; 254 + round];
                map.insert(k.as_str().into(), v.clone());
                expected.insert(k, v);
            }
        }
        map.remove("00001x");
        if round % 2 == 1 {
            reopen(&mut map);
        } else {
            map.parts();
        }
        assert!(map.from("").eq(expected.iter().map(|(k, v)| (k.as_str(), v.clone()))));
        for i in [0, 1, 63, 4095, 4096, 4097, 8192, 8256, 9999] {
            assert_eq!(map.get(&key(i)).as_ref(), expected.get(&key(i)));
        }
    }
}

#[test]
fn pending_edits_see_each_previous_value_once() {
    let mut map = Map::<u64>::default();
    map.insert("a".into(), 1);
    map.insert("c".into(), 3);
    map.parts();
    for (key, prior, next) in [
        ("a", Some(1), None),
        ("a", None, Some(4)),
        ("b", None, Some(5)),
        ("b", Some(5), None),
        ("a", Some(4), Some(6)),
    ] {
        let mut calls = 0;
        map.update(key.into(), |value| {
            calls += 1;
            assert_eq!(*value, prior);
            *value = next;
        });
        assert_eq!(calls, 1);
        assert_eq!(map.get(key), next);
    }
    assert_eq!(map.new.len(), 1);
    map.remove("a");
    map.remove("a");
    map.remove("c");
    map.update("c".into(), |value| assert_eq!(value.replace(7), None));
    for _ in 0..2 {
        assert_eq!(map.from("").collect::<Vec<_>>(), [("c", 7)]);
        map.parts();
    }
}

#[test]
fn borrowed_deletions_keep_only_snapshot_markers() {
    let id = "訂單".repeat(100);
    let mut map = Map::default();
    map.insert(id.as_str().into(), 1u64);
    map.parts();
    for n in 0..1024 {
        let other = format!("{id}{n}");
        map.remove(&other);
        map.insert(other.as_str().into(), n);
        map.remove(&other);
    }
    assert!(map.new.is_empty());
    map.remove(&id);
    map.remove(&id);
    assert_eq!(map.get(&id), None);
    map.insert(id.as_str().into(), 2);
    map.remove_owned(id.as_str().into());
    assert_eq!(map.get(&id), None);
    map.parts();
    assert!(map.is_empty());
}

#[test]
fn bulk_removals_release_capacity_and_merge_pending_replacements_once() {
    for explicit_filter in [false, true] {
        let mut map = Map::<String>::default();
        for i in 0..8192 {
            map.insert(format!("row{i:04}").into(), "x".repeat(256));
        }
        map.parts();
        for i in 0..8190 {
            map.remove(&format!("row{i:04}"));
        }
        map.insert("row0000".into(), "back".into());
        map.insert("row8190".into(), "변경".into());
        map.insert("row8192".into(), "new".into());
        if explicit_filter {
            let mut seen = Vec::new();
            map.retain_keys(|k| {
                seen.push(k.to_vec());
                k != b"row8192"
            });
            assert_eq!(seen, [b"row0000", b"row8190", b"row8191", b"row8192"]);
        }
        let used: usize = map.parts().iter().map(|p| p.pending_bytes()).sum();
        assert!(used < 512, "still holding {used} bytes");
        assert_eq!(map.get("row0000").as_deref(), Some("back"));
        assert_eq!(map.get("row8190").as_deref(), Some("변경"));
        assert_eq!(map.get("row8191"), Some("x".repeat(256)));
        assert_eq!(map.has("row8192"), !explicit_filter);
        assert_eq!(map.prefix_len("row", usize::MAX), if explicit_filter { 3 } else { 4 });
        map.retain_keys(|_| false);
        assert_eq!(map.parts().iter().map(|p| p.pending_bytes()).sum::<usize>(), 0);
    }
}

#[test]
fn retaining_keys_skips_removed_words_and_stops_at_partial_tails() {
    for n in [1, 63, 64, 65, 127, 128, 129, 319, 320, 321, 1025] {
        for step in [1, 2, 3, 64, 65] {
            let mut map = Map::<u64>::default();
            let ids: Vec<_> = (0..n).map(|i| format!("row{i:04}")).collect();
            for (i, k) in ids.iter().enumerate() {
                map.insert(k.as_str().into(), i as u64);
            }
            map.parts();
            let mut expected = Vec::new();
            for (i, k) in ids.iter().enumerate() {
                if i % step == 0 || (64..128).contains(&i) || i == n - 1 {
                    map.remove(k);
                } else {
                    expected.push((k.as_str(), i as u64));
                }
            }
            let mut seen = expected.iter();
            map.retain_keys(|k| {
                let (id, v) = seen.next().unwrap();
                assert_eq!(k, id.as_bytes());
                v % 5 != 0
            });
            assert!(seen.next().is_none());
            expected.retain(|(_, v)| v % 5 != 0);
            assert_eq!(map.from("").collect::<Vec<_>>(), expected);
        }
    }
}
