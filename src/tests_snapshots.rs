use super::*;

#[test]
fn a_snapshot_is_the_same_as_the_document() {
    let (file, cache) = (file("cache"), std::path::PathBuf::from(file("cache-folder")));
    let store = || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone());
    let numbers = |store: &mut Store<Numbers>| -> Result<Vec<u64>, String> {
        let numbers = store.read()?;
        assert_eq!(*numbers.settled, numbers.all.len());
        Ok((0..numbers.all.len()).map(|at| numbers.all[at]).collect())
    };
    let write = |numbers: &[u64]| {
        let text: String = numbers.iter().map(|number| format!("{number}\n")).collect();
        std::fs::write(&file, text).unwrap();
    };
    let mut kept = store();
    let mut wanted: Vec<u64> = Vec::new();
    for round in 0..30 {
        match round % 5 {
            0..3 => {
                let more: Vec<u64> = (1..=900 * (round % 7) + 1).map(|i| wanted.last().unwrap_or(&0) + i).collect();
                let lines: Vec<String> = more.iter().map(u64::to_string).collect();
                let count = if round % 2 == 0 { kept.add(&lines.join("\n")) } else { store().add(&lines.join("\n")) };
                assert_eq!(count.unwrap(), lines.len());
                wanted.extend(more);
            }
            3 => {
                wanted.truncate(wanted.len() / 2);
                write(&wanted);
            }
            _ => {
                wanted.iter_mut().for_each(|number| *number += 1);
                write(&wanted);
            }
        }
        assert!(numbers(&mut kept).unwrap() == wanted, "kept, round {round}");
        assert!(numbers(&mut store()).unwrap() == wanted, "opened, round {round}");
    }
    let is_snapshot = |path: &std::path::PathBuf| path.extension().is_some_and(|end| end == "lines");
    let saved = || {
        let files = std::fs::read_dir(&cache).unwrap().map(|entry| entry.unwrap().path());
        files.filter(is_snapshot).collect::<Vec<_>>()
    };
    assert!(saved().len() == 1, "{:?}", saved());
    let (path, bytes) = (saved().remove(0), std::fs::read(&saved()[0]).unwrap());
    for length in [0, 1, 7, 100, bytes.len() / 2, bytes.len() - 8, bytes.len() - 1] {
        std::fs::write(&path, &bytes[..length]).unwrap();
        assert!(numbers(&mut store()).unwrap() == wanted, "cut to {length}");
    }
    std::fs::write(&path, vec![255; bytes.len()]).unwrap();
    assert!(numbers(&mut store()).unwrap() == wanted);
    std::fs::write(&file, (0..5000).map(|i| format!("{}\n", i + 1)).collect::<String>() + "x\n").unwrap();
    assert!(store().read().is_err() && store().read().is_err());
    std::fs::remove_file(&file).unwrap();
    std::fs::remove_dir_all(&cache).unwrap();
}

