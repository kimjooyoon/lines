use super::*;

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Stale(SystemTime),
    Scan(std::cmp::Reverse<SystemTime>),
    Reused(SystemTime),
}

fn priority(used: SystemTime, cutoff: SystemTime, now: SystemTime) -> Priority {
    let age = now.duration_since(used).unwrap_or_default();
    if age > Duration::from_secs(60) {
        Priority::Stale(used)
    } else if used > cutoff {
        Priority::Reused(used)
    } else {
        Priority::Scan(std::cmp::Reverse(used))
    }
}

fn scanning(
    mut used: impl ExactSizeIterator<Item = SystemTime> + DoubleEndedIterator,
    written: SystemTime,
    last: SystemTime,
) -> bool {
    let count = used.len();
    let Some(tail) = used.next_back() else { return false };
    let seen = used.filter(|&t| t > written).count() + usize::from(tail > written);
    seen > count / 2 || (seen == 1 && tail > last && last > written)
}

pub(crate) fn order<T: Ord>(all: &mut [(SystemTime, SystemTime, u64, T)], now: SystemTime) {
    all.sort();
    if all.len() > 2 {
        let end = all.len() - 2;
        let (written, last, ..) = all[end];
        let candidates = &mut all[..end];
        let scan = now.duration_since(written).is_ok_and(|age| age <= Duration::from_secs(60))
            && scanning(candidates.iter().map(|entry| entry.1), written, last);
        let cutoff = if scan { now } else { written };
        candidates.sort_by_key(|entry| priority(entry.1, cutoff, now));
    }
}

pub(crate) fn keeps(kept: usize, length: u64, left: u64) -> bool {
    kept < KEPT && (kept < 2 || length <= left)
}

fn keep_note<const PROTECTED: usize>(index: usize, bytes: u64, extra: &mut u64) -> bool {
    if index < PROTECTED {
        return true;
    }
    let cost = bytes.max(4096);
    if cost > *extra {
        return false;
    }
    *extra -= cost;
    true
}

fn abandoned(draft: &Path) -> bool {
    let written = fs::metadata(draft).and_then(|about| about.modified());
    let old = written.is_ok_and(|at| at.elapsed().is_ok_and(|age| age > Duration::from_secs(60)));
    let name = draft.file_stem().and_then(|name| name.to_str());
    let owner = name.and_then(|name| name.rsplit('.').next()?.split('-').next()?.parse().ok());
    old && owner.is_none_or(|owner: libc::pid_t| {
        owner <= 0 || unsafe { libc::kill(owner, 0) } != 0 && Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    })
}

/// Removes a lock only while holding it, so nobody else does. Those who open it before it is gone
/// see that in [`locked`].
fn remove_unheld(lock: &Path) {
    if let Ok(file) = File::open(lock)
        && file.try_lock().is_ok()
        && file.metadata().is_ok_and(|about| about.nlink() > 0)
    {
        _ = fs::remove_file(lock);
    }
}

pub(crate) fn tidy(folder: &Path, limit: u64) -> Result<()> {
    trim::<NOTES>(folder, limit)
}

