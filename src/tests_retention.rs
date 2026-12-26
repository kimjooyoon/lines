use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Keep {
    Now,
    Density,
    Aged,
    Aged2,
    Gdsf,
}

pub(super) const KEEPS: [(&str, Keep); 5] = [
    ("now", Keep::Now),
    ("density", Keep::Density),
    ("aged", Keep::Aged),
    ("aged2", Keep::Aged2),
    ("gdsf", Keep::Gdsf),
];

pub(super) fn kept_under(
    files: &[(u64, u64)],
    trace: &[usize],
    limit: u64,
    keep: Keep,
    touch: bool,
) -> (Vec<u64>, u64) {
    let mut held: Vec<(SystemTime, SystemTime, u64, usize)> = Vec::new();
    let (mut took, mut most) = (Vec::with_capacity(trace.len()), 0);
    let (mut inflated, mut floor) = (vec![0.0; files.len()], 0.0f64);
    let dense = |file: usize| files[file].0 as f64 / files[file].1 as f64;
    for (step, &file) in trace.iter().enumerate() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000 + step as u64);
        if let Some(entry) = held.iter_mut().find(|entry| entry.3 == file) {
            if touch {
                entry.1 = now;
                inflated[file] = floor + dense(file);
            }
            took.push(0);
            continue;
        }
        let (cost, bytes) = files[file];
        took.push(cost);
        held.push((now, now, bytes, file));
        inflated[file] = floor + dense(file);
        if keep == Keep::Now {
            snapshot::order(&mut held, now);
        } else {
            held.sort();
            let end = held.len().saturating_sub(2);
            let worth = |entry: &(SystemTime, SystemTime, u64, usize)| {
                let density = dense(entry.3);
                let age = now.duration_since(entry.1).unwrap().as_secs_f64() + 1.0;
                match keep {
                    Keep::Aged => density / age,
                    Keep::Aged2 => density / (age * age),
                    Keep::Gdsf => inflated[entry.3],
                    _ => density,
                }
            };
            held[..end].sort_by(|a, b| worth(a).total_cmp(&worth(b)));
        }
        let (mut bytes, mut count, mut left) = (0, 0, Vec::new());
        for &entry in held.iter().rev() {
            if snapshot::keeps(count, entry.2, limit.saturating_sub(bytes)) {
                bytes += entry.2;
                count += 1;
                left.push(entry);
            } else {
                floor = floor.max(inflated[entry.3]);
            }
        }
        held = left;
        most = most.max(bytes);
    }
    (took, most)
}

fn bits(set: u128) -> impl Iterator<Item = usize> {
    (0..128).filter(move |at| set >> at & 1 != 0)
}

fn maximal(pool: &[(u64, usize)], room: u64, slots: usize, left_out: u64, kept: u128, out: &mut impl FnMut(u128)) {
    let all: u64 = pool.iter().map(|entry| entry.0).sum();
    if all <= room && pool.len() <= slots {
        if slots == pool.len() || left_out > room - all {
            out(pool.iter().fold(kept, |kept, entry| kept | 1 << entry.1));
        }
        return;
    }
    let (size, at) = pool[0];
    if size <= room && slots > 0 {
        maximal(&pool[1..], room - size, slots - 1, left_out, kept | 1 << at, out);
    }
    maximal(&pool[1..], room, slots, left_out.min(size), kept, out);
}

fn room_for(files: &[(u64, u64)], limit: u64) -> u64 {
    let mut sizes: Vec<u64> = files.iter().map(|file| file.1).collect();
    sizes.sort_by(|a, b| b.cmp(a));
    limit.max(sizes.iter().take(2).sum())
}

pub(super) fn least_replay(files: &[(u64, u64)], trace: &[usize], limit: u64) -> u64 {
    let limit = room_for(files, limit);
    let mut states = std::collections::HashMap::from([(0u128, 0u64)]);
    for (step, &file) in trace.iter().enumerate() {
        let alive = trace[step + 1..].iter().fold(0u128, |alive, &next| alive | 1 << next);
        let mut next = std::collections::HashMap::new();
        for (held, cost) in states {
            let mut put = |key, cost: u64| {
                let least = next.entry(key).or_insert(cost);
                *least = cost.min(*least);
            };
            if held >> file & 1 != 0 {
                put(held & alive, cost);
                continue;
            }
            let cost = cost + files[file].0;
            let mut pool: Vec<_> = bits((held | 1 << file) & alive).map(|at| (files[at].1, at)).collect();
            pool.sort_by(|a, b| b.cmp(a));
            maximal(&pool, limit, 64, u64::MAX, 0, &mut |held| put(held, cost));
        }
        states = next;
    }
    states.into_values().min().unwrap()
}

fn brute(files: &[(u64, u64)], trace: &[usize], limit: u64, held: u32) -> u64 {
    let Some((&file, rest)) = trace.split_first() else { return 0 };
    if held >> file & 1 != 0 {
        return brute(files, rest, limit, held);
    }
    let size = |set: u32| bits(set.into()).map(|at| files[at].1).sum::<u64>();
    let pool = held | 1 << file;
    let kept = (0..=pool).filter(|&set| set & !pool == 0 && size(set) <= limit);
    files[file].0 + kept.map(|set| brute(files, rest, limit, set)).min().unwrap()
}

