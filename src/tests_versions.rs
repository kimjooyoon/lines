use super::*;

#[test]
fn versioned_reads_follow_complete_lines_across_writers_and_reopens() {
    use std::io::Write;
    let path = file("versioned");
    std::fs::write(&path, "1\n").unwrap();
    let mut store = Store::<Numbers>::new(&path);
    let (doc, first) = store.read_versioned().unwrap();
    assert_eq!(doc.last(), 1);
    assert_eq!(first.len(), 64);
    assert_eq!(store.read_versioned().unwrap().1, first);
    Store::<Numbers>::new(&path).add("2").unwrap();
    let (doc, second) = store.read_versioned().unwrap();
    assert_eq!(doc.last(), 2);
    assert_ne!(first, second);
    store.reopen();
    assert_eq!(store.read_versioned().unwrap().1, second);
    let mut out = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    out.write_all(b"3").unwrap();
    assert_eq!(store.read_versioned().unwrap().1, second);
    out.write_all(b"\n").unwrap();
    let (doc, third) = store.read_versioned().unwrap();
    assert_eq!(doc.last(), 3);
    assert_ne!(second, third);
    let (prepared, revision) = store.ready_versioned([]).unwrap();
    assert_eq!((prepared.last(), revision), (3, third));
    Store::<Numbers>::new(&path).add("4").unwrap();
    let (prepared, revision) = store.ready_versioned([]).unwrap();
    assert_eq!(prepared.last(), 4);
    assert_eq!(store.read_versioned().unwrap().1, revision);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn retained_prefix_ignores_appends_but_rejects_rewrites_and_refreshes() {
    let path = file("retained");
    std::fs::write(&path, "1\n").unwrap();
    let mut s = Store::<Numbers>::new(&path);
    let (_, first) = s.read_versioned().unwrap();
    assert!(s.retained("unknown").unwrap().is_none());
    Store::<Numbers>::new(&path).add("2\n3").unwrap();
    for _ in 0..3 {
        let doc = s.retained(&first).unwrap().unwrap();
        assert_eq!((doc.last(), *doc.settled), (1, 1));
    }
    let (live, second) = s.read_versioned().unwrap();
    assert_eq!(live.last(), 3);
    assert!(s.retained(&first).unwrap().is_none());
    std::fs::write(&path, "4\n5\n6\n7\n").unwrap();
    assert!(s.retained(&second).unwrap().is_none());
    std::fs::write(&path, "1\n").unwrap();
    assert!(s.retained(&second).unwrap().is_none());
    s.reopen();
    assert!(s.retained(&first).unwrap().is_none());
    assert_eq!(s.read_versioned().unwrap().1, first);
    s.add("2").unwrap();
    assert!(s.retained(&first).unwrap().is_none());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn versioned_writes_reject_valid_but_stale_batches_before_appending() {
    let file = file("versioned-write");
    std::fs::write(&file, "1\n").unwrap();
    let mut writer = Store::<Numbers>::new(&file);
    let initial = writer.read_versioned().unwrap().1;
    Store::<Numbers>::new(&file).add("2").unwrap();
    assert!(writer.add_at("3\n4", &initial).unwrap_err().starts_with("ledger_changed"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n2\n");
    let second = writer.read_versioned().unwrap().1;
    assert!(writer.add_at("3\n2", &second).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n2\n");
    let last = writer.add_at("3\n4", &second).unwrap();
    assert_eq!(Store::<Numbers>::new(&file).read_versioned().unwrap().1, last);
    assert!(writer.add_at("5", &second).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n2\n3\n4\n");
    std::fs::remove_file(file).unwrap();
}

#[test]
fn a_batched_reader_can_finish_or_recover_without_overwriting_newer_work() {
    let (file, cache) = (file("batched-read"), std::path::PathBuf::from(file("batched-read-folder")));
    let store =
        || Store::<Numbers>::with_keys(&file, "nowhere".into()).with_cache(cache.clone()).with_batched_snapshots();
    let append = |start: u64, count: u64| {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&file).unwrap();
        f.write_all((start..start + count).map(|n| format!("{n}\n")).collect::<String>().as_bytes()).unwrap();
    };
    let saved = || snapshot::open::<Numbers>(&cache, &file).unwrap().read.lines;
    append(1, 32768);
    let mut first = store();
    assert_eq!(first.read().unwrap().last(), 32768);
    assert_eq!(saved(), 32768);
    append(32769, 1024);
    let (_, rev) = first.read_versioned().unwrap();
    first.finish_snapshot();
    assert_eq!(saved(), 33792);
    let mut second = store();
    assert_eq!(second.read_versioned().unwrap().1, rev);
    append(33793, 1024);
    assert_eq!(second.read().unwrap().last(), 34816);
    append(34817, 1024);
    let mut live = store();
    assert_eq!(live.read().unwrap().last(), 35840);
    second.finish_snapshot();
    assert_eq!(saved(), 35840);
    append(35841, 1024);
    assert_eq!(live.read().unwrap().last(), 36864);
    let writer = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
    writer.lock().unwrap();
    let prior = saved();
    live.finish_snapshot();
    assert_eq!(saved(), prior);
    drop(writer);
    let mut next = store();
    assert_eq!(next.read().unwrap().last(), 36864);
    assert_eq!(saved(), 36864);
    append(36865, 1024);
    assert_eq!(next.read().unwrap().last(), 37888);
    drop(next);
    assert_eq!(store().read().unwrap().last(), 37888);
    assert_eq!(saved(), 37888);
    clean(&file, &cache);
}

#[test]
fn streamed_batches_count_statements_and_discard_the_failed_prefix() {
    let file = file("streamed");
    let mut store = Store::<Numbers>::new(&file);
    assert_eq!(store.add("  \n1\r\n2\n\n3").unwrap(), 3);
    assert_eq!(store.add("4\n   \n5\n4\n7").unwrap_err(), "statement 3: too small; nothing was added");
    assert_eq!(store.read().unwrap().last(), 3);
    assert_eq!(store.add("2\n4").unwrap_err(), "too small");
    assert_eq!(store.add("4\n5\n").unwrap(), 2);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n2\n3\n4\n5\n");
    std::fs::remove_file(file).unwrap();
}

#[test]
fn warm_reads_recheck_replaced_history_before_accepting_a_short_append() {
    let path = file("warm-read");
    let replacement = file("warm-replaced");
    let mut s = Store::<Numbers>::with_keys(&path, "nowhere".into());
    std::fs::write(&path, "1\n2\n").unwrap();
    let original = s.read_versioned().unwrap().1;
    for _ in 0..8 {
        assert_eq!(s.read_versioned().unwrap().1, original);
    }
    std::fs::write(&replacement, "3\n4\n5").unwrap();
    std::fs::rename(&replacement, &path).unwrap();
    let (doc, revision) = s.read_versioned().unwrap();
    assert_ne!(revision, original);
    assert_eq!(doc.all[0], 3);
    assert_eq!(doc.last(), 4);
    std::fs::write(&path, "3\n4\n5\n").unwrap();
    assert_eq!(s.read().unwrap().last(), 5);
    assert!(s.retained(&original).unwrap().is_none());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn verified_prefix_still_replays_the_tail_and_expires_on_replacement() {
    let path = file("retained-live");
    let mut s = Store::<Numbers>::with_keys(&path, "nowhere".into());
    std::fs::write(&path, "1\n").unwrap();
    let first = s.read_versioned().unwrap().1;
    std::fs::write(&path, "1\n2\n3").unwrap();
    assert_eq!(s.retained(&first).unwrap().unwrap().last(), 1);
    let (doc, second) = s.read_versioned().unwrap();
    assert_eq!(doc.last(), 2);
    assert_ne!(first, second);
    std::fs::write(&path, "1\n2\n3\n").unwrap();
    assert_eq!(s.retained(&second).unwrap().unwrap().last(), 2);
    std::fs::write(&path, "4\n5\n6\n7\n").unwrap();
    let (doc, third) = s.read_versioned().unwrap();
    assert_eq!(doc.all[0], 4);
    assert_eq!(doc.last(), 7);
    std::fs::write(&path, "4\n5\n6\n7\nbad\n").unwrap();
    assert!(s.retained(&third).unwrap().is_some());
    assert!(s.read().is_err());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn peer_checkpoint_covers_only_shared_bytes() {
    let (path, cache) = (file("peer-tail"), std::path::PathBuf::from(file("peer-cache")));
    let store = || Store::<Numbers>::with_keys(&path, "nowhere".into()).with_cache(cache.clone());
    let prefix = (1..=3000).map(|i| format!("{i}\n")).collect::<String>();
    std::fs::write(&path, &prefix).unwrap();
    let mut peer = store();
    let mut reader = store();
    peer.read().unwrap();
    reader.read().unwrap();
    std::fs::write(&path, format!("{prefix}4002\n")).unwrap();
    peer.read().unwrap();
    let rev = reader.read_versioned().unwrap().1;
    std::fs::write(&path, format!("{prefix}4002\n4003\n")).unwrap();
    peer.read().unwrap();
    assert_eq!(reader.retained(&rev).unwrap().unwrap().last(), 4002);
    let next = reader.read_versioned().unwrap().1;
    std::fs::write(&path, format!("{prefix}4001\n4003\n4004\n")).unwrap();
    store().read().unwrap();
    assert!(reader.retained(&next).unwrap().is_none());
    assert_eq!(reader.read().unwrap().all[3000], 4001);
    std::fs::write(&path, format!("{prefix}4000\n")).unwrap();
    store().read().unwrap();
    assert_eq!(reader.read().unwrap().last(), 4000);
    clean(&path, &cache);
}

#[test]
fn large_snapshot_gaps_fit_appends_up_to_the_aligned_boundary() -> std::io::Result<()> {
    use crate::array::{Array, open, save};
    use std::fs::{self, File};
    let path = file("large-gap");
    for (size, room) in [(524288, 524288), (524289, 524288 + 4095), (4 << 20, 2 << 20), (8 << 20, 4 << 20)] {
        let mut data = Array::<u8>::filled(1, size);
        let mut tail = Array::<u8>::filled(2, 16);
        save(&mut [&mut data, &mut tail], &File::create(&path)?, None)?;
        let saved = open(&mut [&mut data, &mut tail], File::open(&path)?)?;
        fs::remove_file(&path)?;
        assert_eq!(saved.places[1][0] - saved.places[0][1], room as u64);
        data.extend(&vec![3; room]);
        assert!(saved.can_reuse(&[&mut data, &mut tail]));
        data.push(4);
        assert!(!saved.can_reuse(&[&mut data, &mut tail]));
        assert_eq!((data[size - 1], data[size], data[size + room], tail[0]), (1, 3, 4, 2));
    }
    Ok(())
}

#[test]
fn first_publication_keeps_a_bounded_gap_then_expands_on_growth() -> std::io::Result<()> {
    use crate::array::{Array, open, save, save_initial};
    use std::fs::{self, File};
    let path = file("first-publication");
    let mut large = Array::<u8>::filled(7, 4 << 20);
    let mut last = Array::<u8>::filled(9, 10);
    save_initial(&mut [&mut large, &mut last], &File::create(&path)?)?;
    let old = open(&mut [&mut large, &mut last], File::open(&path)?)?;
    fs::remove_file(&path)?;
    large.extend(&vec![8; 512 << 10]);
    assert!(old.can_reuse(&[&mut large, &mut last]));
    large.push(6);
    assert!(!old.can_reuse(&[&mut large, &mut last]));
    save(&mut [&mut large, &mut last], &File::create(&path)?, None)?;
    let new = open(&mut [&mut large, &mut last], File::open(&path)?)?;
    fs::remove_file(path)?;
    assert!(new.places[1][0] - new.places[0][1] >= large.len() as u64 / 2);
    assert_eq!((large[0], large[4 << 20], large[large.len() - 1], last[0]), (7, 8, 6, 9));
    Ok(())
}

#[test]
fn borrowed_parts_share_the_revision_validation_and_settled_receipt() {
    let file = file("parts-receipt");
    std::fs::write(&file, "1\n").unwrap();
    let mut writer = Store::<Numbers>::new(&file).with_sync();
    let first = writer.read_versioned().unwrap().1;
    for parts in [&[][..], &["", " \n"], &["2\n3", "4", "1"], &["2", "3", "4\r5"]] {
        assert!(writer.add_parts_at_with(parts, &first, |_| panic!("invalid parts")).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n");
        assert_eq!(writer.read_versioned().unwrap().1, first);
    }
    let parts = ["", "2\r\n3", " \n", "4", "5\n6\n"];
    let (next, receipt) = writer.add_parts_at_with(&parts, &first, |d| (d.last(), *d.settled)).unwrap();
    assert_eq!(receipt, (6, 6));
    assert!(writer.add_parts_at_with(&["7", "8"], &first, |_| panic!("stale")).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n2\n3\n4\n5\n6\n");
    let mut reader = Store::<Numbers>::new(&file);
    assert_eq!(reader.read_versioned().unwrap().1, next);
    std::fs::remove_file(file).unwrap();
}

#[test]
fn samples_follow_part_boundaries_and_only_publish_on_success() {
    let file = file("part-samples");
    std::fs::write(&file, "1\n").unwrap();
    let mut writer = Store::<Numbers>::new(&file);
    let first = writer.read_versioned().unwrap().1;
    assert!(writer.add_parts_observed(&["2", "1"], &first, |d| d.last(), |_, _| panic!("invalid")).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\n");
    let parts = ["", "2\r\n3", " \n", "4", "5\n6\n", ""];
    let (_, receipt) =
        writer.add_parts_observed(&parts, &first, |d| d.last(), |d, samples| (*d.settled, samples.to_vec())).unwrap();
    assert_eq!(receipt, (6, vec![1, 1, 3, 3, 4, 6, 6]));
    assert!(writer.add_parts_observed(&["7"], &first, |_| panic!("stale"), |_, _| ()).is_err());
    std::fs::remove_file(file).unwrap();
}
