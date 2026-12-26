use super::*;

#[test]
fn removed_words_clip_prefixes_and_never_revive_saved_values() {
    let mut map = Map::default();
    let mut expected = BTreeMap::new();
    for i in 0..260 {
        let group = match i {
            0..63 => 'a',
            63..129 => 'b',
            129..192 => 'c',
            _ => 'd',
        };
        let key = format!("{group}{i:03}");
        map.insert(key.as_str().into(), i);
        expected.insert(key, i);
    }
    map.parts();
    let keys: Vec<_> = expected.keys().cloned().collect();
    for i in [0, 62, 63, 64, 65, 126, 127, 128, 129, 190, 191, 192, 255, 259] {
        let k = &keys[i];
        if i % 2 == 0 {
            map.remove(k);
        } else {
            map.update(k.as_str().into(), |v| {
                assert_eq!(v.take(), Some(i));
            });
        }
        expected.remove(k);
        map.remove(k);
        assert!(!map.has(k));
    }
    assert!(map.new.is_empty());
    assert_eq!(map.saved.removed.len(), 5);
    for i in [63, 128, 191] {
        let k = &keys[i];
        map.update(k.as_str().into(), |v| assert_eq!(v.replace(i + 300), None));
        expected.insert(k.clone(), i + 300);
    }
    for _ in 0..2 {
        for prefix in ["", "a", "b", "b0", "b1", "c", "d", "d259", "e"] {
            let count = expected.keys().filter(|k| k.starts_with(prefix)).count();
            for limit in [0, 1, 2, 31, 62, 63, 64, 65, usize::MAX] {
                assert_eq!(map.prefix_len(prefix, limit), count.min(limit));
            }
        }
        assert!(map.from("").eq(expected.iter().map(|(k, v)| (k.as_str(), *v))));
        map.parts();
        assert!(map.saved.removed.is_empty());
    }
    for k in expected.keys() {
        map.remove(k);
    }
    assert!(map.is_empty());
    assert!(map.sample_keys(4).is_empty());
    assert_eq!(map.common_prefix(), "");
    map.parts();
    assert!(map.is_empty() && map.saved.bytes.is_empty());
}

#[test]
fn views_borrow_from_the_latest_live_value() {
    let mut map = Map::default();
    let read = |map: &Map<String>| map.view("id", String::as_str).unwrap().map(str::to_owned);
    assert_eq!(read(&map), None);
    map.insert("id".into(), "원본".repeat(64));
    assert_eq!(read(&map), map.get("id"));
    map.parts();
    let saved = map.view("id", String::as_str).unwrap().unwrap();
    assert!(map.saved.value(0).as_ptr_range().contains(&saved.as_ptr()));
    assert_eq!(read(&map), map.get("id"));
    assert!(map.view("id", |_| ()).is_err());
    map.insert("id".into(), "수정".repeat(64));
    assert_eq!(read(&map), map.get("id"));
    map.remove("id");
    assert_eq!(read(&map), None);
    map.parts();
    assert_eq!(read(&map), None);
}

#[test]
fn nearby_views_follow_live_keys_in_any_order() {
    let mut map = Map::default();
    for i in 0..260 {
        map.insert(format!("주문{i:03}").into(), format!("old-{i}"));
    }
    map.parts();
    for i in [0, 63, 64, 128, 258] {
        map.remove(&format!("주문{i:03}"));
    }
    for i in [1, 65, 128, 129, 260] {
        map.insert(format!("주문{i:03}").into(), format!("new-{i}"));
    }
    for _ in 0..2 {
        {
            let mut read = map.views(String::as_str);
            let held = read("주문002").unwrap().unwrap();
            for i in (0..262).chain((0..262).rev()).chain((0..524).map(|i| i * 79 % 262)) {
                let key = format!("주문{i:03}");
                assert_eq!(read(&key).unwrap(), map.get(&key).as_deref());
            }
            assert_eq!(held, "old-2");
        }
        let values = map.value_views(String::as_str).collect::<Result<Vec<_>, _>>().unwrap();
        assert!(values.len() <= map.scan_bound());
        assert!(map.entry_views(String::as_str).map(|(k, v)| (k, v.unwrap().to_owned())).eq(map.from("")));
        assert!(values.into_iter().eq(map.from("").map(|(_, v)| v)));
        assert!(map.value_views(|_| ()).any(|v| v.is_err()));
        map.parts();
    }
}

