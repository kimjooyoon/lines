use super::*;

#[test]
fn signed_lines_cant_be_forged_moved_or_copied() {
    let (file, folder, mut store) = signed("forged");
    for number in [2, 5, 7, 13, 20] {
        store.add(&number.to_string()).unwrap();
    }
    assert_eq!(TOOL.ask(&mut store, "state", "").unwrap(), "20 5");
    let text = std::fs::read_to_string(&file).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let refused = |lines: &[&str], why: &str| {
        std::fs::write(&file, lines.join("\n") + "\n").unwrap();
        assert!(Store::<Numbers>::with_keys(&file, folder.clone()).read().is_err(), "{why}");
    };
    for at in 0..lines.len() {
        if at + 1 < lines.len() {
            refused(&[&lines[..at], &lines[at + 1..]].concat(), "a line is gone");
            let mut swapped = lines.clone();
            swapped.swap(at, at + 1);
            refused(&swapped, "lines have changed places");
        }
        let mut changed = lines.clone();
        let other = lines[at].replacen(|c: char| c.is_ascii_digit(), "9", 1);
        if other != lines[at] {
            changed[at] = &other;
            refused(&changed, "a digit is changed");
        }
        changed[at] = sign::split(lines[at]).0;
        if changed[at] != lines[at] {
            refused(&changed, "a signature is gone");
        }
        changed[at] = "# nothing";
        refused(&changed[..lines.len()], "a line is replaced");
    }
    refused(&[&lines[..], &["21"]].concat(), "nobody signed");
    let borrowed = format!("21 ~{}", sign::split(lines[3]).1.unwrap());
    refused(&[&lines[..], &[&borrowed]].concat(), "a signature of another line");
    let other = self::file("other");
    let mut second = Store::<Numbers>::with_keys(&other, folder.clone());
    second.key("boss").unwrap();
    let start = std::fs::read_to_string(&other).unwrap();
    refused(&[&[start.trim_end()], &lines[1..]].concat(), "lines of another document");
    std::fs::remove_file(other).unwrap();
    clean(&file, &folder);
}

#[test]
fn defaults_no_longer_enroll_or_sign_but_read_the_exact_old_bytes() {
    let (file, folder, mut fixture) = signed("archive");
    fixture.add("2").unwrap();
    let bytes = std::fs::read(&file).unwrap();
    for mut view in [Store::<Numbers>::new(&file), Store::with_keys(&file, folder.clone()).without_signing()] {
        let rev = view.read_versioned().unwrap().1;
        assert_eq!(view.key("new").unwrap_err(), sign::HOLD);
        assert!(!folder.join("new").exists());
        assert_eq!(view.add("5").unwrap_err(), sign::HOLD);
        assert_eq!(view.add_at("5", &rev).unwrap_err(), sign::HOLD);
        view.reopen();
        assert_eq!(view.read_versioned().unwrap().1, rev);
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
    }
    let (statement, _) = fixture.key("ann").unwrap();
    let other = format!("{file}-empty");
    let mut empty = Store::<Numbers>::new(&other);
    assert_eq!(empty.add(&statement).unwrap_err(), sign::HOLD);
    assert_eq!(std::fs::metadata(&other).unwrap().len(), 0);
    empty.add("3").unwrap();
    assert_eq!(std::fs::read_to_string(&other).unwrap(), "3\n");
    std::fs::remove_file(other).unwrap();
    clean(&file, &folder);
}

#[test]
fn nobody_can_sign_for_another() {
    let (file, folder, mut store) = signed("other-keys");
    let eve = folder.join("eve");
    let mut thief = Store::<Numbers>::with_keys(&file, eve.clone());
    assert!(thief.add("5").unwrap_err().contains("isn't here"));
    let (statement, _) = thief.key("ann").unwrap();
    assert!(thief.add("5").unwrap_err().contains("isn't the one"));
    assert!(thief.add(&statement).is_err(), "only the admin adds keys");
    let (statement, _) = thief.key("boss").unwrap();
    assert!(thief.add(&statement).is_err());
    thief.add("13").unwrap();
    store.add("15").unwrap();
    store.add(&thief.key("ann").unwrap().0).unwrap();
    assert!(store.add("17").is_err());
    thief.add("17").unwrap();
    assert_eq!(TOOL.ask(&mut store, "state", "").unwrap(), "17 3");
    clean(&file, &folder);
}