#[test]
fn only_what_is_new_is_read() {
    let (file, cache) = (file("new"), std::path::PathBuf::from(file("new-folder")));
    let store = || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone());
    let taken = |work: &mut dyn FnMut()| {
        let before = TAKEN_IN.get();
        work();
        TAKEN_IN.get() - before
    };
    let write = |count: u64| std::fs::write(&file, (1..=count).map(|i| format!("{i}\n")).collect::<String>()).unwrap();
    let mut kept = store();
    let last = |wanted: u64, most: usize| {
        let lines = taken(&mut || assert_eq!(store().read().unwrap().last(), wanted));
        assert!(lines <= most, "another process, {wanted}: {lines}");
        lines
    };
    write(20_000);
    assert_eq!(last(20_000, 20_000), 20_000);
    last(20_000, 0);
    assert_eq!(taken(&mut || _ = store().add("20001\n20002").unwrap()), 2);
    last(20_002, 2);
    last(20_002, 2);
    let more = |from: u64, count: u64| (from..from + count).map(|i| format!("{i}\n")).collect::<String>();
    assert!(taken(&mut || _ = kept.add(&more(20_003, 9000)).unwrap()) <= 9002);
    last(29_002, 0);
    assert_eq!(taken(&mut || _ = kept.add("29003").unwrap()), 1);
    assert_eq!(taken(&mut || assert_eq!(kept.read().unwrap().last(), 29_003)), 0, "what it added itself");
    assert!(kept.add("5").is_err() && kept.add("29004\n5").is_err());
    assert_eq!(kept.read().unwrap().last(), 29_003);
    write(29_010);
    assert_eq!(taken(&mut || assert_eq!(kept.read().unwrap().last(), 29_010)), 7);
    assert!(taken(&mut || _ = store().add(&more(29_011, 9000)).unwrap()) <= 9008);
    kept.reopen();
    assert_eq!(taken(&mut || assert_eq!(kept.read().unwrap().last(), 38_010)), 0);
    write(29_010);
    std::fs::remove_dir_all(&cache).unwrap();
    std::fs::write(&cache, "no folder").unwrap();
    assert_eq!([last(29_010, 29_010), last(29_010, 29_010)], [29_010; 2]);
    store().remember("ann", "lost");
    assert_eq!(store().remembered("ann"), "");
    std::fs::remove_file(&cache).unwrap();
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn notes_are_kept_apart_and_leave_nothing_else() {
    use std::os::unix::fs::PermissionsExt;
    let (file, cache) = (file("notes"), std::path::PathBuf::from(file("notes-folder")));
    let store = || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone());
    std::fs::write(&file, "1\n").unwrap();
    store().remember("ann", "one");
    store().remember("bob", "two");
    store().remember("ann", "three");
    assert_eq!(["ann", "bob", "eve"].map(|who| store().remembered(who)), ["three", "two", ""]);
    let files: Vec<_> = std::fs::read_dir(&cache).unwrap().map(|entry| entry.unwrap().metadata().unwrap()).collect();
    assert_eq!(files.len(), 2);
    assert!(files.iter().all(|about| about.permissions().mode() & 0o77 == 0));
    assert_eq!(std::fs::metadata(&cache).unwrap().permissions().mode() & 0o77, 0);
    clean(&file, &cache);
}

#[test]
fn slow_work_is_saved() {
    let (file, cache) = (file("slow"), std::path::PathBuf::from(file("slow-folder")));
    let store = || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone());
    let is_saved = || all_files(&cache).len() > 1;
    for (start, added) in [("1\n", SLOW), ("777777\n", "777778")] {
        std::fs::write(&file, start).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        if start.len() > 2 {
            store().read().unwrap();
        } else {
            store().add(added).unwrap();
        }
        assert!(is_saved(), "{start:?} and {added}");
        assert_eq!(store().read().unwrap().all.len(), if start.len() > 2 { 1 } else { 2 });
        clean(&file, &cache);
    }
}

#[test]
fn nobody_vouches_for_a_changed_start() {
    let (file, cache) = (file("vouch"), std::path::PathBuf::from(file("vouch-folder")));
    let store = || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone());
    let first = |store: &mut Store<Numbers>| store.read().map(|d| (d.all[0], d.all.len())).unwrap();
    std::fs::write(&file, (0..3000).map(|i| format!("{}\n", i + 10)).collect::<String>()).unwrap();
    assert_eq!(first(&mut store()), (10, 3000));
    let mut kept = store();
    assert_eq!(first(&mut kept), (10, 3000));
    store().add("4000").unwrap();
    assert_eq!(first(&mut store()), (10, 3001));
    for (round, start) in ["07", "08", "09"].into_iter().enumerate() {
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, text.replacen(&text[..2], start, 1)).unwrap();
        if round == 1 {
            store().add(&format!("{}", 5000 + round)).unwrap();
        }
        let wanted = (start.parse().unwrap(), 3001 + usize::from(round > 0));
        assert_eq!((first(&mut store()), first(&mut kept)), (wanted, wanted));
        assert_eq!(first(&mut store()), wanted);
    }
    store().add("5500").unwrap();
    assert_eq!(first(&mut kept).1, 3003);
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text.replace("\n5500\n", "\n6001\n")).unwrap();
    let last = |store: &mut Store<Numbers>| store.read().map(|d| d.all[d.all.len() - 1]).unwrap();
    assert_eq!((last(&mut store()), last(&mut store()), last(&mut kept)), (6001, 6001, 6001));
    clean(&file, &cache);
}