pub(super) fn trim<const PROTECTED: usize>(folder: &Path, limit: u64) -> Result<()> {
    let files: Vec<PathBuf> = fs::read_dir(folder)?.flatten().map(|entry| entry.path()).collect();
    let newest = |ends: &[&str], prefer_reads: bool| {
        let is_one = |path: &&PathBuf| path.extension().is_some_and(|there| ends.iter().any(|end| there == *end));
        let mut all: Vec<_> = files
            .iter()
            .filter(is_one)
            .filter_map(|path| {
                let meta = fs::metadata(path).ok()?;
                let written = meta.modified().ok()?;
                let used = if prefer_reads { meta.accessed().unwrap_or(written).max(written) } else { written };
                Some((written, used, meta.blocks() * 512, path.as_path()))
            })
            .collect();
        if prefer_reads {
            order(&mut all, SystemTime::now());
        } else {
            all.sort();
        }
        all.into_iter().rev()
    };
    for draft in files.iter().filter(|path| path.extension().is_some_and(|end| end == "draft")) {
        if abandoned(draft) {
            _ = fs::remove_file(draft);
        }
    }
    let (mut bytes, mut kept) = (0u64, 0);
    for (_, _, length, path) in newest(&["lines"], true) {
        if !keeps(kept, length, limit.saturating_sub(bytes)) {
            _ = fs::remove_file(path);
            _ = fs::remove_file(path.with_extension("start"));
        } else {
            bytes = bytes.saturating_add(length);
            kept += 1;
        }
    }
    let mut extra = limit.min(BYTES) / 16;
    // Not waited for: while notes are being written, a later tidy removes them.
    let mut no_writer = None;
    for (index, (written, _, length, path)) in newest(&["note", "lock"], false).enumerate() {
        if keep_note::<PROTECTED>(index, length, &mut extra) {
            continue;
        }
        if path.extension().is_some_and(|end| end == "lock") {
            remove_unheld(path);
        } else if no_writer
            .get_or_insert_with(|| File::open(folder).ok().filter(|folder| folder.try_lock().is_ok()))
            .is_some()
            && fs::metadata(path).and_then(|about| about.modified()).is_ok_and(|now| now == written)
        {
            _ = fs::remove_file(path);
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn tidy_removes_only_old_drafts_of_dead_processes() {
    let folder = std::env::temp_dir().join(format!("drafts-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let mut gone = std::process::Command::new("true").spawn().unwrap();
    gone.wait().unwrap();
    let draft = |name: &str, pid: u32, age: u64| {
        let path = folder.join(format!("{name}{pid}-ThreadId({age}).draft"));
        let file = File::create(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(age)).unwrap();
        path
    };
    let (own, dead) = (std::process::id(), gone.id());
    for name in ["", "hash."] {
        let kept = [draft(name, own, 3600), draft(name, dead, 1)];
        let stale = draft(name, dead, 3600);
        tidy(&folder, 0).unwrap();
        assert!(kept.iter().all(|path| path.exists()), "a draft that may be in use was removed");
        assert!(!stale.exists());
    }
    let note = folder.join("left.note");
    let left = note.with_extension(format!("{own}-{:?}.draft", std::thread::current().id()));
    fs::write(&left, "half").unwrap();
    assert!(replace(&note, b"whole").is_some(), "a left draft of this name blocked the write");
    assert_eq!(fs::read(note).unwrap(), b"whole");
    fs::remove_dir_all(folder).unwrap();
}

#[cfg(test)]
#[test]
fn old_snapshots_make_room() {
    let folder = std::env::temp_dir().join(format!("tidy-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    for n in 0..5 {
        let file = File::create(folder.join(format!("{n}.lines"))).unwrap();
        (&file).write_all(&[1; 1 << 14]).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(n)).unwrap();
    }
    let left = |limit| {
        trim::<3>(&folder, limit).unwrap();
        let mut names: Vec<_> = fs::read_dir(&folder).unwrap().map(|file| file.unwrap().file_name()).collect();
        names.sort();
        names
    };
    assert_eq!(left(5 << 14).len(), 5);
    assert_eq!(left((4 << 14) - 1), ["2.lines", "3.lines", "4.lines"]);
    assert_eq!(left(0), ["3.lines", "4.lines"]);
    for (seconds, name) in ["d", "a", "c", "b"].into_iter().enumerate() {
        let file = File::create(folder.join(name).with_extension("note")).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds as u64)).unwrap();
    }
    tidy(&folder, 0).unwrap();
    assert!(folder.join("d.note").exists());
    assert_eq!(left(16 * 4096), ["3.lines", "4.lines", "a.note", "b.note", "c.note", "d.note"]);
    assert_eq!(left(0), ["3.lines", "4.lines", "a.note", "b.note", "c.note"]);
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn recent_reads_survive_a_scan_without_displacing_the_two_latest_writes() -> Result<()> {
    use std::fs::FileTimes;
    let folder = std::env::temp_dir().join(format!("recent-{}", std::process::id()));
    fs::create_dir_all(&folder)?;
    let time = |s| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
    let mut limit = 0;
    for i in 0..5 {
        let file = File::create(folder.join(format!("{i}.lines")))?;
        (&file).write_all(&[1; 16384])?;
        let read = if i == 0 { 10 } else { i };
        file.set_times(FileTimes::new().set_modified(time(i)).set_accessed(time(read)))?;
        if matches!(i, 0 | 3 | 4) {
            limit += file.metadata()?.blocks() * 512;
        }
    }
    tidy(&folder, limit)?;
    for i in 0..5 {
        assert_eq!(folder.join(format!("{i}.lines")).exists(), matches!(i, 0 | 3 | 4));
    }
    fs::remove_dir_all(folder)
}

#[test]
fn a_second_pass_reuses_the_start_of_a_scan_then_old_entries_age_out() -> Result<()> {
    use std::fs::FileTimes;
    let folder = std::env::temp_dir().join(format!("scan-{}", std::process::id()));
    fs::create_dir_all(&folder)?;
    let now = SystemTime::now();
    let time = |s| now - Duration::from_secs(s);
    let path = |i| folder.join(format!("{i}.lines"));
    let mut limit = 0;
    for i in 0..9 {
        let file = File::create(path(i))?;
        (&file).write_all(&[1; 16384])?;
        let stamp = time(10 - i);
        file.set_times(FileTimes::new().set_modified(stamp).set_accessed(stamp))?;
        if i < 8 {
            limit += file.metadata()?.blocks() * 512;
        }
    }
    tidy(&folder, limit)?;
    for i in 0..9 {
        assert_eq!(path(i).exists(), i != 6);
    }
    assert!(priority(time(61), time(2), now) < priority(time(3), time(2), now));
    assert!(priority(time(1), time(2), now) > priority(time(5), time(2), now));
    fs::remove_dir_all(folder)
}

#[test]
fn a_rejected_large_snapshot_does_not_consume_the_remaining_space() -> Result<()> {
    use std::fs::FileTimes;
    let folder = std::env::temp_dir().join(format!("leftover-{}", std::process::id()));
    fs::create_dir_all(&folder)?;
    let path = |i| folder.join(format!("{i}.lines"));
    let mut limit = 0;
    for i in 0..4 {
        let file = File::create(path(i))?;
        (&file).write_all(&vec![1; if i == 1 { 1 << 18 } else { 1 << 14 }])?;
        let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(i);
        file.set_times(FileTimes::new().set_modified(stamp).set_accessed(stamp))?;
        if i != 1 {
            limit += file.metadata()?.blocks() * 512;
        }
    }
    fs::write(path(1).with_extension("start"), "marker")?;
    tidy(&folder, limit)?;
    assert!(path(0).exists() && path(2).exists() && path(3).exists());
    assert!(!path(1).exists() && !path(1).with_extension("start").exists());
    fs::remove_dir_all(folder)
}

#[test]
fn repeated_passes_and_isolated_reads_use_different_eviction_orders() {
    let time = |s| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
    let scan = |times: &[u64], last| scanning(times.iter().copied().map(time), time(10), time(last));
    assert!(scan(&[11, 12, 13, 14, 15, 16, 7], 11));
    assert!(scan(&[1, 2, 3, 4, 5, 6, 12], 11));
    assert!(!scan(&[1, 2, 3, 4, 5, 6, 11], 11));
    assert!(!scan(&[14, 15, 3, 4, 5, 6, 7], 11));
    assert!(scan(&[13, 15, 14, 12, 5, 6, 7], 11));
    assert!(!scan(&[1, 2, 3, 4, 5, 6, 7], 10));
}

#[test]
fn extra_delivery_history_obeys_both_limits() {
    let mut extra = 8192;
    assert!(keep_note::<NOTES>(NOTES - 1, u64::MAX, &mut extra));
    assert!(!keep_note::<NOTES>(NOTES, 8193, &mut extra));
    assert!(keep_note::<NOTES>(NOTES + 1, 0, &mut extra));
    assert_eq!(extra, 4096);
    assert!(keep_note::<NOTES>(NOTES + 2, 4096, &mut extra));
    assert!(!keep_note::<NOTES>(NOTES + 3, 1, &mut extra));
    let mut budget = BYTES / 16;
    for index in NOTES..NOTES + 4096 {
        assert!(keep_note::<NOTES>(index, 0, &mut budget));
    }
    assert!(!keep_note::<NOTES>(NOTES + 4096, 0, &mut budget));
}
