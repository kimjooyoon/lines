use super::*;

#[test]
fn lines_are_whole_wherever_the_buffer_ends() {
    for length in [1, 100, 65_534, 65_535, 65_536, 65_537, 200_000] {
        let long = "가".repeat(length);
        let text = format!("{long}\r\n\nlast {long}\n");
        let (mut lines, mut at) = (Vec::new(), Vec::new());
        let reader = Text::Memory(format!("{text}begun"));
        let end = reader.lines(0..u64::MAX, |start, line| {
            lines.push(line.to_string());
            at.push(start);
        });
        assert_eq!(end.unwrap(), text.len() as u64);
        assert_eq!(lines, [long.clone(), String::new(), format!("last {long}")]);
        assert_eq!(reader.line(at[2]).unwrap(), lines[2]);
        assert_eq!(reader.line(at[2] + 5).unwrap(), long);
    }
}

#[test]
fn a_table_finds_what_was_put_in_and_nothing_else() {
    let mut table = Table::default();
    for number in 0..5000 {
        assert_eq!(table.find(&number.to_string(), |entry| entry == number), None);
        assert_eq!(table.push(&number.to_string()), number);
    }
    assert!((0..5000).all(|number| table.find(&number.to_string(), |entry| entry == number) == Some(number)));
}