#[derive(Default)]
struct Count<const EACH: u64, const CODE: usize> {
    text: Option<Text>,
    count: Whole<u64>,
}

impl<const EACH: u64, const CODE: usize> Document for Count<EACH, CODE> {
    const SOURCE: &'static str = ["", "one", "two"][CODE];

    fn new(text: Text) -> Self {
        Count { text: Some(text), count: Whole::default() }
    }

    fn text(&mut self) -> &mut Text {
        self.text.as_mut().unwrap()
    }

    fn check(&self, _: &str) -> Result<(), String> {
        Ok(())
    }

    fn add(&mut self, _: u64, _: &str) -> Result<(), String> {
        *self.count += EACH;
        Ok(())
    }

    fn parts(&mut self) -> Vec<&mut dyn Part> {
        vec![&mut self.count]
    }

    fn signer<'a>(&self, _: &'a str) -> Signer<'a> {
        Signer::Nobody
    }
}

#[test]
fn a_snapshot_is_only_for_the_code_that_made_it() {
    let (file, cache) = (file("code"), std::env::temp_dir().join(format!("lines-code-{}.cache", std::process::id())));
    std::fs::write(&file, "a\n".repeat(5000)).unwrap();
    fn count<const EACH: u64, const CODE: usize>(file: &str, cache: &std::path::Path) -> u64 {
        let mut store = Store::<Count<EACH, CODE>>::with_keys(file, "nowhere".into()).with_cache(cache.into());
        *store.read().unwrap().count
    }
    let saved =
        || std::fs::read_dir(&cache).unwrap().flatten().filter(|f| f.path().extension() == Some("lines".as_ref()));
    for (read, expected) in [
        (count::<1, 0> as fn(&str, &std::path::Path) -> u64, (5000, 1)),
        (count::<1, 1>, (5000, 2)),
        (count::<1, 2>, (5000, 3)),
        (count::<2, 1>, (10000, 4)),
        (count::<1, 1>, (5000, 4)),
    ] {
        assert_eq!((read(&file, &cache), saved().count()), expected);
    }
    let program = std::env::current_exe().unwrap();
    let has_program = |code: String| code.contains(program.to_str().unwrap());
    assert!(has_program(snapshot::code::<Count<1, 0>>().unwrap()));
    assert!(!has_program(snapshot::code::<Count<1, 1>>().unwrap()));
    std::fs::remove_dir_all(&cache).unwrap();
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn a_later_snapshot_is_a_copy_and_others_are_told() {
    let (file, cache) = (file("copied"), std::path::PathBuf::from(file("copied-folder")));
    let store = || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone());
    let numbers = |from: u64, to: u64| (from..to).map(|n| format!("{n}\n")).collect::<String>();
    let saved = || snapshot::open::<Numbers>(&cache, &file).unwrap();
    store().add(&numbers(1, 10000)).unwrap();
    let before = saved();
    let mut adds = store();
    adds.add(&numbers(10000, 19000)).unwrap();
    let after = saved();
    assert_eq!((before.read.lines, after.read.lines), (9999, 18999));
    let start = |state: &crate::store::State<Numbers>| state.saved.as_ref().unwrap().places.last().unwrap()[0];
    assert_eq!(start(&before), start(&after), "each part has the place that it had");
    let is_told = || {
        let stamp = store().stamp().unwrap();
        snapshot::is_vouched::<Numbers>(&cache, &file, stamp, &saved().read.start())
    };
    adds.add("19000").unwrap();
    assert!(!is_told());
    drop(adds);
    assert!(is_told());
    clean(&file, &cache);
}

