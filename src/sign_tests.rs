use super::*;

#[test]
fn key_and_comment_boundaries_match_unicode_words() {
    for left in ["", " ", "\t", "\u{2003}", "\r\n", "가", "#", "\u{200b}"] {
        for word in ["key", "Key", "keys", "key#", "reuse", "#", ""] {
            for right in ["", "x", " a", "\t나", "\u{a0}김", "\u{200b}", "\n", "가"] {
                let line = format!("{left}{word}{right}");
                let first = line.split_whitespace().next();
                assert_eq!(is_key(&line), first == Some("key"), "{line:?}");
                assert_eq!(is_empty(&line), first.is_none_or(|w| w.starts_with('#')), "{line:?}");
            }
        }
    }
}

#[test]
fn batch_rechecks_key_files_and_registered_keys() {
    let folder = std::env::temp_dir().join(format!("lines-key-recheck-{}", std::process::id()));
    let mut keys = Keys::default();
    let mut batch = Batch::new(Some(&folder));
    let mut above = Sha256::new();
    let mut checks = Vec::new();
    let mut add = |statement: &str, batch: &mut Batch| {
        let signed = keys.sign(batch, statement, |_| Signer::Name("ann"), &above)?;
        let (line, sig) = split(&signed);
        checks.push(keys.add(checks.len() + 1, line, sig, |_| Signer::Name("ann"), &above)?.unwrap());
        above.update(signed.as_bytes());
        above.update(b"\n");
        Ok::<_, String>(())
    };
    add(&key_statement(&folder, "boss").unwrap(), &mut batch).unwrap();
    add(&key_statement(&folder, "ann").unwrap(), &mut batch).unwrap();
    add("one", &mut batch).unwrap();
    add("two", &mut batch).unwrap();
    let path = folder.join("ann");
    let old = folder.join("old");
    fs::rename(&path, &old).unwrap();
    assert!(add("gone", &mut batch).unwrap_err().contains("isn't here"));
    fs::write(&path, "bad").unwrap();
    assert!(add("bad", &mut batch).unwrap_err().contains("isn't a key"));
    fs::remove_file(&path).unwrap();
    let replacement = key_statement(&folder, "ann").unwrap();
    assert!(add("changed", &mut batch).unwrap_err().contains("isn't the one"));
    add(&replacement, &mut batch).unwrap();
    add("new", &mut batch).unwrap();
    fs::rename(old, path).unwrap();
    assert!(add("stale", &mut batch).unwrap_err().contains("isn't the one"));
    verify(&checks).unwrap();
    assert_eq!(checks.len(), 6);
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn one_signature_is_checked_as_in_a_document() {
    let folder = std::env::temp_dir().join(format!("lines-one-signature-{}", std::process::id()));
    let (mut keys, mut batch, mut above) = (Keys::default(), Batch::new(Some(&folder)), Sha256::new());
    let names = ["boss", "ann", "bob"].map(|name| key_statement(&folder, name).unwrap());
    let known = names.each_ref().map(|statement| key_of(statement).unwrap());
    let mut lines = names.to_vec();
    lines.extend(["one", "two", "one"].map(String::from));
    let mut earlier: Vec<(Sha256, String, String)> = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let signer = |_| Signer::Name("ann");
        let signed = keys.sign(&mut batch, line, signer, &above).unwrap().into_owned();
        let (statement, signature) = split(&signed);
        let signature = signature.unwrap();
        let by = if at < 3 { 0 } else { 1 };
        // Every other way: another key, text, signature or place. The document says the same of each.
        let mut tries = vec![(statement.to_string(), signature.to_string())];
        tries.push((format!("{statement} "), signature.into()));
        for (at, _) in signature.char_indices().step_by(9) {
            let other = if &signature[at..=at] == "0" { "1" } else { "0" };
            tries.push((statement.into(), format!("{}{other}{}", &signature[..at], &signature[at + 1..])));
        }
        tries.extend(earlier.iter().map(|(_, _, signature)| (statement.into(), signature.clone())));
        tries.extend(["", "zz", &signature[1..]].map(|wrong| (statement.into(), wrong.into())));
        for (nth, (statement, signature)) in tries.iter().enumerate() {
            let document = Keys::open(&keys.save()).unwrap().add(1, statement, Some(signature), signer, &above);
            let is_right = document.is_ok_and(|check| verify(&[check.unwrap()]).is_ok());
            assert_eq!(is_signed(&known[by].1, &above, statement, signature), is_right, "{statement} {signature}");
            assert_eq!(is_right, nth == 0);
        }
        assert!(!is_signed(&known[2].1, &above, statement, signature));
        for (before, _, _) in &earlier {
            assert!(!is_signed(&known[by].1, before, statement, signature));
        }
        keys.add(at + 1, statement, Some(signature), signer, &above).unwrap();
        earlier.push((above.clone(), statement.into(), signature.into()));
        above.update(signed.as_bytes());
        above.update(b"\n");
    }
    // With a key of small order anybody can write a signature that fits.
    let weak: [u8; 32] = std::array::from_fn(|i| u8::from(i == 0));
    assert!(key_of(&format!("key eve {} 00", to_hex(&weak))).is_err());
    assert!(!is_signed(&weak, &above, "one", &(to_hex(&weak) + &"0".repeat(64))));
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn each_key_is_decompressed_once_however_the_signers_alternate() {
    use crate::tests::POINTS;
    let folder = std::env::temp_dir().join(format!("lines-key-points-{}", std::process::id()));
    let mut batch = Batch::new(Some(&folder));
    let mut above = Sha256::new();
    let who = |line: &str| if line.len().is_multiple_of(2) { Signer::Name("ann") } else { Signer::Name("bob") };
    let add = |keys: &mut Keys, line: &str, batch: &mut Batch, above: &mut Sha256| {
        let signed = keys.sign(batch, line, |_| who(line), above).unwrap();
        let (statement, signature) = split(&signed);
        let check = keys.add(1, statement, signature, |_| who(line), above).unwrap().unwrap();
        verify(std::slice::from_ref(&check)).unwrap();
        above.update(signed.as_bytes());
        check
    };
    let mut keys = Keys::default();
    for name in ["boss", "ann", "bob"] {
        add(&mut keys, &key_statement(&folder, name).unwrap(), &mut batch, &mut above);
    }
    let count = |keys: &mut Keys, batch: &mut Batch, above: &mut Sha256| {
        POINTS.set(0);
        (0..100).for_each(|i| _ = add(keys, &"x".repeat(1 + i % 7), batch, above));
        POINTS.get()
    };
    assert_eq!(count(&mut keys, &mut batch, &mut above), 2);
    assert_eq!(count(&mut keys, &mut batch, &mut above), 0);
    let mut opened = Keys::open(&keys.save()).unwrap();
    assert_eq!(count(&mut opened, &mut batch, &mut above), 2);
    // A new key of the same name takes the place of the old one at once.
    let old = add(&mut keys, "xx", &mut batch, &mut above);
    fs::remove_file(folder.join("ann")).unwrap();
    add(&mut keys, &key_statement(&folder, "ann").unwrap(), &mut batch, &mut above);
    let new = add(&mut keys, "xx", &mut batch, &mut above);
    assert_ne!(old.key, new.key);
    assert!(verify(&[Check { key: old.key, ..new }]).is_err());
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn hex_rejects_invalid_bytes_and_lengths() {
    let data = std::array::from_fn::<_, 256, _>(|i| i as u8);
    let text = to_hex(&data);
    assert_eq!(from_hex(&text), Some(data));
    assert_eq!(from_hex(&text.to_ascii_uppercase()), Some(data));
    for invalid in ["", "0", "000", "0g", "xx", "é", "00\n"] {
        assert_eq!(from_hex::<1>(invalid), None);
    }
}
