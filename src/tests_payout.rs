use super::*;

fn marked<R>(work: impl FnOnce() -> R) -> (R, Marks) {
    MARKS.set(Some(Vec::new()));
    let made = work();
    (made, MARKS.take().unwrap())
}

fn between(marks: &Marks, from: &str, to: &str) -> f64 {
    let at = |name| marks.iter().find(|mark| mark.0 == name).unwrap().1;
    at(to).duration_since(at(from)).as_nanos() as f64 / 1000.0
}

struct Bank {
    text: Text,
    amounts: Array<u64>,
    total: Whole<u64>,
}

impl Document for Bank {
    fn new(text: Text) -> Self {
        Bank { text, amounts: Array::default(), total: Whole::default() }
    }

    fn text(&mut self) -> &mut Text {
        &mut self.text
    }

    fn check(&self, line: &str) -> Result<(), String> {
        let mut space = [""; 4];
        let words = events::words_in(&PAYS, line, &mut space)?;
        events::name(words[1], LONG_NAME)?;
        words[3].parse::<u64>().map(|_| ()).map_err(|_| "not an amount".into())
    }

    fn add(&mut self, _: u64, line: &str) -> Result<(), String> {
        self.check(line)?;
        let amount = line.rsplit(' ').next().unwrap().parse().unwrap();
        self.amounts.push(amount);
        *self.total += amount;
        Ok(())
    }

    fn parts(&mut self) -> Vec<&mut dyn Part> {
        vec![&mut self.amounts, &mut self.total]
    }

    fn signer<'a>(&self, line: &'a str) -> Signer<'a> {
        events::signer(&PAYS, line)
    }
}

const RECEIPTS: [&str; 3] = ["summary", "detail", "none"];

fn receipt(kind: &str, bank: &Bank, claims: usize) -> String {
    match kind {
        "summary" => format!("{} {}", bank.amounts.len(), *bank.total),
        "detail" => {
            (bank.amounts.len() - claims..bank.amounts.len()).map(|at| format!("{at} {}\n", bank.amounts[at])).collect()
        }
        _ => String::new(),
    }
}

fn claims(who: &str, count: usize) -> String {
    (0..count).map(|i| format!("pay {who}-{i} ann {}\n", 1 + i % 100)).collect()
}

struct Till {
    folder: std::path::PathBuf,
    path: String,
    start: Vec<u8>,
}

impl Till {
    fn new(name: &str) -> Self {
        let folder = std::path::PathBuf::from(file(&format!("till-{name}")));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("ledger").to_str().unwrap().to_string();
        std::fs::write(&path, "").unwrap();
        let mut till = Till { folder, path, start: Vec::new() };
        till.store().key("boss").unwrap();
        till.start = std::fs::read(&till.path).unwrap();
        till
    }

    fn store(&self) -> Store<Bank> {
        Store::with_keys(&self.path, self.folder.join("keys")).with_cache(self.folder.join("cache")).with_sync()
    }
}

#[test]
fn a_payout_is_marked_in_the_order_of_its_work_and_only_when_asked() {
    let till = Till::new("marks");
    let mut store = till.store();
    store.slow_refresh = Some(true);
    let revision = store.read_versioned().unwrap().1;
    let ((next, said), marks) =
        marked(|| store.add_at_with(&claims("a", 3), &revision, |bank| receipt("detail", bank, 3)).unwrap());
    let names: Vec<_> = marks.iter().map(|mark| mark.0).collect();
    assert_eq!(names, ["start", "locked", "refreshed", "applied", "projected", "written", "synced", "done"]);
    assert_eq!(said, "0 1\n1 2\n2 3\n");
    store.slow_refresh = Some(false);
    store.add_at_with(&claims("b", 1), &next, |_| ()).unwrap();
    assert!(MARKS.with_borrow(Option::is_none));
    let stale = store.add_at_with(&claims("c", 1), &revision, |_| ()).unwrap_err();
    assert!(stale.starts_with("ledger_changed"), "{stale}");
    let mut again = till.store();
    again.slow_refresh = Some(false);
    let bank = again.read().unwrap();
    assert_eq!(bank.amounts.iter().copied().collect::<Vec<_>>(), [1, 2, 3, 1]);
    assert_eq!(*bank.total, 7);
    std::fs::remove_dir_all(till.folder).unwrap();
}

