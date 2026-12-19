//! Chance for the tests of a language: the same at every run, so that a failure can be repeated.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::thread;

use crate::events::Event;

/// A small random number generator.
pub struct Dice(pub u64);

impl Dice {
    /// A number below `sides`.
    pub fn roll(&mut self, sides: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) % sides
    }

    /// Some event. `word` gives something to write for a word of it, like `NAME`.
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

/// Plays so many rounds side by side, each with its number and dice of its own, and adds up what they count.
pub fn rounds<const N: usize>(count: u64, play: impl Fn(u64, &mut Dice) -> [u64; N] + Sync) -> [u64; N] {
    let next = AtomicU64::new(0);
    let work = || {
        let mut counts = [0; N];
        while let Some(round) = Some(next.fetch_add(1, Relaxed)).filter(|round| *round < count) {
            let mut dice = Dice(round.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            counts.iter_mut().zip(play(round, &mut dice)).for_each(|(all, one)| *all += one);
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