#[test]
fn keys_come_first_or_never() {
    let (file, folder) = (file("late"), std::path::PathBuf::from(file("late-keys")));
    std::fs::write(&file, "5\n").unwrap();
    let mut store = Store::<Numbers>::with_keys(&file, folder.clone());
    let (statement, added) = store.key("boss").unwrap();
    assert!(!added && store.add(&statement).is_err());
    store.add("6").unwrap();
    for name in ["../boss", ".boss", "", "a/b", "a b"] {
        assert!(store.key(name).is_err(), "{name}");
    }
    let secret = std::fs::metadata(folder.join("boss")).unwrap();
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&secret.permissions()) & 0o777, 0o600);
    std::fs::write(folder.join("boss"), "broken").unwrap();
    assert!(store.key("boss").is_err());
    clean(&file, &folder);
}

#[test]
fn many_signatures_are_verified_and_one_wrong_one_is_found() {
    let (file, folder, mut store) = signed("many");
    let numbers: Vec<String> = (0..5_000).map(|i| (2 * i + 101).to_string()).collect();
    assert_eq!(store.add(&numbers.join("\n")).unwrap(), 5_000);
    let start = std::time::Instant::now();
    assert_eq!(TOOL.ask(&mut Store::with_keys(&file, folder.clone()), "state", "").unwrap(), "10099 5000");
    eprintln!("5000 signatures: {:?}", start.elapsed());
    let text = std::fs::read_to_string(&file).unwrap();
    let at = text.rfind("~").unwrap() + 1;
    let digit = if text.as_bytes()[at] == b'0' { "1" } else { "0" };
    std::fs::write(&file, format!("{}{digit}{}", &text[..at], &text[at + 1..])).unwrap();
    let error = Store::<Numbers>::with_keys(&file, folder.clone()).read().map(|_| ()).unwrap_err();
    assert!(error.contains("line 5002"), "{error}");
    clean(&file, &folder);
}

#[test]
fn a_wrong_signature_is_found_wherever_it_is() {
    let (file, folder, mut store) = signed("places");
    let lines: Vec<String> = (0..2 * CHECKS as u64 + 10).map(|i| (2 * i + 101).to_string()).collect();
    store.add(&lines.join("\n")).unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    let count = text.lines().count();
    for number in [3, CHECKS - 1, CHECKS, CHECKS + 1, CHECKS + 2, CHECKS + 3, 2 * CHECKS + 1, count] {
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        let last = lines[number - 1].pop().unwrap();
        lines[number - 1].push(if last == '0' { '1' } else { '0' });
        std::fs::write(&file, lines.join("\n") + "\n").unwrap();
        let open = || Store::<Numbers>::with_keys(&file, folder.clone()).with_cache(folder.join("cache"));
        for _ in 0..2 {
            let error = open().read().map(|_| ()).unwrap_err();
            assert!(error.contains(&format!("line {number}")), "{number}: {error}");
        }
    }
    clean(&file, &folder);
}