const PHASES: [(&str, &str, &str); 7] = [
    ("lock", "start", "locked"),
    ("refresh", "locked", "refreshed"),
    ("verify", "refreshed", "applied"),
    ("receipt", "applied", "projected"),
    ("write", "projected", "written"),
    ("sync", "written", "synced"),
    ("publish", "synced", "done"),
];

const CONTENDED: &str = "LINES_PAYOUT_CHILD";
const WRITERS: usize = 2;
const BATCHES: usize = 16;
const BATCH: usize = 512;
const BEFORE: usize = 4096;

#[test]
fn payout_child() {
    let Ok(case) = std::env::var(CONTENDED) else { return };
    let words: Vec<&str> = case.split(' ').collect();
    let (readers, kind, folder) = (words[0].parse::<usize>().unwrap(), words[1], std::path::PathBuf::from(words[2]));
    let path = folder.join("ledger").to_str().unwrap().to_string();
    let till = Till { folder, path, start: Vec::new() };
    let writing = std::sync::atomic::AtomicUsize::new(WRITERS);
    let start = Instant::now();
    let (waits, holds, stale, reads) = thread::scope(|scope| {
        let writers: Vec<_> = (0..WRITERS)
            .map(|writer| {
                let (till, writing) = (&till, &writing);
                scope.spawn(move || {
                    let mut store = till.store();
                    let (mut waits, mut holds, mut stale) = (Vec::new(), Vec::new(), 0);
                    for batch in 0..BATCHES {
                        let claims = claims(&format!("w{writer}b{batch}"), BATCH);
                        loop {
                            let revision = store.read_versioned().unwrap().1;
                            let (added, marks) =
                                marked(|| store.add_at_with(&claims, &revision, |bank| receipt(kind, bank, BATCH)));
                            waits.push(between(&marks, "start", "locked"));
                            match added {
                                Ok(said) => {
                                    std::hint::black_box(said);
                                    holds.push(between(&marks, "locked", "done"));
                                    break;
                                }
                                Err(error) => {
                                    assert!(error.starts_with("ledger_changed"), "{error}");
                                    stale += 1;
                                }
                            }
                        }
                    }
                    writing.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    (waits, holds, stale)
                })
            })
            .collect();
        let readers: Vec<_> = (0..readers)
            .map(|_| {
                let (till, writing) = (&till, &writing);
                scope.spawn(move || {
                    let mut store = till.store();
                    let mut waits = Vec::new();
                    while writing.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                        let (seen, marks) = marked(|| store.read().map(|bank| bank.amounts.len()));
                        assert_eq!((seen.unwrap() - BEFORE) % BATCH, 0, "a batch is seen whole");
                        waits.push(between(&marks, "reading", "read-locked"));
                        thread::sleep(Duration::from_millis(1));
                    }
                    waits
                })
            })
            .collect();
        let (mut waits, mut holds, mut stale) = (Vec::new(), Vec::new(), 0);
        for writer in writers {
            let (more, held, again) = writer.join().unwrap();
            waits.extend(more);
            holds.extend(held);
            stale += again;
        }
        let reads: Vec<f64> = readers.into_iter().flat_map(|reader| reader.join().unwrap()).collect();
        (waits, holds, stale, reads)
    });
    let took = start.elapsed().as_nanos() as f64;
    let peak = peak();
    let mut again = till.store();
    let text = std::fs::read_to_string(&till.path).unwrap();
    let ids: BTreeSet<&str> = text.lines().filter_map(|line| line.strip_prefix("pay ")?.split(' ').next()).collect();
    let all = BEFORE + WRITERS * BATCHES * BATCH;
    let amounts = |count: usize| (0..count).map(|i| 1 + i as u64 % 100).sum::<u64>();
    let bank = again.read().unwrap();
    assert_eq!((ids.len(), bank.amounts.len()), (all, all));
    assert_eq!(*bank.total, amounts(BEFORE) + (WRITERS * BATCHES) as u64 * amounts(BATCH));
    let line = text.lines().filter(|line| line.starts_with("pay "));
    assert!(line.enumerate().all(|(at, line)| line.split(' ').nth(3).unwrap().parse() == Ok(bank.amounts[at])));
    let at = |mut all: Vec<f64>, percent: usize| {
        all.sort_by(f64::total_cmp);
        all[all.len() * percent / 100]
    };
    let paid = (WRITERS * BATCHES * BATCH) as f64;
    let said = [
        ("writer.ns_per_claim", took / paid, "ns"),
        ("writer.wait_p50_us", at(waits.clone(), 50), "us"),
        ("writer.wait_p95_us", at(waits, 95), "us"),
        ("writer.held_p50_us", at(holds.clone(), 50), "us"),
        ("writer.held_p95_us", at(holds, 95), "us"),
        ("writer.stale", stale as f64, "retries"),
        ("reader.us_per_read", took / 1000.0 / reads.len() as f64, "us"),
        ("reader.wait_p50_us", at(reads.clone(), 50), "us"),
        ("reader.wait_p95_us", at(reads, 95), "us"),
        ("rss_bytes", peak as f64, "bytes"),
    ];
    for (name, value, unit) in said {
        eprintln!("said {name} {value} {unit}");
    }
}

