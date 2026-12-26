use super::*;

#[cfg(test)]
#[test]
#[ignore = "a measurement"]
fn table_cost() {
    for (name, every) in KINDS {
        let keys: Vec<String> = (0..KEYS).map(|i| long_every(i, every)).collect();
        let mut built = Map::default();
        let mut took = Vec::new();
        for _ in 0..21 {
            let started = std::time::Instant::now();
            built = Map::build_set(KEYS, |add| keys.iter().for_each(|key| add(format_args!("{key}"))));
            took.push(started.elapsed().as_nanos() as f64 / 1000.0);
        }
        let mut map = built;
        middle_and_high(&format!("table.{name}.build"), took, "us");
        println!("measured table.{name}.bytes {} bytes", map.parts()[1].minimum_bytes());
        let mut rows = Vec::new();
        map.saved.entries.copy_range(0..KEYS, &mut rows);
        let segmented = Segmented::new(&rows);
        println!("measured table.{name}.segment.bytes {} bytes", segmented.bytes());
        let wide = Entries::Wide(rows.into());
        let text = &map.saved;
        search_cost(&format!("table.{name}.search.now"), &keys, |at| text.key(&text.entries.get(at)));
        search_cost(&format!("table.{name}.search.wide"), &keys, |at| text.key(&wide.get(at)));
        search_cost(&format!("table.{name}.search.segment"), &keys, |at| text.key(&segmented.get(at)));
        let path = std::env::temp_dir().join(format!("table-cost-{}", std::process::id()));
        for (way, entries) in [("now", None), ("wide", Some(wide))] {
            if let Some(entries) = entries {
                map.saved.entries = entries;
            }
            crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
            println!("measured table.{name}.{way}.file_bytes {} bytes", path.metadata().unwrap().len());
            let mut took = Vec::new();
            for _ in 0..200 {
                let started = std::time::Instant::now();
                let mut again = Map::<()>::default();
                crate::array::open(&mut again.parts(), std::fs::File::open(&path).unwrap()).unwrap();
                assert!(again.has(&keys[KEYS / 2]));
                took.push(started.elapsed().as_nanos() as f64 / 1000.0);
            }
            middle_and_high(&format!("table.{name}.{way}.reopen"), took, "us");
            peak_of(&format!("table.{name}.{way}.reopen"), "open", KEYS, every, &path);
        }
        peak_of(&format!("table.{name}.build"), "build", KEYS, every, &path);
        std::fs::remove_file(path).unwrap();
    }
    peak_of("table.empty", "empty", 0, 0, std::path::Path::new("none"));
}

#[cfg(test)]
const KEYS: usize = 1 << 17;

#[cfg(test)]
const KINDS: [(&str, usize); 4] = [("none", 0), ("one", KEYS), ("percent", 100), ("all", 1)];

#[cfg(test)]
const TABLE_CHILD: &str = "LINES_TABLE_CHILD";

#[cfg(test)]
const EDGE_KEYS: usize = usize::MAX;

#[cfg(test)]
fn table_key(i: usize, every: usize) -> String {
    if every == EDGE_KEYS { format!("{i:07}{:x<55}", "") } else { long_every(i, every) }
}

#[cfg(test)]
fn long_every(i: usize, every: usize) -> String {
    let long = every != 0 && i % every == every / 2;
    format!("id-{i:07}{:x<1$}", "", if long { 290 } else { 0 })
}

#[cfg(test)]
fn middle_and_high(name: &str, mut took: Vec<f64>, unit: &str) {
    took.sort_by(f64::total_cmp);
    println!("measured {name}.median_{unit} {} {unit}", took[took.len() / 2]);
    println!("measured {name}.p95_{unit} {} {unit}", took[took.len() * 95 / 100]);
}

#[cfg(test)]
fn search_cost<'a>(name: &str, keys: &[String], key: impl Fn(usize) -> &'a [u8]) {
    const BATCH: usize = 64;
    let mut best = vec![f64::MAX; keys.len() / BATCH];
    for _ in 0..9 {
        for (batch, best) in best.iter_mut().enumerate() {
            let started = std::time::Instant::now();
            for i in batch * BATCH..(batch + 1) * BATCH {
                let wanted = std::hint::black_box(keys[i * 40_503 % keys.len()].as_bytes());
                let (mut low, mut high) = (0, keys.len());
                while low < high {
                    let middle = low + (high - low) / 2;
                    if key(middle) < wanted { low = middle + 1 } else { high = middle }
                }
                assert!(key(low) == wanted);
            }
            *best = best.min(started.elapsed().as_nanos() as f64 / BATCH as f64);
        }
    }
    middle_and_high(name, best, "ns");
}

#[cfg(test)]
struct Segmented {
    blocks: Vec<(u64, usize, bool)>,
    words: Vec<u32>,
    wide: Vec<Entry>,
}

