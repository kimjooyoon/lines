use super::retention::*;
use super::*;

const KEPT_CHILD: &str = "LINES_KEPT_CHILD";

#[test]
fn kept_child() {
    let Ok(plan) = std::env::var(KEPT_CHILD) else { return };
    let plan = std::fs::read_to_string(plan).unwrap();
    let mut lines = plan.lines();
    let cache = std::path::PathBuf::from(lines.next().unwrap());
    let ledgers: Vec<&str> = lines.by_ref().take(6).collect();
    let start = Instant::now();
    for step in lines {
        let (at, held) = step.split_once(' ').unwrap();
        let at: usize = at.parse().unwrap();
        fn read<D: Document>(path: &str, cache: Option<&std::path::Path>) {
            let mut store = Store::<D>::with_keys(path, "nowhere".into());
            if let Some(cache) = cache {
                store = store.with_cache(cache.into());
            }
            std::hint::black_box(store.read().unwrap());
        }
        let cache = (held == "held").then_some(cache.as_path());
        if at.is_multiple_of(2) { read::<Numbers>(ledgers[at], cache) } else { read::<Pays<false>>(ledgers[at], cache) }
    }
    eprintln!("replay_ms {}\npeak {}", start.elapsed().as_millis(), peak());
}

fn kept_for_real(files: &[(u64, u64)], limit: u64, texts: &[String]) {
    let (cache, plan) = (std::path::PathBuf::from(file("kept-cache")), file("kept-plan"));
    let ledgers: Vec<String> = (0..texts.len()).map(|at| file(&format!("kept-{at}"))).collect();
    for (at, (path, text)) in ledgers.iter().zip(texts).enumerate() {
        std::fs::write(path, text).unwrap();
        let cache = cache.clone();
        if at.is_multiple_of(2) {
            Store::<Numbers>::with_keys(path, "nowhere".into()).with_cache(cache).read().unwrap();
        } else {
            Store::<Pays<false>>::with_keys(path, "nowhere".into()).with_cache(cache).read().unwrap();
        }
    }
    let order: Vec<usize> = traces(files)
        .into_iter()
        .filter(|(name, _)| ["skewed", "hot_and_sweep", "shift"].contains(name))
        .flat_map(|(_, order)| order)
        .collect();
    for (name, keep) in KEEPS {
        let took = kept_under(files, &order, limit, keep, true).0;
        let steps: String = order
            .iter()
            .zip(took)
            .map(|(at, took)| format!("{} {}\n", at * 5 % 6, if took == 0 { "held" } else { "gone" }))
            .collect();
        std::fs::write(&plan, format!("{}\n{}\n{steps}", cache.display(), ledgers.join("\n"))).unwrap();
        let mut said: [Vec<u64>; 2] = Default::default();
        for _ in 0..3 {
            let done = Command::new(std::env::current_exe().unwrap())
                .args([&*test_name(module_path!(), "kept_child"), "--exact", "--nocapture", "--test-threads=1"])
                .env(KEPT_CHILD, &plan)
                .output()
                .unwrap();
            assert!(done.status.success(), "{done:?}");
            let errors = String::from_utf8(done.stderr).unwrap();
            for (at, word) in ["replay_ms ", "peak "].into_iter().enumerate() {
                said[at].push(errors.lines().find_map(|line| line.strip_prefix(word)).unwrap().parse().unwrap());
            }
        }
        said.iter_mut().for_each(|said| said.sort());
        println!("measured snapshots.real.{name}.total_ms {} ms", said[0][0]);
        println!("measured snapshots.real.{name}.rss_bytes {} bytes", said[1][1]);
    }
    for path in ledgers.iter().chain([&plan]) {
        std::fs::remove_file(path).unwrap();
    }
    std::fs::remove_dir_all(cache).unwrap();
}