#[test]
fn the_least_replay_is_that_of_every_way_tried_and_no_order_beats_it() {
    for [_, _] in [rounds(300, |_, dice| {
        let files: Vec<(u64, u64)> = (0..5).map(|_| (1 + dice.roll(100), 1 + dice.roll(8))).collect();
        let trace: Vec<usize> = (0..9).map(|_| dice.roll(5) as usize).collect();
        let limit = dice.roll(24);
        let least = least_replay(&files, &trace, limit);
        assert_eq!(least, brute(&files, &trace, room_for(&files, limit), 0), "{files:?} {trace:?} {limit}");
        for (_, keep) in KEEPS {
            assert!(kept_under(&files, &trace, limit, keep, true).0.iter().sum::<u64>() >= least, "{keep:?}");
        }
        [0, 0]
    })] {}
}

pub(super) fn traces(costs: &[(u64, u64)]) -> Vec<(&'static str, Vec<usize>)> {
    let files = costs.len();
    let mut dense: Vec<usize> = (0..files).collect();
    dense.sort_by(|&a, &b| (costs[b].0 * costs[a].1).cmp(&(costs[a].0 * costs[b].1)));
    let orphaned =
        (0..files * 16).map(|i| dense[i % (files / 2) + if i < files * 8 { 0 } else { files / 2 }]).collect();
    let forward: Vec<usize> = (0..files * 8).map(|i| i % files).collect();
    let reverse = forward.iter().map(|&i| files - 1 - i).collect();
    let twice = (0..files * 4).flat_map(|i| [i % files; 2]).collect();
    let mut dice = Dice(7);
    let random = (0..files * 8).map(|_| dice.roll(files as u64) as usize).collect();
    let skewed = (0..files * 8)
        .map(|_| if dice.roll(5) == 0 { dice.roll(files as u64) as usize } else { dice.roll(4) as usize * 3 })
        .collect();
    let hot_and_sweep = (0..files * 8).map(|i| if i % 2 == 0 { i / 2 % 4 } else { i / 2 % files }).collect();
    vec![
        ("forward", forward),
        ("reverse", reverse),
        ("twice", twice),
        ("random", random),
        ("skewed", skewed),
        ("hot_and_sweep", hot_and_sweep),
        ("shift", (0..files * 16).map(|i| i % (files / 2) + if i < files * 8 { 0 } else { files / 2 }).collect()),
        ("orphaned", orphaned),
    ]
}

#[test]
fn every_replacement_order_keeps_the_limit_and_the_two_latest() {
    let files: Vec<(u64, u64)> = (0..12).map(|i| (1 + i * i, 4096 << (i % 3))).collect();
    for (_, trace) in traces(&files) {
        for (_, keep) in KEEPS {
            for touch in [false, true] {
                let (took, most) = kept_under(&files, &trace, 40_960, keep, touch);
                assert!(most <= 40_960 && took.len() == trace.len(), "{keep:?}");
                let (alone, _) = kept_under(&files, &[0, 1, 0, 1], 0, keep, touch);
                assert_eq!(alone[2..], [0, 0], "{keep:?}");
            }
        }
    }
}

#[test]
fn an_evicted_snapshot_changes_no_answer_and_no_ledger_byte() {
    let cache = std::path::PathBuf::from(file("evicted-folder"));
    let paths: Vec<String> = (0..3).map(|i| file(&format!("evicted-{i}"))).collect();
    let ask = |path: &str| {
        let mut store = Store::<Numbers>::with_keys(path, "nowhere".into()).with_cache(cache.clone());
        TOOL.ask(&mut store, "state", "").unwrap()
    };
    let snapshots = || {
        let all = std::fs::read_dir(&cache).unwrap().map(|entry| entry.unwrap().path());
        all.filter(|path| path.extension().is_some_and(|end| end == "lines")).count()
    };
    let before: Vec<(String, Vec<u8>)> = paths
        .iter()
        .map(|path| {
            std::fs::write(path, (1..3000).map(|n| format!("{n}\n")).collect::<String>()).unwrap();
            (ask(path), std::fs::read(path).unwrap())
        })
        .collect();
    assert_eq!(snapshots(), 3);
    snapshot::tidy(&cache, 0).unwrap();
    assert_eq!(snapshots(), 2);
    for (path, (answer, bytes)) in paths.iter().zip(before) {
        assert_eq!((ask(path), std::fs::read(path).unwrap()), (answer, bytes));
        std::fs::remove_file(path).unwrap();
    }
    std::fs::remove_dir_all(cache).unwrap();
}

#[test]
fn cost_per_byte_alone_keeps_dear_snapshots_that_are_never_read_again() {
    let files: Vec<(u64, u64)> = (0..67).map(|i| (if i < 64 { 100_000 } else { 10 }, 4096)).collect();
    let trace: Vec<usize> = (0..64).chain((0..90).map(|i| 64 + i % 3)).collect();
    let later = |keep| kept_under(&files, &trace, 1 << 30, keep, true).0[64..].iter().sum::<u64>();
    assert_eq!((later(Keep::Now), later(Keep::Density)), (30, 900));
    assert_eq!(least_replay(&files, &trace, 1 << 30), 64 * 100_000 + 30);
    for (name, keep) in &KEEPS[1..] {
        assert!(later(*keep) > 30, "{name} {}", later(*keep));
    }
}