#[test]
fn a_line_without_an_end_is_none() {
    let (file, folder, mut store) = signed("cut");
    store.add("101").unwrap();
    let start = std::fs::read_to_string(&file).unwrap();
    store.add("102").unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    let open = || Store::<Numbers>::with_keys(&file, folder.clone()).with_cache(folder.join("cache"));
    for length in start.len()..text.len() {
        std::fs::write(&file, &text[..length]).unwrap();
        assert_eq!(open().read().unwrap().last(), 101, "{length}");
        let mut next = open();
        next.add("102").unwrap();
        assert_eq!(next.read().unwrap().last(), 102);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text, "{length}");
    }
    std::fs::write(&file, [text.as_bytes(), &[0, 255, 0]].concat()).unwrap();
    let mut kept = open();
    kept.add("103\n105").unwrap();
    assert!(std::fs::read_to_string(&file).unwrap().starts_with(&text));
    let before = TAKEN_IN.get();
    assert_eq!(kept.read().unwrap().last(), 105);
    assert_eq!(TAKEN_IN.get(), before, "it knows what it added");
    assert_eq!(open().read().unwrap().last(), 105);
    let now = std::fs::read_to_string(&file).unwrap() + "106";
    std::fs::write(&file, &now).unwrap();
    let supposed = open().suppose("state", "\n107\n 109\n").unwrap();
    assert_eq!((supposed.last(), *supposed.settled), (109, supposed.all.len()));
    let error = open().suppose("state", "107\n1").map(|_| ()).unwrap_err();
    assert_eq!(error, "statement 2: too small");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), now);
    clean(&file, &folder);
}

#[test]
fn signed_documents_go_on_from_a_snapshot() {
    let (file, folder, mut store) = signed("signed-cache");
    let cache = folder.join("cache");
    let lines: Vec<String> = (1..5000).map(|i| (2 * i + 1).to_string()).filter(|n| n != "13").collect();
    store.add(&lines.join("\n")).unwrap();
    let open = || Store::<Numbers>::with_keys(&file, folder.clone()).with_cache(cache.clone());
    assert_eq!(open().read().unwrap().last(), 9999);
    open().add("10001").unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, format!("{text}10003 ~{}\n", "0".repeat(128))).unwrap();
    assert!(open().read().is_err());
    std::fs::write(&file, &text).unwrap();
    assert_eq!(Store::<Numbers>::with_keys(&file, folder.clone()).read().unwrap().last(), 10001);
    clean(&file, &folder);
}

#[test]
fn hex_preserves_every_byte_and_leading_zero() {
    let bytes: Vec<u8> = (0..=255).collect();
    let expected: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(crate::to_hex(&[]), "");
    assert_eq!(crate::to_hex(&bytes), expected);
    assert_eq!(crate::sign::from_hex::<256>(&expected).unwrap().as_slice(), bytes);
}

#[test]
fn appended_line_endings_and_replayed_revisions_match_across_signer_changes() {
    let (file, folder, mut store) = signed("line-endings");
    let prefix = std::fs::read(&file).unwrap();
    let start = store.read_versioned().unwrap().1;
    let batch = "2\r\n5\n \n13\r\n14\n19";
    let revision = store.add_at(batch, &start).unwrap();
    let bytes = std::fs::read(&file).unwrap();
    let suffix = std::str::from_utf8(&bytes[prefix.len()..]).unwrap();
    assert_eq!(suffix.lines().count(), 5);
    assert_eq!(suffix.lines().nth(2), Some("13"));
    assert!(suffix.ends_with('\n') && !suffix.contains('\r'));
    let mut replay = Store::<Numbers>::with_keys(&file, folder.clone());
    assert_eq!(replay.read_versioned().unwrap().1, revision);
    std::fs::write(&file, &prefix).unwrap();
    let mut one = Store::<Numbers>::with_keys(&file, folder.clone());
    for line in ["2", "5", "13", "14", "19"] {
        one.add(line).unwrap();
    }
    assert_eq!(one.read_versioned().unwrap().1, revision);
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    clean(&file, &folder);
}

#[test]
fn appending_after_crlf_keeps_the_exact_prefix_and_the_last_unterminated_input() {
    let file = file("mixed-newlines");
    std::fs::write(&file, "1\r\n2\r\n").unwrap();
    let mut store = Store::<Numbers>::new(&file);
    assert_eq!(store.add("3\r\n\n4\n5").unwrap(), 3);
    let (_, rev) = store.read_versioned().unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\r\n2\r\n3\n4\n5\n");
    store.reopen();
    assert_eq!(store.read_versioned().unwrap().1, rev);
    assert!(store.add_at("6\n7\r8", &rev).is_err());
    assert_eq!(store.read_versioned().unwrap().1, rev);
    std::fs::remove_file(file).unwrap();
}