fn recording_cost() {
    use std::os::unix::fs::FileExt;
    let folder = std::path::PathBuf::from(file("record-folder"));
    std::fs::create_dir_all(&folder).unwrap();
    let paths: Vec<_> = (0..64).map(|at| folder.join(format!("{at}.lines"))).collect();
    paths.iter().for_each(|path| std::fs::write(path, [1; 8]).unwrap());
    let written = std::fs::OpenOptions::new().write(true).open(&paths[0]).unwrap();
    let mut best = [u128::MAX; 3];
    for _ in 0..500 {
        let start = Instant::now();
        written.write_all_at(&[2; 8], 8).unwrap();
        best[0] = best[0].min(start.elapsed().as_nanos());
        let start = Instant::now();
        snapshot::tidy(&folder, 1 << 28).unwrap();
        best[1] = best[1].min(start.elapsed().as_nanos());
        let start = Instant::now();
        for path in &paths {
            let mut cost = [0; 8];
            std::fs::File::open(path).unwrap().read_exact_at(&mut cost, 0).unwrap();
            std::hint::black_box(cost);
        }
        best[2] = best[2].min(start.elapsed().as_nanos());
    }
    println!("measured snapshots.record.write_ns {} ns", best[0]);
    println!("measured snapshots.record.tidy_of_64.now_ns {} ns", best[1]);
    println!("measured snapshots.record.tidy_of_64.costs_read_ns {} ns", best[2]);
    std::fs::remove_dir_all(folder).unwrap();
}

fn derived<D: Document>(text: &str) -> (u64, u64) {
    let (path, cache) = (file("derived"), std::path::PathBuf::from(file("derived-folder")));
    std::fs::write(&path, text).unwrap();
    let cost = (0..9)
        .map(|_| {
            let mut store = Store::<D>::with_keys(&path, "nowhere".into());
            let start = Instant::now();
            store.read().unwrap();
            start.elapsed().as_micros() as u64
        })
        .min()
        .unwrap();
    Store::<D>::with_keys(&path, "nowhere".into()).with_cache(cache.clone()).ready(["state"]).unwrap();
    let all = std::fs::read_dir(&cache).unwrap().map(|entry| entry.unwrap().path());
    let saved = all.filter(|path| path.extension().is_some_and(|end| end == "lines")).collect::<Vec<_>>();
    let [saved] = &saved[..] else { panic!("{saved:?}") };
    let bytes = std::os::unix::fs::MetadataExt::blocks(&saved.metadata().unwrap()) * 512;
    std::fs::remove_dir_all(cache).unwrap();
    std::fs::remove_file(path).unwrap();
    (cost.max(1), bytes)
}