#[test]
fn only_what_is_new_is_written() {
    let path = |n: usize| std::env::temp_dir().join(format!("lines-new-{}-{n}", std::process::id()));
    let (mut many, mut copies) = ([crate::Array::<u64>::default(), crate::Array::default()], 0);
    let mut wanted = [Vec::new(), Vec::new()];
    let mut saved: Option<crate::array::Saved> = None;
    let mut dice = crate::dice::Dice(7);
    for round in 0..60 {
        for (array, wanted) in many.iter_mut().zip(&mut wanted) {
            for _ in 0..dice.roll(900) * round.min(1) {
                array.push(round);
                wanted.push(round);
            }
            for _ in 0..dice.roll(4).min(wanted.len() as u64) {
                let at = dice.roll(wanted.len() as u64) as usize;
                (array[at], wanted[at]) = (round + 1000, round + 1000);
            }
        }
        let before = saved.is_some().then(|| std::fs::read(path(round as usize - 1)).unwrap());
        let here = path(round as usize);
        let [a, b] = &mut many;
        let mut save = |copied| {
            if let Some(bytes) = before.as_ref().filter(|_| copied) {
                std::fs::write(&here, bytes).unwrap();
            }
            let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(!copied).open(&here);
            let file = file.unwrap();
            crate::array::save(&mut [a, b], &file, saved.as_ref().filter(|_| copied)).map(|()| file)
        };
        let file = match saved.is_some().then(|| save(true)) {
            Some(Ok(file)) => {
                copies += 1;
                file
            }
            _ => save(false).unwrap(),
        };
        saved = Some(crate::array::open(&mut [a, b], file).unwrap());
        for (array, wanted) in many.iter().zip(&wanted) {
            assert!(array.len() == wanted.len() && (0..wanted.len()).all(|at| array[at] == wanted[at]), "{round}");
        }
        if let Some(before) = before {
            assert!(std::fs::read(path(round as usize - 1)).unwrap() == before);
        }
    }
    assert!((50..59).contains(&copies), "{copies}");
    (0..60).for_each(|n| std::fs::remove_file(path(n)).unwrap());
}

#[test]
fn a_snapshot_with_wrong_places_is_refused() {
    let path = std::env::temp_dir().join(format!("lines-wrong-places-{}", std::process::id()));
    let (mut a, mut b) = (crate::Array::<u64>::filled(1, 8), crate::Array::<u64>::filled(2, 8));
    crate::array::save(&mut [&mut a, &mut b], &std::fs::File::create(&path).unwrap(), None).unwrap();
    let right = std::fs::read(&path).unwrap();
    let mut open = |places: [u64; 4]| {
        let mut bytes = right.clone();
        bytes[..32].copy_from_slice(bytemuck::cast_slice(&places));
        std::fs::write(&path, bytes).unwrap();
        crate::array::open(&mut [&mut a, &mut b], std::fs::File::open(&path).unwrap()).map(|_| (a[7], b.len()))
    };
    let [k4, k8] = [4096, 8192];
    assert_eq!(open([k4, k4 + 64, k8, k8 + 64]).unwrap(), (1, 8));
    assert_eq!(open([k4, k4 + 64, k4, k8 + 64]).map_err(|_| ()), Err(()), "they overlap");
    for wrong in [
        [0, 64, k8, k8 + 64],
        [k4, k8 + 8, k8, k8 + 64],
        [k4, k4 + 64, k8 + 8, k8 + 64],
        [k4, k4 + 64, k8, k4],
        [k4, k4 + 64, k8, k8 + 72],
        [k4, k4 + 64, k8, k8 + 56],
        [k4, k4 + 60, k8, k8 + 64],
    ] {
        assert!(open(wrong).is_err(), "{wrong:?}");
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn one_reads_a_long_document_for_all() {
    let (file, cache) = (file("all"), std::path::PathBuf::from(file("all-folder")));
    std::fs::write(&file, (0..3000).map(|i| format!("{}\n", i + 10)).collect::<String>()).unwrap();
    let read = || {
        let mut store = Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone());
        let before = TAKEN_IN.get();
        assert_eq!(store.read().unwrap().all.len(), 3000);
        TAKEN_IN.get() - before
    };
    let work: Vec<_> = std::thread::scope(|scope| {
        let all: Vec<_> = (0..8).map(|_| scope.spawn(read)).collect();
        all.into_iter().map(|one| one.join().unwrap()).collect()
    });
    assert_eq!(work.iter().sum::<usize>() as u64, 3000, "{work:?}");
    clean(&file, &cache);
}
