use super::*;

#[cfg(test)]
#[test]
fn keys_are_in_the_order_of_their_texts() {
    let mut texts =
        ["", "a", "a\0", "b", "é", "0123456789abcdef", "0123456789abcdeg", "0123456789abcdef0", "0123456789abcde"];
    let mut map = Map::default();
    texts.iter().for_each(|text| map.insert((*text).into(), ()));
    texts.sort();
    for _ in ["new", "old"] {
        assert!(map.from("").map(|(key, ())| key).eq(texts));
        assert!(texts.iter().all(|text| map.has(text)) && !map.has("0123456789abcdef1"));
        map.parts();
    }
}

#[cfg(test)]
#[test]
fn cancelled_edits_only_need_a_marker_for_snapshot_keys() {
    let mut map = Map::<u64>::default();
    for n in 0..2000 {
        let id = format!("job{n}");
        map.update(id.as_str().into(), |v| assert!(v.take().is_none()));
        map.insert(id.as_str().into(), n);
        map.update(id.as_str().into(), |v| assert_eq!(v.take(), Some(n)));
        map.remove(&id);
    }
    assert!(map.new.is_empty());
    map.insert("old".into(), 12);
    map.parts();
    map.update("absent".into(), |v| assert!(v.is_none()));
    assert!(map.new.is_empty());
    for n in 0..2000 {
        let id = format!("new-{n:0500}");
        map.insert(id.as_str().into(), n);
        if n % 2 == 0 {
            map.remove(&id);
        } else {
            map.update(id.as_str().into(), |v| assert_eq!(v.take(), Some(n)));
        }
    }
    assert!(map.new.is_empty());
    assert_eq!(map.get("old"), Some(12));
    map.insert("old".into(), 13);
    map.update("old".into(), |v| assert_eq!(v.take(), Some(13)));
    assert!(map.is_empty());
    assert_eq!(map.get("old"), None);
    map.parts();
    assert!(map.is_empty());
}

#[cfg(test)]
#[test]
fn packed_keys_survive_reopen_and_new_edits() {
    let keys = ["z", "한글", "a\0", "ab", "", "a", "a", "한글", "abcdefghijklmnopqrstuvwxyz", "aa"];
    let mut map = Map::from_keys(keys.into_iter().map(Into::into));
    let mut expected = std::collections::BTreeSet::from(keys);
    let path = std::env::temp_dir().join(format!("packed-map-{}", std::process::id()));
    for from in ["", "a", "aa", "zz", "한글"] {
        assert!(map.from(from).map(|(key, ())| key).eq(expected.range(from..).copied()));
    }
    for remove in ["a", "한글", "new"] {
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(map.from("").map(|(key, ())| key).eq(expected.iter().copied()));
        map.insert("new".into(), ());
        expected.insert("new");
        map.remove(remove);
        expected.remove(remove);
        assert!(map.from("").map(|(key, ())| key).eq(expected.iter().copied()));
    }
}

#[cfg(test)]
#[test]
fn packed_values_keep_their_boundaries_across_edits() {
    let mut map = Map::<String>::default();
    let mut expected = BTreeMap::new();
    for round in 0..3 {
        for (i, len) in [0, 1, 127, 128, 4095, 4096, 16383, 16384].into_iter().enumerate() {
            let key = format!("long-shared-prefix-한글-{i}");
            if round == 1 && i % 2 == 0 {
                map.remove(&key);
                expected.remove(&key);
            } else if round == 0 || i % 3 == 0 {
                let value = "x".repeat(len + round);
                map.insert(key.as_str().into(), value.clone());
                expected.insert(key, value);
            }
        }
        map.parts();
        assert!(map.from("").eq(expected.iter().map(|(k, v)| (k.as_str(), v.clone()))));
        for (at, (key, value)) in expected.iter().enumerate() {
            assert_eq!(map.get(key), Some(value.clone()));
            assert_eq!(map.saved.value(at), postcard::to_stdvec(value).unwrap());
        }
    }
}