#[test]
#[ignore = "a measurement"]
fn replacement_cost() {
    let (mut files, mut texts) = (Vec::new(), Vec::new());
    for lines in [10_000, 40_000, 160_000] {
        let numbers: String = (1..=lines).map(|n| format!("{n}\n")).collect();
        let pays: String = (0..lines).map(|i| format!("pay id{i} ann 5\n")).collect();
        for (kind, (cost, bytes)) in
            [("numbers", derived::<Numbers>(&numbers)), ("pays", derived::<Pays<false>>(&pays))]
        {
            println!("raw snapshots.{kind}.{lines} replay_us {cost} disk_bytes {bytes}");
            files.push((cost, bytes));
        }
        texts.extend([numbers, pays]);
    }
    let files: Vec<(u64, u64)> = (0..24).map(|i| files[i * 5 % 6]).collect();
    let limit = files.iter().map(|file| file.1).sum::<u64>() / 3;
    for (name, keep) in KEEPS {
        let (mut all, mut peak) = (Vec::new(), 0);
        for (trace, order) in traces(&files) {
            for (seen, touch) in [("atime", true), ("noatime", false)] {
                let (mut took, most) = kept_under(&files, &order, limit, keep, touch);
                println!("measured snapshots.{trace}.{seen}.{name}.sum_us {} us", took.iter().sum::<u64>());
                all.extend_from_slice(&took);
                took.sort();
                println!("measured snapshots.{trace}.{seen}.{name}.p95_us {} us", took[took.len() * 95 / 100]);
                peak = peak.max(most);
            }
        }
        println!("measured snapshots.all.{name}.sum_us {} us", all.iter().sum::<u64>());
        all.sort();
        println!("measured snapshots.all.{name}.p95_us {} us", all[all.len() * 95 / 100]);
        println!("measured snapshots.all.{name}.disk_bytes {peak} bytes");
    }
    let mut least = 0;
    for (trace, order) in traces(&files) {
        let sum = least_replay(&files, &order, limit);
        println!("measured snapshots.{trace}.optimal.sum_us {sum} us");
        least += 2 * sum;
    }
    println!("measured snapshots.all.optimal.sum_us {least} us");
    let dear = [files[files.iter().enumerate().max_by_key(|(_, file)| file.0).unwrap().0]; 64];
    let abandoned: Vec<(u64, u64)> = dear.into_iter().chain([files[0]; 3]).collect();
    let order: Vec<usize> = (0..64).chain((0..90).map(|i| 64 + i % 3)).collect();
    for (name, keep) in KEEPS {
        for (seen, touch) in [("atime", true), ("noatime", false)] {
            let mut took = kept_under(&abandoned, &order, 1 << 30, keep, touch).0;
            println!("measured snapshots.abandoned.{seen}.{name}.sum_us {} us", took.iter().sum::<u64>());
            took.sort();
            println!("measured snapshots.abandoned.{seen}.{name}.p95_us {} us", took[took.len() * 95 / 100]);
        }
    }
    println!("measured snapshots.abandoned.optimal.sum_us {} us", least_replay(&abandoned, &order, 1 << 30));
    kept_for_real(&files, limit, &texts);
    recording_cost();
}

#[test]
#[ignore = "a measurement"]
fn tidy_of_a_full_folder_cost() {
    let cache = std::path::PathBuf::from(file("full-folder"));
    let path = file("full-folder-ledger");
    std::fs::write(&path, "1\n").unwrap();
    let held = snapshot::alone(&cache, &path).unwrap();
    drop(snapshot::verify_prefix(&cache, &path).unwrap());
    let written = |name: String, seconds: u64| {
        let file = std::fs::File::create(cache.join(name)).unwrap();
        std::io::Write::write_all(&mut &file, b"told").unwrap();
        file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(seconds)).unwrap();
    };
    (0..5200).for_each(|at| written(format!("{at}.note"), 10_000 - at));
    (0..70).for_each(|at| written(format!("{at}.lines"), 100 - at));
    let files = || std::fs::read_dir(&cache).unwrap().map(|entry| entry.unwrap().path()).collect::<Vec<_>>();
    // A lock keeps the time it was made: opening it again writes nothing.
    for lock in files().iter().filter(|path| path.extension().is_some_and(|end| end == "lock")) {
        std::fs::File::open(lock).unwrap().set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
    }
    let before = files();
    let start = Instant::now();
    snapshot::tidy(&cache, 1 << 28).unwrap();
    let took = start.elapsed().as_micros();
    let after = files();
    let locks = |all: &[std::path::PathBuf]| {
        all.iter().filter(|path| path.extension().is_some_and(|end| end == "lock")).count()
    };
    let bytes: u64 = after.iter().map(|path| std::fs::metadata(path).unwrap().len()).sum();
    println!("measured tidy.full.visited {} files", before.len());
    println!("measured tidy.full.removed {} files", before.len() - after.len());
    println!("measured tidy.full.locks_removed {} files", locks(&before) - locks(&after));
    println!("measured tidy.full.left_bytes {bytes} bytes");
    println!("measured tidy.full.us {took} us");
    drop(held);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir_all(cache).unwrap();
}
