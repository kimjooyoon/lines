use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::thread;

use crate::events::Event;

pub struct Dice(pub u64);

impl Dice {
    pub fn for_round(round: u64) -> Self {
        Self(round.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    pub fn roll(&mut self, sides: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) % sides
    }

    pub fn event(&mut self, events: &[Event], word: &mut dyn FnMut(&str) -> String) -> String {
        let mut words = events[self.roll(events.len() as u64) as usize].words();
        let mut line = words.next().unwrap_or_default().to_string();
        for wanted in words {
            if wanted.starts_with('[') && self.roll(2) == 0 {
                break;
            }
            line += &format!(" {}", word(wanted.trim_matches(['[', ']'])));
        }
        line
    }
}

fn run<const N: usize>(test: &str, round: u64, play: impl FnOnce(u64, &mut Dice) -> [u64; N]) -> [u64; N] {
    let mut dice = Dice::for_round(round);
    let seed = dice.0;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| play(round, &mut dice))).unwrap_or_else(|payload| {
        eprintln!("{}", serde_json::json!({"round": round, "seed": seed, "test": test}));
        std::panic::resume_unwind(payload)
    })
}

pub fn replay<const N: usize>(key: &str, count: u64, play: impl FnOnce(u64, &mut Dice) -> [u64; N]) {
    let Some(raw) = std::env::var_os(key) else { return };
    let round = raw
        .to_str()
        .and_then(|r| r.parse::<u64>().ok())
        .filter(|&r| r < count)
        .unwrap_or_else(|| panic!("{key} must be an integer in 0..{count}"));
    let seed = Dice::for_round(round).0;
    let result = run(thread::current().name().unwrap_or_default(), round, play);
    println!("{{\"round\":{round},\"seed\":{seed},\"result\":{result:?}}}");
}

pub fn rounds<const N: usize>(count: u64, play: impl Fn(u64, &mut Dice) -> [u64; N] + Sync) -> [u64; N] {
    let next = AtomicU64::new(0);
    let caller = thread::current();
    let test = caller.name().unwrap_or_default();
    let work = || {
        let mut counts = [0; N];
        while let Some(round) = Some(next.fetch_add(1, Relaxed)).filter(|round| *round < count) {
            counts.iter_mut().zip(run(test, round, &play)).for_each(|(all, one)| *all += one);
        }
        counts
    };
    thread::scope(|scope| {
        let workers = thread::available_parallelism().map_or(1, |n| n.get());
        let running: Vec<_> = (0..workers).map(|_| scope.spawn(work)).collect();
        let done = running.into_iter().map(|one| one.join().unwrap_or_else(|why| std::panic::resume_unwind(why)));
        done.fold([0; N], |all, one| std::array::from_fn(|at| all[at] + one[at]))
    })
}
