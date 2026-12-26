use super::*;

#[test]
fn a_private_text_goes_when_its_line_is_taken_back() {
    let path = file("private-back");
    let private = format!("{path}.private");
    let mut store = Store::<Notes>::with_keys(&path, "nowhere".into()).with_sync();
    store.add("a \"~kept\"").unwrap();
    let before = [&path, &private].map(|file| std::fs::read(file).unwrap());
    FAULT.set(("fstat", 1));
    store.add("b \"~secret\"\nc \"~other\"").unwrap_err();
    assert_eq!([&path, &private].map(|file| std::fs::read(file).unwrap()), before);
    store.add("b \"~secret\"").unwrap();
    assert_eq!(store.read().unwrap().starts.len(), 2);
    [path, private].iter().for_each(|file| std::fs::remove_file(file).unwrap());
}

#[test]
fn a_private_text_that_cannot_be_written_leaves_no_line() {
    let path = file("private-failing");
    std::fs::write(&path, "a \"kept\"\n").unwrap();
    let mut store = Store::<Notes>::with_keys(&path, "nowhere".into());
    let revision = store.read_versioned().unwrap().1;
    std::fs::create_dir(format!("{path}.private")).unwrap();
    let error = store.add("b \"~secret\"").unwrap_err();
    assert!(error.ends_with("nothing was added"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "a \"kept\"\n");
    let (document, now) = store.read_versioned().unwrap();
    assert_eq!((document.starts.len(), now), (1, revision));
    std::fs::remove_dir(format!("{path}.private")).unwrap();
    store.add("b \"~secret\"").unwrap();
    assert_eq!(store.read().unwrap().starts.len(), 2);
    std::fs::remove_file(format!("{path}.private")).unwrap();
    std::fs::remove_file(path).unwrap();
}

#[test]
fn nothing_is_added_if_its_private_text_cant_be_kept() {
    let file = file("unkept");
    std::fs::write(&file, "ann \"one\"\n").unwrap();
    std::fs::create_dir_all(format!("{file}.private")).unwrap();
    let mut store = Store::<Notes>::with_keys(&file, "nowhere".into());
    let error = store.add("ann \"two\"\nann \"~secret\"").unwrap_err();
    assert!(error.ends_with("nothing was added"), "{error}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "ann \"one\"\n");
    std::fs::remove_dir(format!("{file}.private")).unwrap();
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn a_store_with_only_marks_never_tells_a_private_text() {
    let path = file("only-marks");
    let private = format!("{path}.private");
    let open = || Store::<Notes>::with_keys(&path, "nowhere".into());
    let mut guarded = open().with_only_marks();
    for (mut store, text) in [(open(), "one secret"), (open().with_only_marks(), "two secret")] {
        store.add(&format!("a \"~{text}\"")).unwrap();
    }
    guarded.add("b \"~three secret\"").unwrap();
    let log = std::fs::read_to_string(&path).unwrap();
    assert_eq!(NOTES.ask(&mut open(), "all", "").unwrap().matches(" secret").count(), 3, "who has the folder reads it");
    assert_eq!(NOTES.data(&mut open(), "all", "").unwrap().matches(" secret").count(), 3);
    let batch = NOTES.batch(&mut guarded, "all\nall\nbatch all");
    let none = NOTES.data(&mut guarded, "none", "").unwrap_err();
    let marks: Vec<_> = log.split("\"~").skip(1).map(|rest| &rest[..32]).collect();
    for said in [NOTES.data(&mut guarded, "all", "").unwrap(), NOTES.ask(&mut guarded, "all", "").unwrap(), batch] {
        assert!(marks.len() == 3 && marks.iter().all(|mark| said.contains(mark)), "{said}");
        assert!(!said.contains("secret") && !none.contains("secret"), "{said}");
    }
    [path, private].iter().for_each(|file| std::fs::remove_file(file).unwrap());
}

#[test]
fn a_forgotten_text_is_nowhere_and_the_document_holds() {
    let folder = std::path::PathBuf::from(file("forget"));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("notes").to_str().unwrap().to_string();
    let open = || Store::<Notes>::with_keys(&path, folder.join("keys")).with_cache(folder.join("cache"));
    let mut store = open();
    store.key("ann").unwrap();
    let many: String = (0..2000).map(|i| format!("n{i} \"text {i}\"\n")).collect();
    let secret = "Call Ann at 555 0100, ~ any day";
    store.add(&format!("{many}a \"~{secret}\"\nb \"~{secret}\"\nc \"~keep this\"")).unwrap();
    let log = || std::fs::read_to_string(&path).unwrap();
    let marks =
        |log: String| log.lines().filter(|l| l.contains("\"~")).map(|l| l[2..37].to_string()).collect::<Vec<_>>();
    let before = marks(log());
    assert!(
        !log().contains("555 0100") && before.len() == 3 && before[0] != before[1],
        "two marks of one text can't be matched"
    );

    let said = NOTES.ask(&mut open(), "all", "").unwrap();
    assert_eq!(said.matches(secret).count(), 2, "everybody who has the file can read it");
    assert!(NOTES.ask(&mut store, "forget", "Call Ann").is_err(), "a part of a text isn't enough");
    let seal = |text: &str| crate::private::Private::seal(text).map(|(statement, _)| statement.into_owned());
    assert!(seal("c \"Call ~555 0100~ first\"").unwrap_err().contains("only a whole text"));
    let plain = "c \"It takes ~5 or ~6 days\"";
    assert_eq!(seal(plain).unwrap(), plain, "nothing is hidden here");
    let _alone = SAYS.lock();
    assert_eq!(NOTES.batch(&mut store, &format!("forget {secret}")), r#"{"forgot":2}"#);
    for mut store in [store, open()] {
        let said = NOTES.ask(&mut store, "all", "").unwrap();
        assert!(!said.contains("555 0100") && said.contains("keep this") && said.contains(before[0].trim_matches('"')));
        assert_eq!(store.read().unwrap().starts.len(), 2003);
    }
    assert!(!all_files(&folder).contains("555 0100"), "not in the snapshots either");
    std::fs::remove_dir_all(folder.join("cache")).unwrap();
    open().add("d \"more\"").unwrap();
    assert_eq!(marks(log()), before);
    std::fs::remove_dir_all(&folder).unwrap();
}

fn shared(name: &str) -> (std::path::PathBuf, String, impl Fn(&str) -> Store<Notes>) {
    let folder = std::path::PathBuf::from(file(name));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("notes").to_str().unwrap().to_string();
    let (document, keys) = (path.clone(), folder.clone());
    let of = move |who: &str| Store::<Notes>::with_keys(&document, keys.join(who));
    assert!(of("boss").key("boss").unwrap().1);
    for who in ["ann", "bob"] {
        let (statement, _) = of(who).key(who).unwrap();
        of("boss").add(&statement).unwrap();
    }
    (folder, path, of)
}

#[test]
fn only_who_signed_a_text_or_the_admin_can_forget_it() {
    let (folder, path, of) = shared("who");
    let forget = |who: &str, text: &str| NOTES.ask(&mut of(who), "forget", text);
    let refused = |who: &str, text: &str| {
        let before = std::fs::read(format!("{path}.private")).unwrap();
        assert!(forget(who, text).unwrap_err().contains("signed_by_others"), "{who}: {text}");
        assert_eq!(std::fs::read(format!("{path}.private")).unwrap(), before);
    };
    of("ann").add("ann \"~both\"\nann \"~hers\"\nann \"~hers\"\nann \"~old\"\nanybody \"~free\"").unwrap();
    of("bob").add("bob \"~both\"\nbob \"~his\"").unwrap();
    refused("bob", "hers");
    refused("ann", "his");
    refused("nobody", "hers");
    for name in ["ann", "bob", "boss"] {
        of("eve").key(name).unwrap();
    }
    refused("eve", "hers");
    assert_eq!(forget("ann", "hers").unwrap(), "forgot 2");
    assert!(forget("ann", "hers").unwrap_err().contains("no_such_text"));

    assert_eq!(forget("bob", "both").unwrap(), "forgot 1, signed_by_others 1");
    assert_eq!(NOTES.ask(&mut of("bob"), "all", "").unwrap().matches("both").count(), 1);
    refused("bob", "both");
    assert_eq!(forget("boss", "both").unwrap(), "forgot 1");
    assert_eq!(forget("boss", "his").unwrap(), "forgot 1");
    assert_eq!(forget("nobody", "free").unwrap(), "forgot 1");

    let (statement, _) = of("new").key("ann").unwrap();
    of("boss").add(&statement).unwrap();
    refused("ann", "old");
    assert_eq!(forget("new", "old").unwrap(), "forgot 1");
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_forged_line_or_mark_gives_no_right_to_forget_and_takes_none() {
    let (folder, path, of) = shared("forged-marks");
    let forget = |who: &str| NOTES.ask(&mut of(who), "forget", "hers");
    of("ann").add("ann \"~hers\"").unwrap();
    let log = || std::fs::read_to_string(&path).unwrap();
    let right = log();
    let at = right.find("\"~").unwrap() + 2;
    let mark = &right[at..at + 32];
    let line = right.lines().last().unwrap();
    let lines = right.strip_suffix(&format!("{line}\n")).unwrap();
    for wrong in [
        format!("{right}bob \"~{mark}\"\n"),
        format!("{right}{}\n", line.replacen("ann", "bob", 1)),
        format!("{lines}{}\n", line.replacen("ann", "bob", 1)),
        format!("{lines}bob \"~{mark}\"\n{line}\n"),
        format!("{lines}anybody \"~{mark}\"\n{line}\n"),
    ] {
        std::fs::write(&path, &wrong).unwrap();
        assert!(forget("bob").is_err(), "{wrong}");
        assert!(std::fs::read_to_string(format!("{path}.private")).unwrap().contains("hers"), "{wrong}");
    }
    std::fs::write(&path, &right).unwrap();
    of("bob").add(&format!("bob \"see ~{mark}\"\nanybody \"see ~{mark}\"\nbob \"~{mark}\"")).unwrap();
    assert_eq!(log().matches(mark).count(), 3);
    assert!(forget("bob").unwrap_err().contains("signed_by_others"));
    assert_eq!(forget("ann").unwrap(), "forgot 1", "Bob can't keep her from it");
    of("ann").add("ann \"~hers\"").unwrap();
    std::fs::write(&path, lines).unwrap();
    assert_eq!(forget("bob").unwrap(), "forgot 1");
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn without_keys_everybody_can_forget_even_if_the_document_is_wrong() {
    let path = file("no-keys");
    std::fs::write(&path, "").unwrap();
    let mut store = Store::<Notes>::with_keys(&path, "none".into());
    store.add("ann \"~one\"\nbob \"~one\"\nbob \"~two\"").unwrap();
    assert_eq!(NOTES.ask(&mut store, "forget", "one").unwrap(), "forgot 2");
    std::fs::write(&path, b"wrong \xff\n").unwrap();
    assert_eq!(NOTES.ask(&mut store, "forget", "two").unwrap(), "forgot 1");
    std::fs::remove_file(format!("{path}.private")).unwrap();
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn a_private_text_cant_be_changed_and_a_wrong_addition_leaves_none() {
    let path = file("private");
    let private = format!("{path}.private");
    _ = std::fs::remove_file(&private);
    std::fs::write(&path, "").unwrap();
    let open = || Store::<Notes>::with_keys(&path, "none".into());
    for wrong in ["a \"~one\"\nwrong", "a \"~one\" b", "a \"~o\"ne\"", "a \"~\""] {
        assert!(open().add(wrong).is_err(), "{wrong}");
        assert!(std::fs::read_to_string(&private).unwrap_or_default().is_empty(), "{wrong}");
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    open().add(&format!("a \"~{}\"", "long ".repeat(9000))).unwrap();
    assert!(NOTES.ask(&mut open(), "all", "").unwrap().len() < 600, "a private text is as short as others");
    std::fs::remove_file(&private).unwrap();
    std::fs::write(&path, "").unwrap();
    open().add("a \"~yes\"").unwrap();
    let kept = std::fs::read_to_string(&private).unwrap();
    std::fs::write(&private, kept.replace("yes", "no!")).unwrap();
    let said = NOTES.ask(&mut open(), "all", "").unwrap();
    assert!(!said.contains("no!"), "{said}");
    std::fs::remove_file(&private).unwrap();
    assert!(!NOTES.ask(&mut open(), "all", "").unwrap().contains("yes"), "a lost file is all forgotten");
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn agents_that_add_and_forget_at_once_lose_nothing_else() {
    let path = file("at-once");
    std::fs::write(&path, "").unwrap();
    let open = || Store::<Notes>::with_keys(&path, "none".into());
    thread::scope(|scope| {
        for agent in 0..6 {
            scope.spawn(move || {
                for i in 0..40 {
                    open().add(&format!("x \"~{agent} {i}\"")).unwrap();
                    if i % 2 == 0 {
                        assert_eq!(open().forget(&format!("{agent} {i}")), Ok((1, 0)));
                    }
                }
            });
        }
    });
    let said = NOTES.ask(&mut open(), "all", "").unwrap();
    for (agent, i) in (0..6).flat_map(|agent| (0..40).map(move |i| (agent, i))) {
        assert_eq!(said.contains(&format!("\"{agent} {i}\"")), i % 2 == 1, "{agent} {i}");
    }
    std::fs::remove_file(format!("{path}.private")).unwrap();
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn a_line_that_is_too_long_is_read_and_not_added() {
    // In JSON a byte has six at worst.
    assert_eq!(Numbers::LONGEST_LINE, (4 << 20) / 8);
    let folder = std::path::PathBuf::from(file("longest"));
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("notes").to_str().unwrap().to_string();
    let note = |bytes: usize| format!("a \"{}\"", "x".repeat(bytes - 4));
    std::fs::write(&path, note(1001) + "\n").unwrap();
    let open = || Store::<Notes>::with_keys(&path, folder.join("keys"));
    let mut store = open();
    let refused = |store: &mut Store<Notes>, bytes: usize| {
        let (before, now) = (std::fs::read(&path).unwrap(), store.read_versioned().unwrap().1);
        let (long, private) = (note(bytes), format!("b \"~secret\"\n{}", note(bytes)));
        for why in [
            store.add(&long).unwrap_err(),
            store.add(&private).unwrap_err(),
            store.add_if(&long, |_| Ok(())).unwrap_err(),
            store.add_at(&long, &now).unwrap_err(),
            store.add_parts_at_with(&[&note(9), &long], &now, |_| ()).unwrap_err(),
        ] {
            assert!(why.contains("line_too_long: at most 1000 bytes"), "{why}");
        }
        assert!(store.add(&note(bytes).replace('"', "")).unwrap_err().contains("no note"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!std::fs::read_to_string(format!("{path}.private")).unwrap_or_default().contains("secret"));
    };
    refused(&mut store, 1001);
    assert!(store.suppose("all", &note(1001)).is_err() && store.suppose("all", &note(1000)).is_ok());
    store.add(&note(1000)).unwrap();
    assert_eq!(open().read().unwrap().starts.len(), 2);

    // With keys the signature counts too.
    std::fs::write(&path, "").unwrap();
    let mut store = open();
    store.key("ann").unwrap();
    refused(&mut store, 1000 - 130 + 1);
    store.add(&note(1000 - 130)).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap().lines().last().unwrap().len(), 1000);
    assert_eq!(open().read().unwrap().starts.len(), 1);
    std::fs::remove_dir_all(folder).unwrap();
}