#[test]
#[ignore = "a measurement"]
fn payout_cost() {
    for count in [512, 4096, 32768] {
        let till = Till::new("phases");
        let batch = claims("a", count);
        for kind in RECEIPTS {
            let mut best = [f64::MAX; PHASES.len() + 1];
            for _ in 0..if count > 4096 { 5 } else { 15 } {
                std::fs::write(&till.path, &till.start).unwrap();
                _ = std::fs::remove_dir_all(till.folder.join("cache"));
                let mut store = till.store();
                let revision = store.read_versioned().unwrap().1;
                let (_, marks) =
                    marked(|| store.add_at_with(&batch, &revision, |bank| receipt(kind, bank, count)).unwrap());
                for (best, (_, from, to)) in best.iter_mut().zip(PHASES) {
                    *best = best.min(between(&marks, from, to));
                }
                best[PHASES.len()] = best[PHASES.len()].min(between(&marks, "start", "done"));
            }
            for (name, best) in PHASES.map(|phase| phase.0).into_iter().chain(["all"]).zip(best) {
                println!("measured payout.{count}.{kind}.{name}_us {best} us");
            }
        }
        std::fs::remove_dir_all(till.folder).unwrap();
    }
    for readers in [1, 8] {
        for kind in RECEIPTS {
            let mut runs = std::collections::BTreeMap::<(String, String), Vec<f64>>::new();
            for _ in 0..5 {
                let till = Till::new("contended");
                till.store().add(&claims("before", BEFORE)).unwrap();
                let done = Command::new(std::env::current_exe().unwrap())
                    .args([&*test_name(module_path!(), "payout_child"), "--exact", "--nocapture", "--test-threads=1"])
                    .env(CONTENDED, format!("{readers} {kind} {}", till.folder.display()))
                    .output()
                    .unwrap();
                assert!(done.status.success(), "{done:?}");
                let said = String::from_utf8(done.stderr).unwrap();
                for line in said.lines().filter_map(|line| line.strip_prefix("said ")) {
                    let [name, value, unit] = line.split(' ').collect::<Vec<_>>()[..] else { panic!("{line}") };
                    runs.entry((name.into(), unit.into())).or_default().push(value.parse().unwrap());
                }
                std::fs::remove_dir_all(till.folder).unwrap();
            }
            for ((name, unit), mut values) in runs {
                values.sort_by(f64::total_cmp);
                println!("measured payout.readers{readers}.{kind}.{name} {} {unit}", values[values.len() / 2]);
            }
        }
    }
}
