use super::*;

#[test]
fn rounds_are_the_same_whoever_plays_them() {
    let play = |round, dice: &mut Dice| [1, round, dice.roll(1000)];
    let first = rounds(1000, play);
    assert_eq!((first[0], first[1], first), (1000, 499_500, rounds(1000, play)));
    assert!((450_000..550_000).contains(&first[2]), "{first:?}");
    assert_eq!(Dice::for_round(1729).0, 3667222633622701546);
    assert_eq!(Dice::for_round(u64::MAX).0, 0);
    let total = rounds(20_000, |r, dice| {
        let seed = (r + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        assert_eq!(dice.0, seed);
        assert_eq!(Dice::for_round(r).0, seed);
        [1, r]
    });
    assert_eq!(total, [20_000, 199_990_000]);
    for failed in [0, 25, 49] {
        let original = std::panic::catch_unwind(|| {
            rounds(50, |round, dice| {
                dice.roll(10);
                if round == failed {
                    std::panic::panic_any(round);
                }
                [1]
            })
        })
        .unwrap_err();
        assert_eq!(original.downcast_ref::<u64>(), Some(&failed));
    }
}

const DICE_CHILD: &str = "LINES_DICE_CHILD";
const DICE_ROUND: &str = "LINES_DICE_ROUND";
const DICE_ROUNDS: u64 = 20_000;

fn dice_round(round: u64, dice: &mut Dice) -> [u64; 2] {
    let sum = (0..2000).map(|_| dice.roll(1000)).sum();
    assert!(round != 1729 || std::env::var_os("LINES_DICE_FAILS").is_none(), "round fails");
    [1, sum]
}

#[test]
fn dice_child() {
    let Ok(way) = std::env::var(DICE_CHILD) else { return };
    match way.as_str() {
        "together" => {
            let workers = thread::available_parallelism().map_or(1, |n| n.get());
            let all = std::sync::Barrier::new(workers);
            rounds(workers as u64, |round, _| -> [u64; 0] {
                all.wait();
                panic!("round {round} fails")
            });
        }
        "full" => {
            assert_eq!(rounds(DICE_ROUNDS, dice_round)[0], DICE_ROUNDS);
        }
        _ => crate::dice::replay(DICE_ROUND, DICE_ROUNDS, dice_round),
    }
    eprintln!("peak {}", peak());
}

fn diced(way: &str, round: Option<&str>, fails: bool) -> (std::process::Output, Duration) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([&*test_name(module_path!(), "dice_child"), "--exact", "--nocapture", "--test-threads=1"])
        .env(DICE_CHILD, way);
    command.env_remove(DICE_ROUND).env_remove("LINES_DICE_FAILS").env("RUST_BACKTRACE", "0");
    if let Some(round) = round {
        command.env(DICE_ROUND, round);
    }
    if fails {
        command.env("LINES_DICE_FAILS", "1");
    }
    let start = Instant::now();
    let done = command.output().unwrap();
    (done, start.elapsed())
}

fn failures(errors: &str) -> Vec<(u64, u64, String)> {
    let mut failures: Vec<_> = errors
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .map(|v| (v["round"].as_u64().unwrap(), v["seed"].as_u64().unwrap(), v["test"].as_str().unwrap().to_string()))
        .collect();
    failures.sort();
    failures
}

#[test]
fn failures_at_the_same_time_each_name_their_round_on_a_line_of_their_own() {
    let (done, _) = diced("together", None, false);
    let errors = String::from_utf8(done.stderr).unwrap();
    let workers = thread::available_parallelism().map_or(1, |n| n.get()) as u64;
    let wanted: Vec<_> =
        (0..workers).map(|r| (r, Dice::for_round(r).0, test_name(module_path!(), "dice_child"))).collect();
    assert!(!done.status.success());
    assert_eq!(failures(&errors), wanted, "{errors}");
    assert_eq!(errors.matches(concat!("panicked at ", file!(), ":")).count() as u64, workers, "{errors}");
}

fn said(round: Option<&str>) -> (bool, String) {
    let (done, _) = diced("replay", round, false);
    (done.status.success(), String::from_utf8(done.stdout).unwrap() + &String::from_utf8(done.stderr).unwrap())
}

#[test]
fn a_replayed_round_is_the_round_of_the_full_run_and_the_full_run_stays_whole() {
    for round in [0, 1729, DICE_ROUNDS - 1] {
        let (seed, mut dice) = (Dice::for_round(round).0, Dice::for_round(round));
        let [one, sum] = dice_round(round, &mut dice);
        let line = format!("{{\"round\":{round},\"seed\":{seed},\"result\":[{one}, {sum}]}}");
        let (ok, text) = said(Some(&round.to_string()));
        assert!(ok && text.contains(&line), "{text}");
    }
    let (ok, text) = said(None);
    assert!(ok && !text.contains("\"round\""), "{text}");
    for wrong in ["20000", "-1", "x", ""] {
        let (ok, text) = said(Some(wrong));
        assert!(!ok && text.contains("LINES_DICE_ROUND must be an integer in 0..20000"), "{text}");
    }
    let (full, _) = diced("full", Some("1729"), false);
    assert!(full.status.success() && !String::from_utf8(full.stderr).unwrap().contains("\"round\""));
}

#[test]
#[ignore = "a measurement"]
fn replay_cost() {
    for (name, way, round) in [("full", "full", None), ("one", "replay", Some("1729"))] {
        for fails in [false, true] {
            let name = format!("dice.{name}.{}", if fails { "failing" } else { "passing" });
            let runs: Vec<_> = (0..7).map(|_| diced(way, round, fails)).collect();
            assert!(runs.iter().all(|(done, _)| done.status.success() != fails));
            let mut times: Vec<u128> = runs.iter().map(|(_, time)| time.as_micros()).collect();
            println!("raw {name}.us {times:?}");
            times.sort();
            println!("measured {name}.us {} us", times[3]);
            let done = &runs[0].0;
            if fails {
                println!("measured {name}.output_bytes {} bytes", done.stdout.len() + done.stderr.len());
            } else {
                let errors = String::from_utf8_lossy(&done.stderr);
                let peak = errors.lines().find_map(|line| line.strip_prefix("peak ")).unwrap();
                println!("measured {name}.rss {peak} bytes");
            }
        }
    }
}