#[test]
fn retaining_runs_crosses_the_mapping_and_rebases_out_of_order_records() {
    for interleave in [false, true] {
        let path = std::env::temp_dir().join(format!("retain-runs-{}", std::process::id()));
        let mut map = Map::<String>::default();
        let mut expected = BTreeMap::new();
        for i in [0, 2, 4, 6] {
            let key = format!("k{i}");
            let value = key.repeat(128);
            map.insert(key.as_str().into(), value.clone());
            expected.insert(key, value);
        }
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(path).unwrap();
        for i in if interleave { [1, 3, 5] } else { [7, 8, 9] } {
            let key = format!("k{i}");
            let value = key.repeat(127);
            map.insert(key.as_str().into(), value.clone());
            expected.insert(key, value);
        }
        map.parts();
        map.retain_keys(|key| key != b"k2");
        expected.remove("k2");
        assert_eq!(
            map.from("").map(|(k, v)| (k.to_owned(), v)).collect::<Vec<_>>(),
            expected.into_iter().collect::<Vec<_>>()
        );
    }
}

#[test]
fn validation_reads_never_override_updates_removals_or_repacking() {
    let mut map = Map::default();
    for i in 0..130 {
        map.insert(format!("job{i:03}").into(), i);
    }
    map.parts();
    assert_eq!(map.get("job064"), Some(64));
    map.remove("job064");
    map.update("job064".into(), |v| assert!(v.is_none()));
    map.update("job064".into(), |v| *v = Some(164));
    map.update("job064".into(), |v| assert_eq!(v.take(), Some(164)));

    assert_eq!(map.get("job065"), Some(65));
    map.insert("job065".into(), 165);
    map.update("job065".into(), |v| assert_eq!(v.take(), Some(165)));
    assert_eq!(map.get("job065"), None);

    assert_eq!(map.get("job127"), Some(127));
    map.parts();
    map.update("job127".into(), |v| assert_eq!(v.take(), Some(127)));
    assert_eq!(map.get("job129"), Some(129));
    map.retain_keys(|id| id < b"job010".as_slice());
    map.update("job009".into(), |v| assert_eq!(v.take(), Some(9)));
    map.update("job129".into(), |v| assert!(v.is_none()));
    assert_eq!(map.prefix_len("", 130), 9);
}

#[test]
fn sparse_deletions_pack_mapped_and_interleaved_values_without_reviving_keys() {
    let mut map = Map::<String>::default();
    let path = std::env::temp_dir().join(format!("sparse-pack-{}", std::process::id()));
    let key = |i| format!("k{i:04}");
    for start in [0, 1] {
        for i in (start..2051).step_by(2) {
            map.insert(key(i).into(), key(i).repeat(1 + i % 65));
        }
        if start == 0 {
            crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
            map = Map::default();
            crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
            std::fs::remove_file(&path).unwrap();
        }
    }
    map.parts();
    let removed = [0, 63, 64, 65, 2049, 2050];
    for i in removed {
        map.remove(&key(i));
    }
    map.parts();
    for i in 0..2051 {
        assert_eq!(map.get(&key(i)), (!removed.contains(&i)).then(|| key(i).repeat(1 + i % 65)));
    }
}

#[test]
fn position_hints_survive_collisions_removals_and_repacking() {
    let mut map = Map::<usize>::default();
    let mut expected = BTreeMap::new();
    for prefix in ["", "a", "v", "가", "나"] {
        for i in 0..257 {
            let key = format!("{prefix}{i:03}");
            let value = expected.len();
            map.insert(key.as_str().into(), value);
            expected.insert(key, value);
        }
    }
    map.insert("".into(), 9000);
    expected.insert(String::new(), 9000);
    map.parts();
    let keys: Vec<_> = expected.keys().cloned().collect();
    for (round, step) in [1, 2, 127, 128, 257, 509].into_iter().enumerate() {
        for i in (0..keys.len()).step_by(step).rev() {
            let key = &keys[i];
            assert_eq!(map.get(key), expected.get(key).copied());
            if (i + round) % 5 == 0 {
                map.remove(key);
                map.remove(key);
                expected.remove(key);
            } else if (i + round) % 7 == 0 {
                map.insert(key.as_str().into(), i);
                expected.insert(key.clone(), i);
            }
        }
        map.parts();
        for key in &keys {
            assert_eq!(map.get(key), expected.get(key).copied());
        }
    }
}

#[test]
fn readers_can_share_position_hints_without_sharing_results() {
    let mut map = Map::<u32>::default();
    for i in 0..512 {
        map.insert(format!("key{i:03}").into(), i);
    }
    map.parts();
    map.remove("key127");
    map.insert("key128".into(), 700);
    std::thread::scope(|scope| {
        for step in [1, 3, 127, 511] {
            let shared = &map;
            scope.spawn(move || {
                for n in 0..2048 {
                    let i = n * step % 512;
                    let value = match i {
                        127 => None,
                        128 => Some(700),
                        _ => Some(i),
                    };
                    assert_eq!(shared.get(&format!("key{i:03}")), value);
                }
            });
        }
    });
}