#[cfg(test)]
#[test]
fn capped_prefix_counts_match_the_live_keys_across_snapshots() {
    let mut map = Map::<u64>::default();
    let mut expected = BTreeMap::new();
    let verify = |map: &Map<u64>, expected: &BTreeMap<String, u64>| {
        for prefix in ["", "a", "a\0", "p", "proof ", "proof 01", "proof 127", "proof 128", "q", "한", "한글", "힣"]
        {
            let n = expected.keys().filter(|k| k.starts_with(prefix)).count();
            for cap in [0, 1, 2, 15, 16, 127, 128, 129, 255, 256, 257, usize::MAX] {
                assert_eq!(map.prefix_len(prefix, cap), n.min(cap), "{prefix:?} up to {cap}");
            }
        }
    };
    verify(&map, &expected);
    for key in
        (0..257).map(|i| format!("proof {i:03}")).chain(["a", "a\0", "한글", "한강", "proof", "q"].map(String::from))
    {
        map.insert(key.as_str().into(), 1);
        expected.insert(key, 1);
    }
    verify(&map, &expected);
    map.parts();
    verify(&map, &expected);
    for key in ["a", "missing", "proof 000", "proof 128", "proof 256", "한글"] {
        map.remove(key);
        expected.remove(key);
        verify(&map, &expected);
    }
    for key in ["proof 128", "proof 129", "proof 257", "한글"] {
        map.insert(key.into(), 2);
        expected.insert(key.into(), 2);
        verify(&map, &expected);
    }
    map.parts();
    verify(&map, &expected);
}

#[cfg(test)]
#[test]
fn formatted_sets_keep_byte_boundaries_when_the_estimate_is_wrong() {
    for expected in [0, 128, 129, 4096] {
        let mut keys = std::collections::BTreeSet::new();
        let mut map = Map::build_set(expected, |add| {
            for i in 0..300 {
                let prefix = if i < 128 { "긴이름".repeat(20) } else { String::new() };
                add(format_args!("{prefix} {i:03}한글"));
                keys.insert(format!("{prefix} {i:03}한글"));
                add(format_args!(""));
            }
        });
        keys.insert(String::new());
        map.remove("");
        keys.remove("");
        map.parts();
        assert!(map.from("").map(|(key, ())| key).eq(keys.iter()));
    }
    assert!(Map::build_set(usize::MAX, |_| {}).is_empty());
}

#[cfg(test)]
#[test]
fn packed_offsets_preserve_sentinel_keys_and_adjacent_values() {
    assert_eq!(size_of::<Entry>(), 8);
    let mut map = Map::<Vec<u8>>::default();
    let mut expected = BTreeMap::new();
    for (i, length) in [0, 1, Entry::LONG - 1, Entry::LONG, Entry::LONG + 1, 65536].into_iter().enumerate() {
        let key = "a".repeat(length);
        let value = vec![i as u8; i * 12345];
        map.insert(key.as_str().into(), value.clone());
        expected.insert(key, value);
    }
    let path = std::env::temp_dir().join(format!("packed-entry-{}", std::process::id()));
    for i in 0..2 {
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(map.from("").eq(expected.iter().map(|(k, v)| (k.as_str(), v.clone()))));
        for (k, v) in &expected {
            assert_eq!(map.get(k).as_ref(), Some(v));
        }
        if i == 0 {
            let removed = "a".repeat(Entry::LONG);
            map.remove(&removed);
            expected.remove(&removed);
            map.insert("가".into(), vec![1]);
            expected.insert("가".to_string(), vec![1]);
        }
    }
}

#[cfg(test)]
#[test]
fn packed_sets_sort_scrambled_duplicates_and_long_text_without_values() {
    let mut keys: Vec<String> = (0..6000).rev().map(|i| format!("가{} {i:04}", i % 9)).collect();
    keys.extend(["한".repeat(12000), "a".repeat(Entry::LONG), "가".into(), "".into(), "a\0".into(), "가".into()]);
    let mut map = Map::from_keys(keys.iter().map(|s| s.as_str().into()));
    keys.sort();
    keys.dedup();
    for pass in 0..2 {
        assert!(map.from("").map(|(k, ())| k).eq(keys.iter()));
        if pass == 0 {
            map.remove("");
            keys.remove(0);
            map.parts();
        }
    }
}

