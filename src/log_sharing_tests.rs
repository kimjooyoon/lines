use super::*;

#[test]
fn repeated_values_keep_keys_and_group_links_across_reopens() {
    let path = std::env::temp_dir().join(format!("repeated-values-{}", std::process::id()));
    let mut log = Log::<String>::default();
    let values = ["가".repeat(48), "가".repeat(47) + "나"];
    let key = |i| format!("작업.{i:04}");
    let reopen = |log: &mut Log<String>| {
        crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        *log = Log::default();
        crate::array::open(&mut log.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
    };
    for i in 0..4096 {
        let id = key(i);
        let at = log.bytes.len();
        let value = &values[i % 2];
        log.push(&id, [&id, &id, &id], value).unwrap();
        if i >= 2 {
            assert_eq!(log.bytes.len(), at + id.len());
            let start = |n: usize| log.value_start(n, log.location(n));
            assert_eq!(start(i), start(i % 2));
        }
        if matches!(i, 1 | 2 | 2048 | 4095) {
            reopen(&mut log);
        }
    }
    {
        let mut read = log.views::<&str>();
        assert_eq!(log.all().count(), 4096);
        for (i, (id, value)) in log.all().enumerate() {
            assert_eq!(id, key(i));
            assert_eq!(value, values[i % 2]);
            assert_eq!(read(&id), Some(value.as_str()));
            assert_eq!(log.entry_view::<&str>(i as u32), Some((id.as_str(), value.as_str())));
        }
    }
    for kind in 0..3 {
        let id = key(4095 - kind);
        let next = format!("more{kind}");
        let previous = log.commit_with_history(&next, [&id; 3], Log::prepare(&values[1 - kind % 2]).unwrap(), kind);
        assert_eq!(previous, Prior::One(values[1 - kind % 2].clone()));
        reopen(&mut log);
        for group in 0..3 {
            assert!(log.of(group, &id).map(|(k, _)| k).eq([next.as_str(), id.as_str()]));
        }
    }
    assert_eq!(log.next_number(), 4099);
    assert_eq!(log.get(&key(4094)), Some(values[0].clone()));
}

#[test]
fn periodic_receipts_relearn_after_reopen_and_never_alias_a_different_value() {
    let path = std::env::temp_dir().join(format!("receipt-period-{}", std::process::id()));
    let mut log = Log::<String>::default();
    let mut expected = Vec::new();
    for period in [3, 4, 5, 16, 32, 33, 64, 65, 257, 7, 3] {
        for i in 0..(4 * period + 128) {
            let id = format!("k{}", expected.len());
            let value = format!("{}.{:02}.{:02}", "가".repeat(40), period, i % period);
            let before = log.bytes.len();
            log.push(&id, ["p", "work", "m"], &value).unwrap();
            if i >= 4 * period + 64 {
                assert_eq!(log.bytes.len(), before + id.len());
            }
            expected.push((id, value));
        }
        crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        log = Log::default();
        crate::array::open(&mut log.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(log.all().eq(expected.iter().cloned()));
    }
    for (key, value) in expected {
        assert_eq!(log.get(&key), Some(value));
    }
}

#[test]
fn short_period_returns_after_unrelated_receipts() {
    let mut log = Log::<String>::default();
    for i in 0..4096 {
        let id = format!("k{i}");
        log.push(&id, ["p", "work", "m"], &format!("{i:040}")).unwrap();
    }
    for i in 0..128 {
        let id = format!("r{i}");
        let value = format!("r{:039}", i % 7);
        let before = log.bytes.len();
        log.push(&id, ["p", "work", "m"], &value).unwrap();
        if i >= 72 {
            assert_eq!(log.bytes.len(), before + id.len());
        }
        assert_eq!(log.get(&id), Some(value));
    }
}

#[test]
fn scattered_receipts_share_only_exact_bodies_even_with_stale_candidates() {
    let mut log = Log::<String>::default();
    let mut expected = Vec::new();
    let mut state = 7_u32;
    let mut shared = 0;
    for i in 0..4096 {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        let key = format!("r{i}");
        let value = format!("{}-{:03}", "영수증".repeat(8), state >> 25);
        if i == 64 {
            assert!(log.recent.is_none());
        }
        if i == 512 {
            log.recent.as_mut().unwrap().fill([(0, 65535), (1, 1), (2, 2), (3, 3)]);
        }
        let before = log.bytes.len();
        log.push(&key, ["p", "work", "m"], &value).unwrap();
        if log.bytes.len() == before + key.len() {
            shared += 1;
        }
        expected.push((key, value));
    }
    assert!(shared > 3500);
    assert!(log.all().eq(expected));
}

#[test]
fn equal_samples_never_merge_different_receipts_across_row_wrap() {
    let mut log = Log::<String>::default();
    let mut expected = Vec::new();
    for i in 0..65600 {
        let key = format!("id{i}");
        let value = if i < 65500 {
            String::from("short")
        } else {
            format!("{}{:02}{}", "a".repeat(16), (i * 7) % 13, "b".repeat(64))
        };
        log.push(&key, ["p", "work", "m"], &value).unwrap();
        expected.push((key, value));
    }
    assert!(log.all().eq(expected));
}

#[test]
fn receipt_candidates_compare_unsampled_bytes_and_size_boundaries() {
    for size in [INLINE - 1, INLINE, INLINE + 1, 127, 128, 130, 4095, 4096, 4097] {
        let mut log = Log::<String>::default();
        let mut expected = Vec::new();
        for i in 0..160 {
            let key = format!("r{i}");
            let mut body = vec![b'a'; size - if size < 129 { 1 } else { 2 }];
            if i % 2 == 0 {
                body[9] = b'b';
            }
            if i % 5 == 0 {
                *body.last_mut().unwrap() = b'c';
            }
            let value = String::from_utf8(body).unwrap();
            log.push(&key, ["p", "work", "m"], &value).unwrap();
            assert_eq!(log.location(i).thing as usize, size);
            expected.push((key, value));
        }
        assert!(log.all().eq(expected));
    }
}