#[cfg(test)]
impl Segmented {
    const BLOCK: usize = 4096;

    fn new(rows: &[Entry]) -> Self {
        let mut all = Segmented { blocks: Vec::new(), words: Vec::new(), wide: Vec::new() };
        for block in rows.chunks(Self::BLOCK) {
            let base = block.iter().map(|row| row.0 & Entry::OFFSET).min().unwrap();
            let near = |row: &Entry| row.0 >> 48 < 64 && (row.0 & Entry::OFFSET) - base <= Entry::SHORT_OFFSET;
            if block.iter().all(near) {
                all.blocks.push((base, all.words.len(), true));
                all.words.extend(block.iter().map(|row| Entry(row.0 - base).short()));
            } else {
                all.blocks.push((base, all.wide.len(), false));
                all.wide.extend_from_slice(block);
            }
        }
        all
    }

    fn get(&self, at: usize) -> Entry {
        let (base, start, narrow) = self.blocks[at / Self::BLOCK];
        let at = start + at % Self::BLOCK;
        if narrow { Entry(Entry::expand(self.words[at]).0 + base) } else { self.wide[at] }
    }

    fn bytes(&self) -> usize {
        16 * self.blocks.len() + 4 * self.words.len() + 8 * self.wide.len()
    }
}

#[cfg(test)]
fn peak_of(name: &str, way: &str, count: usize, every: usize, path: &std::path::Path) {
    let mut peaks: Vec<u64> = (0..5)
        .map(|_| {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    &*crate::tests::test_name(module_path!(), "table_child"),
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(TABLE_CHILD, format!("{way} {count} {every} {}", path.display()))
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let said = String::from_utf8(output.stderr).unwrap();
            said.lines().find_map(|line| line.strip_prefix("peak ")).unwrap().parse().unwrap()
        })
        .collect();
    peaks.sort();
    println!("measured {name}.rss_bytes {} bytes", peaks[2]);
}

#[cfg(test)]
#[test]
fn table_child() {
    let Ok(case) = std::env::var(TABLE_CHILD) else { return };
    let mut words = case.splitn(4, ' ');
    let mut word = || words.next().unwrap();
    let (way, count, every, path) = (word(), word().parse().unwrap(), word().parse().unwrap(), word());
    let mut map = Map::<()>::default();
    if way == "build" {
        map = Map::build_set(count, |add| (0..count).for_each(|i| add(format_args!("{}", table_key(i, every)))));
    }
    if way == "open" {
        crate::array::open(&mut map.parts(), std::fs::File::open(path).unwrap()).unwrap();
    }
    if way != "empty" {
        assert!((0..count).all(|i| map.has(&table_key(i, every))));
    }
    eprintln!("peak {}", crate::tests::peak());
}

#[cfg(test)]
#[test]
#[ignore = "a measurement"]
fn table_over_64mib_cost() {
    const EDGE: usize = 1 << 26;
    let key = |i: usize| table_key(i, EDGE_KEYS);
    let path = std::env::temp_dir().join(format!("table-edge-{}", std::process::id()));
    for (name, count) in [("just_over", 1_100_000), ("far_over", 1_600_000)] {
        let mut map = Map::build_set(count, |add| (0..count).for_each(|i| add(format_args!("{}", key(i)))));
        let same = |map: &Map<()>, keep: fn(usize) -> bool| {
            let mut all = map.from("").map(|(key, ())| key);
            (0..count).filter(|&i| keep(i)).all(|i| {
                let key = key(i);
                map.has(&key) && all.next().is_some_and(|found| *found == *key)
            }) && all.next().is_none()
        };
        assert!(map.saved.bytes.len() > EDGE && same(&map, |_| true));
        assert_eq!(matches!(map.saved.entries, Entries::Sparse(..)), name == "just_over");
        println!("measured table.{name}.text_bytes {} bytes", map.saved.bytes.len());
        println!("measured table.{name}.bytes {} bytes", map.parts()[1].minimum_bytes());
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        println!("measured table.{name}.file_bytes {} bytes", path.metadata().unwrap().len());
        map = Map::default();
        crate::array::open(&mut map.parts(), std::fs::File::open(&path).unwrap()).unwrap();
        assert!(same(&map, |_| true));
        for i in (0..count).step_by(2) {
            map.remove(&key(i));
        }
        map.retain_keys(|_| true);
        assert!(matches!(map.saved.entries, Entries::Short(_)) && same(&map, |i| i % 2 == 1));
        peak_of(&format!("table.{name}.build"), "build", count, EDGE_KEYS, &path);
        map = Map::build_set(count, |add| (0..count).for_each(|i| add(format_args!("{}", key(i)))));
        crate::array::save(&mut map.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        peak_of(&format!("table.{name}.reopen"), "open", count, EDGE_KEYS, &path);
        std::fs::remove_file(&path).unwrap();
    }
}
