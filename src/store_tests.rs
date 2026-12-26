use super::*;

#[cfg(test)]
#[test]
fn private_spill_budget_counts_reserved_capacity_across_arrays() {
    let mut first = crate::Array::from(Vec::<u64>::with_capacity(RETAIN / 8));
    let mut second = crate::Array::<u8>::default();
    let mut small = crate::Whole::<usize>::default();
    assert!(!spill(&[&mut first, &mut second, &mut small]));
    second.push(1);
    assert!(spill(&[&mut first, &mut second, &mut small]));
}

#[cfg(test)]
#[test]
fn replay_packs_before_the_writer_would_publish() {
    for (saved, replay, publish) in [
        (0, 2048, 8192),
        (16384, 2048, 8192),
        (32768, 2048, 8192),
        (32783, 2048, 8195),
        (32784, 2049, 8196),
        (65536, 4096, 16384),
        (131072, 8192, 32768),
    ] {
        let boundary = 4 * RETAIN as u64;
        assert_eq!(replay_interval(saved, boundary), replay);
        assert_eq!(replay_interval(saved, boundary + 1), 2048.max(saved / 8));
        assert_eq!(replay_interval(saved, u64::MAX), 2048.max(saved / 8));
        assert_eq!(publish_interval(saved), publish);
    }
}

#[test]
fn only_repeated_large_reads_can_coalesce_shared_snapshots() {
    for (n, interval) in [(0, 1024), (16383, 1024), (16384, 2048), (24576, 3072), (32768, 4096), (usize::MAX, 4096)] {
        assert_eq!(shared_interval(n, false), SAVED);
        assert_eq!(shared_interval(n, true), interval);
    }
}