#[test]
fn shared_prefix_uses_live_endpoints_and_whole_characters() {
    let mut map = Map::default();
    assert_eq!(map.common_prefix(), "");
    map.insert("주문가".into(), 7);
    assert_eq!(map.common_prefix(), "주문가");
    map.insert("주문각".into(), 4);
    assert_eq!(map.common_prefix(), "주문");
    map.parts();
    assert_eq!(map.common_prefix(), "주문");
    map.insert("a".into(), 1);
    assert_eq!(map.common_prefix(), "");
    map.remove("a");
    map.remove("주문각");
    assert_eq!(map.common_prefix(), "주문가");
    map.remove("주문가");
    assert_eq!(map.common_prefix(), "");
}

#[test]
fn key_samples_skip_tombstones_and_include_unpacked_inserts() {
    let mut map = Map::default();
    assert!(map.sample_keys(1).is_empty());
    for key in ["a", "b", "c", "d", "e", "f", "가", "나"] {
        map.insert(key.into(), ());
    }
    for _ in 0..2 {
        assert!(map.sample_keys(0).is_empty());
        assert_eq!(map.sample_keys(4), ["a", "c", "e", "가"]);
        assert_eq!(map.sample_keys(1), ["a"]);
        map.parts();
    }
    map.remove("a");
    map.remove("나");
    map.insert("aa".into(), ());
    map.insert("e".into(), ());
    assert_eq!(map.sample_keys(usize::MAX), ["aa", "b", "c", "d", "e", "f", "가"]);
    for limit in 1..16 {
        let keys = map.sample_keys(limit);
        assert!(keys.len() <= limit && keys.windows(2).all(|win| win[0] < win[1]));
        assert!(keys.iter().all(|k| map.has(k)));
    }
}

#[cfg(test)]
#[test]
fn interleaved_sets_match_sorted_full_keys_across_prefix_and_length_boundaries() {
    let mut keys = Vec::new();
    for i in (0..2048).map(|i| (i * 997) % 2048) {
        for prefix in ["", "\0", "\0\0", "a", "a\0", "a ", "of ", "가", "각", "🧭", "🧮"] {
            keys.push(format!("{prefix}{i:04}"));
            keys.push(prefix.to_owned());
        }
    }
    for b in 0u8..=127 {
        for second in ['\0', ' ', '!', '~', '각'] {
            keys.push(format!("{}{second}", char::from(b)));
        }
    }
    for len in [254, 255, 256, 1024] {
        keys.push("x".repeat(len));
    }
    let mut map = Map::build_set(1, |add| {
        for k in &keys {
            add(format_args!("{k}"));
        }
    });
    let mut expected = keys.into_iter().collect::<std::collections::BTreeSet<_>>();
    let verify = |map: &Map<()>, want: &std::collections::BTreeSet<String>| {
        assert!(map.from("").map(|(k, ())| k).eq(want.iter()));
        for prefix in ["", "\0", "a", "a\0", "가", "🧮", "x"] {
            assert_eq!(map.prefix_len(prefix, usize::MAX), want.iter().filter(|key| key.starts_with(prefix)).count());
        }
    };
    verify(&map, &expected);
    for k in ["", "a\0", "각", "🧭0001"] {
        map.remove(k);
        expected.remove(k);
    }
    for k in ["a\0z", "new", "한글"] {
        map.insert(k.into(), ());
        expected.insert(k.to_owned());
    }
    verify(&map, &expected);
    map.parts();
    verify(&map, &expected);
}

#[test]
fn formatted_sets_release_overestimated_text_and_deduplicated_offsets() {
    for width in [8, 80] {
        let mut set = Map::build_set(16384, |add| {
            for i in 0..1024 {
                add(format_args!("{i:0width$}"));
                add(format_args!("{i:0width$}"));
            }
        });
        let entries: &dyn Part = match &set.saved.entries {
            Entries::Short(words) => words,
            other => other,
        };
        for part in [entries, &set.saved.bytes] {
            assert_eq!(part.pending_bytes() as u64, part.minimum_bytes());
        }
        assert_eq!(set.prefix_len("", usize::MAX), 1024);
        set.insert("z".into(), ());
        set.parts();
        assert!(set.has("z"));
    }
}
