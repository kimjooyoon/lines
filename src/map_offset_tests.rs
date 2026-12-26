use super::*;

#[cfg(test)]
#[test]
fn short_offsets_reopen_merge_and_widen_without_losing_a_key() {
    let edge = Entry(Entry::SHORT_OFFSET | (63 << 48));
    assert_eq!(Entry::expand(edge.short()).0, edge.0);
    assert!(!Entry(1 << 26).fits());
    assert!(!Entry(64 << 48).fits());
    assert!(!Entry(1 << 56).fits());
    let path = std::env::temp_dir().join(format!("lines-small-{}", std::process::id()));
    let mut set = Map::from_keys((0..4096).map(|i| format!("p{i:05}").into()));
    let mut expected = (0..4096).map(|i| format!("p{i:05}")).collect::<std::collections::BTreeSet<_>>();
    for round in 0..6 {
        let parts = set.parts();
        let n = expected.len() as u64;
        assert_eq!(parts[1].minimum_bytes(), if round == 4 { 4 * n + 21 } else { 4 * n + 1 });
        crate::array::save(&mut set.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        set = Map::default();
        crate::array::open(&mut set.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(set.from("").map(|(key, ())| key).eq(expected.iter()));
        assert_eq!(set.prefix_len("p", usize::MAX), expected.iter().filter(|k| k.starts_with('p')).count());
        let key = match round {
            0 => "x".repeat(63),
            1 => "p00001a".into(),
            2 => {
                set.remove("p00100");
                expected.remove("p00100");
                "y".into()
            }
            3 => "z".repeat(64),
            4 => {
                set.retain_keys(|k| k.len() < 64);
                expected.retain(|k| k.len() < 64);
                "b".into()
            }
            _ => break,
        };
        set.insert(key.as_str().into(), ());
        expected.insert(key);
    }
}

#[cfg(test)]
#[test]
fn only_the_keys_that_do_not_fit_a_word_take_more() {
    let path = std::env::temp_dir().join(format!("sparse-{}", std::process::id()));
    let reopen = |map: &mut Map<()>| {
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        *map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
    };
    let bytes = |map: &mut Map<()>| map.parts()[1].minimum_bytes();
    for (rows, long, size) in [
        (1022, 64, 8 * 1023),
        (1023, 62, 4 * 1024 + 1),
        (1023, 63, 4 * 1024 + 1),
        (1023, 64, 4 * 1024 + 13),
        (1023, 254, 4 * 1024 + 13),
        (1023, 255, 4 * 1024 + 13),
        (4095, 300, 4 * 4096 + 13),
    ] {
        for odd in ["\0", "k00030", "m", "힣"] {
            let odd = odd.repeat(long / odd.len()) + &"~".repeat(long % odd.len());
            let mut expected: std::collections::BTreeSet<String> = (0..rows).map(|i| format!("k{i:06}")).collect();
            expected.insert(odd.clone());
            let mut map = Map::from_keys(expected.iter().map(|key| key.as_str().into()));
            assert_eq!(bytes(&mut map), size, "{rows} {long}");
            reopen(&mut map);
            assert!(map.from("").map(|(key, ())| key).eq(expected.iter()) && map.has(&odd));
            map.remove(&odd);
            map.retain_keys(|_| true);
            assert_eq!(bytes(&mut map), if rows < 1024 { 8 * rows as u64 } else { 4 * rows as u64 + 1 });
        }
    }
}

#[cfg(test)]
#[test]
fn offsets_past_a_word_and_too_many_long_keys() {
    let short = |rows: &[u64]| {
        let rows: Vec<_> = rows.iter().map(|&offset| Entry(offset | 3 << 48)).collect();
        let entries = Entries::from(rows.clone());
        assert!(rows.iter().enumerate().all(|(at, row)| entries.get(at).0 == row.0));
        entries
    };
    let mut rows: Vec<u64> = (0..1024).collect();
    rows[0] = Entry::SHORT_OFFSET;
    assert!(matches!(short(&rows), Entries::Short(_)));
    for at in [0, 512, 1023] {
        let mut rows = rows.clone();
        rows[at] = Entry::SHORT_OFFSET + 1;
        assert_eq!(short(&rows).minimum_bytes(), 4 * 1024 + 13);
    }
    rows.iter_mut().take(256).for_each(|row| *row |= 1 << 30);
    let mut entries = short(&rows);
    assert!(matches!(entries, Entries::Sparse(..)));
    entries.append_batch(vec![Entry(1 << 30)]);
    assert!(matches!(entries, Entries::Wide(_)) && entries.len() == 1025 && entries.get(1024).0 == 1 << 30);
}

#[cfg(test)]
#[test]
fn seeded_sets_of_mixed_key_lengths_agree_with_a_tree() {
    let [sparse] = crate::dice::rounds(48, |round, dice| {
        let path = std::env::temp_dir().join(format!("seeded-{}-{round}", std::process::id()));
        let rare = [2, 8, 64, 1024][round as usize % 4];
        let mut id = 0;
        let mut key = |dice: &mut crate::dice::Dice| {
            id += 1;
            let length = if dice.roll(rare) == 0 { [62, 63, 64, 254, 255, 300][dice.roll(6) as usize] } else { 8 };
            let start = format!("{}{id}", ["", "a", "가", "~"][dice.roll(4) as usize]);
            format!("{start:x<length$}")
        };
        let mut expected: std::collections::BTreeSet<String> = (0..1100 + dice.roll(600)).map(|_| key(dice)).collect();
        let mut map = Map::from_keys(expected.iter().map(|key| key.as_str().into()));
        let mut sparse = 0;
        for _ in 0..12 {
            for _ in 0..dice.roll(80) {
                let new = if dice.roll(2) == 0 { key(dice) } else { format!("\u{10ffff}{}", key(dice)) };
                map.insert(new.as_str().into(), ());
                expected.insert(new);
            }
            for _ in 0..[0, 3, 200][dice.roll(3) as usize] {
                if let Some(old) = expected.iter().nth(dice.roll(expected.len() as u64 + 1) as usize).cloned() {
                    map.remove(&old);
                    expected.remove(&old);
                }
            }
            map.parts();
            sparse += u64::from(matches!(map.saved.entries, Entries::Sparse(..)));
            if dice.roll(2) == 0 {
                crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
                map = Map::default();
                crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
                std::fs::remove_file(&path).unwrap();
            }
            assert!(map.from("").map(|(key, ())| key).eq(expected.iter()));
            assert!(expected.iter().all(|key| map.has(key)));
            assert_eq!(map.prefix_len("a", usize::MAX), expected.iter().filter(|k| k.starts_with('a')).count());
        }
        [sparse]
    });
    assert!(sparse > 100, "{sparse}");
}

#[cfg(test)]
#[test]
fn a_damaged_table_of_escapes_is_refused_when_opened() {
    let path = std::env::temp_dir().join(format!("damaged-{}", std::process::id()));
    let long = "k000500".to_string() + &"x".repeat(300);
    let mut map =
        Map::from_keys((0..2048).map(|i| format!("k{i:06}").into()).chain([long.into(), "~".repeat(70).into()]));
    crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
    let whole = std::fs::read(&path).unwrap();
    let place = |at: usize| u64::from_le_bytes(*whole[at..].first_chunk().unwrap()) as usize;
    let (text, start, end) = (place(0), place(16), place(24));
    let words = (end - start - 5 - 16) / 4;
    let escaped: Vec<usize> = (0..words)
        .map(|i| start + 4 * i)
        .filter(|&at| u32::from_le_bytes(*whole[at..].first_chunk().unwrap()) >= ESCAPE)
        .collect();
    let [first, second] = escaped[..] else { panic!("{escaped:?}") };
    let (entries, count) = (start + 4 * words, end - 5);
    let prefix = text + (place(entries) & Entry::OFFSET as usize);
    let open = |damage: &[(usize, &[u8])]| {
        let mut bytes = whole.clone();
        for (at, new) in damage {
            bytes[*at..*at + new.len()].copy_from_slice(new);
        }
        std::fs::write(&path, bytes).unwrap();
        let mut map = Map::<()>::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).map(|_| ()).map_err(|e| e.kind())
    };
    assert_eq!(open(&[]), Ok(()));
    let word = |at: u32| (ESCAPE + at).to_le_bytes();
    let damages: [&[(usize, &[u8])]; 13] = [
        &[(end - 1, &[6])],
        &[(count, &0u32.to_le_bytes())],
        &[(count, &1u32.to_le_bytes())],
        &[(count, &3u32.to_le_bytes())],
        &[(count, &u32::MAX.to_le_bytes())],
        &[(first, &word(2))],
        &[(second, &word(0))],
        &[(second, &u32::MAX.to_le_bytes())],
        &[(first, &0u32.to_le_bytes())],
        &[(entries, &u32::MAX.to_le_bytes())],
        &[(entries + 4, &0x0000_ffffu32.to_le_bytes())],
        &[(entries + 12, &0xff00_0000u32.to_le_bytes())],
        &[(prefix, &u64::MAX.to_le_bytes())],
    ];
    for (at, damage) in damages.into_iter().enumerate() {
        assert_eq!(open(damage), Err(std::io::ErrorKind::InvalidData), "{at}");
    }
    std::fs::remove_file(path).unwrap();
}