#[test]
fn what_is_over_is_found_again() {
    let mut log = crate::Log::<(u32, String)>::default();
    let all: Vec<_> = (0..3000u32).map(|n| (format!("k{n}"), (n, format!("thing {n}")))).collect();
    let save = |log: &mut crate::Log<_>| {
        let path = std::env::temp_dir().join(format!("log-{}", std::process::id()));
        crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        let mut again = crate::Log::default();
        crate::array::open(&mut again.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        std::fs::remove_file(path).unwrap();
        again
    };
    for (key, thing) in &all {
        if thing.0 % 1000 == 500 {
            log = save(&mut log);
        }
        assert!(!log.has(key));
        let groups = [&*format!("g{}", thing.0 % 7), &*format!("g{}", thing.0 / 100), "all"];
        if thing.0 % 2 == 0 {
            let prepared = crate::Log::prepare(thing).unwrap();
            assert!(!log.has(key));
            log.commit(key, groups, prepared);
        } else {
            log.push(key, groups, thing).unwrap();
        }
    }
    assert!(all.iter().all(|(key, thing)| log.get(key).as_ref() == Some(thing)));
    assert!(log.get("k3000").is_none() && log.get("g1").is_none() && log.of(0, "g7").next().is_none());
    assert_eq!(log.all().collect::<Vec<_>>(), all);
    let of = |is_in: &dyn Fn(u32) -> bool| all.iter().rev().filter(|(_, t)| is_in(t.0)).cloned().collect::<Vec<_>>();
    assert_eq!(log.of(0, "g3").collect::<Vec<_>>(), of(&|n| n % 7 == 3));
    assert_eq!(log.of(1, "g3").collect::<Vec<_>>(), of(&|n| n / 100 == 3));
    assert_eq!(log.of(2, "all").collect::<Vec<_>>(), of(&|_| true));
}

#[test]
fn names_with_the_same_hash_are_kept_apart() {
    let mut log = crate::Log::<u32>::default();
    let name = |n: u32| format!("n{n}");
    for n in 0..200_000 {
        assert!(!log.has(&name(n)));
        log.push(&name(n), [&name(n), "", ""], &n).unwrap();
    }
    assert!((0..200_000).all(|n| log.get(&name(n)) == Some(n) && log.of(0, &name(n)).map(|(_, n)| n).eq([n])));
}

#[test]
fn a_map_on_disk_is_like_one_in_memory() {
    let path = std::env::temp_dir().join(format!("map-{}", std::process::id()));
    let (mut map, mut wanted) = (crate::Map::<u64>::default(), std::collections::BTreeMap::new());
    let mut dice = Dice(1);
    for step in 0..6000u64 {
        let key = format!("k{}", dice.roll(400));
        if dice.roll(3) == 0 {
            map.remove(&key);
            wanted.remove(&key);
        } else {
            if step % 2 == 0 {
                map.insert(key.as_str().into(), step);
            } else {
                map.update(key.as_str().into(), |there| {
                    assert_eq!(*there, wanted.get(&key).copied());
                    *there = Some(step);
                });
            }
            wanted.insert(key.clone(), step);
        }
        if step % 700 == 350 {
            crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
            map = crate::Map::default();
            crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
            std::fs::remove_file(&path).unwrap();
        }
        let from = format!("k{}", dice.roll(400));
        assert_eq!(map.get(&from), wanted.get(&from).copied());
        assert_eq!(map.has(&from), wanted.contains_key(&from));
        if step % 20 == 0 {
            let there: Vec<_> = map.from(&from).map(|(key, value)| (key.to_string(), value)).collect();
            assert_eq!(there, wanted.range(from..).map(|(k, v)| (k.clone(), *v)).collect::<Vec<_>>());
        }
    }
}

#[test]
fn random_access_keeps_statement_boundaries_for_short_and_long_reads() {
    let path = file("line-bounds");
    let signature = format!(" ~{}", "ab".repeat(64));
    for n in [
        0, 1, 125, 126, 254, 255, 256, 257, 510, 511, 512, 513, 8191, 8446, 8447, 8448, 8449, 8702, 8703, 8704, 8705,
        16639, 16640,
    ] {
        let body = format!("{}가😃", "x".repeat(n));
        let prefix = "before\n";
        let at = prefix.len() as u64;
        let more = format!("{body}{signature}\r\nkey {}\n{body}", "y".repeat(n));
        let full = format!("{prefix}{more}");
        std::fs::write(&path, &full).unwrap();
        let seam = prefix.len() + n;
        for text in [
            Text::File(std::fs::File::open(&path).unwrap()),
            Text::Memory(full.clone()),
            Text::Supposed(
                Box::new(Text::Memory(format!("{}discard", &full[..seam]))),
                seam as u64,
                full[seam..].into(),
            ),
        ] {
            assert_eq!(text.line(at).unwrap(), body);
            assert_eq!(text.line(at + (body.len() + signature.len() + 2) as u64).unwrap(), "");
            assert_eq!(text.line((full.len() - body.len()) as u64).unwrap(), body);
            assert_eq!(text.line(full.len() as u64).unwrap(), "");
            assert_eq!(text.line(at + n as u64 + 1).unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_snapshot_copy_must_have_room_before_the_next_array() -> std::io::Result<()> {
    use crate::array::{Array, open, save};
    use std::fs::File;
    let path = file("snapshot-room");
    let mut first = Array::<u64>::filled(1, 128);
    let mut last = Array::<u64>::default();
    save(&mut [&mut first, &mut last], &File::create(&path)?, None)?;
    let saved = open(&mut [&mut first, &mut last], File::open(&path)?)?;
    std::fs::remove_file(path)?;
    first.extend(&[0; 384]);
    last.extend(&[0; 1024]);
    assert!(saved.can_reuse(&[&mut first, &mut last]));
    assert!(!saved.can_reuse(&[&mut first]));
    first.push(0);
    assert!(!saved.can_reuse(&[&mut first, &mut last]));
    Ok(())
}

#[test]
fn table_regions_survive_growth_and_copied_snapshots() -> std::io::Result<()> {
    use std::fs::{File, OpenOptions};
    let path = |i| std::env::temp_dir().join(format!("table-regions-{}-{i}", std::process::id()));
    let mut table = Table::default();
    let mut saved: Option<crate::array::Saved> = None;
    let mut next = 0;
    let ends = [
        24576u32, 24577, 28672, 28673, 30720, 30721, 36864, 36865, 43008, 43009, 49152, 49153, 61440, 61441, 73728,
        73729, 86016, 86017, 98304, 98305,
    ];
    for (i, end) in ends.into_iter().enumerate() {
        for n in next..end {
            let key = format!("id-{n}");
            assert!(table.find(&key, |id| id == n).is_none());
            assert_eq!(table.push(&key), n);
        }
        let copy = saved.as_ref().filter(|old| old.can_reuse(&table.parts()));
        if copy.is_some() {
            std::fs::copy(path(i - 1), path(i))?;
        }
        let file = OpenOptions::new().read(true).write(true).create_new(copy.is_none()).open(path(i))?;
        crate::array::save(&mut table.parts(), &file, copy)?;
        table = Table::default();
        saved = Some(crate::array::open(&mut table.parts(), File::open(path(i))?)?);
        if i > 0 {
            std::fs::remove_file(path(i - 1))?;
        }
        for n in 0..end {
            assert_eq!(table.find(&format!("id-{n}"), |id| id == n), Some(n), "after {end} entries");
        }
        assert_eq!(table.find("id-0", |_| false), None);
        next = end;
    }
    std::fs::remove_file(path(ends.len() - 1))
}

#[test]
fn a_packed_array_can_double_before_the_next_part_must_move() -> std::io::Result<()> {
    use crate::array::{Array, open, save};
    let path = file("double-room");
    let mut first = Array::<u8>::filled(7, 8192);
    let mut second = Array::<u8>::filled(8, 2);
    save(&mut [&mut first, &mut second], &std::fs::File::create(&path)?, None)?;
    let saved = open(&mut [&mut first, &mut second], std::fs::File::open(&path)?)?;
    std::fs::remove_file(path)?;
    first.extend(&[9; 8192]);
    assert!(saved.can_reuse(&[&mut first, &mut second]));
    first.push(9);
    assert!(!saved.can_reuse(&[&mut first, &mut second]));
    assert_eq!(second[0], 8);
    Ok(())
}

#[test]
fn a_growing_index_moves_the_tail_without_changing_the_source() -> std::io::Result<()> {
    use crate::array::{Array, open, save};
    use std::fs::{self, File};

    let original = file("prefix-original");
    let draft = file("prefix-draft");
    let (mut history, mut index, mut tail) =
        (Array::<u8>::filled(1, 522240), Array::<u8>::filled(2, 1024), Array::<u8>::filled(3, 16384));
    save(&mut [&mut history, &mut index, &mut tail], &File::create(&original)?, None)?;
    let saved = open(&mut [&mut history, &mut index, &mut tail], File::open(&original)?)?;
    assert_eq!(saved.places[1][0], 1 << 20);
    let before = fs::read(&original)?;
    history[4097] = 4;
    history.push(5);
    index[0] = 6;
    index.extend(&[7; 3073]);
    tail[8192] = 8;
    tail.push(9);
    assert!(saved.can_reuse(&[&mut history, &mut index, &mut tail]));
    fs::copy(&original, &draft)?;
    let copy = File::options().read(true).write(true).open(&draft)?;
    save(&mut [&mut history, &mut index, &mut tail], &copy, Some(&saved))?;
    let updated = open(&mut [&mut history, &mut index, &mut tail], copy)?;
    assert_eq!(updated.places[1][0], saved.places[1][0]);
    assert!(updated.places[2][0] > saved.places[2][0]);
    assert_eq!((history[4097], history[522239], history[522240]), (4, 1, 5));
    assert_eq!((index[0], index[1023], index[4096]), (6, 2, 7));
    assert_eq!((tail[0], tail[8192], tail[16383], tail[16384]), (3, 8, 3, 9));
    assert_eq!(fs::read(&original)?, before);
    fs::remove_file(original)?;
    fs::remove_file(draft)
}
