use super::*;

#[test]
fn prepared_records_keep_their_bytes_and_only_small_allocations_are_reused() {
    let mut log = Log::<String>::default();
    let first = "한글".repeat(50);
    let small = "x".to_owned();
    let large = "a".repeat(8192);
    let groups = ["payer", "project", "maker"];
    log.push("a", groups, &first).unwrap();
    let buffer = log.scratch.as_ptr();
    let b = log.prepare_next(&small).unwrap();
    assert_eq!(b.0.bytes().as_ptr(), buffer);
    assert_eq!(b.0.bytes(), Log::prepare(&small).unwrap().0.bytes());
    let c = log.prepare_next(&large).unwrap();
    assert_eq!(c.0.bytes(), Log::prepare(&large).unwrap().0.bytes());
    log.commit("c", groups, c);
    assert_eq!(log.scratch.capacity(), 0);
    log.commit("b", groups, b);
    assert_eq!(log.scratch.as_ptr(), buffer);
    let d = log.prepare_next(&first).unwrap();
    assert_eq!(d.0.bytes(), Log::prepare(&first).unwrap().0.bytes());
    log.commit("d", groups, d);
    assert_eq!(log.get("a"), Some(first.clone()));
    assert_eq!(log.get("b"), Some(small));
    assert_eq!(log.get("c"), Some(large));
    assert_eq!(log.get("d"), Some(first));
}

#[test]
fn prepared_batch_preserves_postcard_bytes_at_the_inline_boundary() {
    let mut log = Log::<String>::default();
    let mut batch = Vec::new();
    for size in [0, INLINE - 2, INLINE - 1, INLINE, INLINE + 1, 127, 128, 4096] {
        let text = "a".repeat(size);
        let expected = postcard::to_stdvec(&text).unwrap();
        let prepared = Log::prepare(&text).unwrap();
        assert_eq!(prepared.0.bytes(), expected);
        assert_eq!(matches!(prepared.0, Record::Small { .. }), expected.len() <= INLINE);
        batch.push((size.to_string(), text, prepared));
    }
    for (id, text, record) in batch.into_iter().rev() {
        log.commit(&id, ["p", "topic", "m"], record);
        assert_eq!(log.get(&id), Some(text));
    }
    let value = ("한글".repeat(8), 42u64, "b".repeat(100), u64::MAX);
    assert_eq!(Log::prepare(&value).unwrap().0.bytes(), postcard::to_stdvec(&value).unwrap());
}

#[test]
fn staged_receipts_allocate_after_the_last_field_and_survive_spills() {
    let mut log = Log::default();
    for size in (0..=STAGING + 2).chain([255, 4096]) {
        let value = ("x".repeat(size), [1u8; 12]);
        let expected = postcard::to_stdvec(&value).unwrap();
        let prepared = Log::prepare(&value).unwrap();
        assert_eq!(prepared.0.bytes(), expected);
        match &prepared.0 {
            Record::Small { .. } => assert!(expected.len() <= INLINE),
            Record::Large(bytes) if expected.len() <= STAGING => assert_eq!(bytes.capacity(), expected.len()),
            Record::Large(bytes) => assert!(bytes.capacity() <= expected.len() * 3 / 2),
        }
        let key = size.to_string();
        log.commit(&key, ["p", "topic", "m"], prepared);
        assert_eq!(log.get(&key), Some(value));
    }
    let many = vec![u64::MAX; 1024];
    assert_eq!(Log::prepare(&many).unwrap().0.bytes(), postcard::to_stdvec(&many).unwrap());
}

#[cfg(test)]
struct Text(Option<String>);

#[cfg(test)]
impl Serialize for Text {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        let text = self.0.as_ref().ok_or_else(|| serde::ser::Error::custom("no text"))?;
        text.serialize(to)
    }
}

#[cfg(test)]
impl<'a> serde::Deserialize<'a> for Text {
    fn deserialize<D: serde::Deserializer<'a>>(from: D) -> Result<Self, D::Error> {
        String::deserialize(from).map(|text| Text(Some(text)))
    }
}

#[test]
fn a_shared_batch_leaves_the_bytes_and_history_of_single_preparations() {
    let path = std::env::temp_dir().join(format!("batch-{}", std::process::id()));
    let saved = |log: &mut Log<Text>| {
        crate::array::save(&mut log.parts(), &std::fs::File::create(&path).unwrap(), None).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        bytes
    };
    let sizes = [0, 1, 28, 29, 30, 31, 125, 126, 127, 128, 4095, 4096, 4097, 20_000];
    let things: Vec<Text> =
        (0..200).map(|i| Text(Some(format!("{}", i % 3).repeat(sizes[i * 5 % sizes.len()])))).collect();
    let groups = |i: usize| ["payer", ["a", "b"][i % 2], if i.is_multiple_of(7) { "p" } else { "q" }];
    let (mut one, mut shared) = (Log::<Text>::default(), Log::<Text>::default());
    let mut batch = Batch::with_capacity(things.len());
    things.iter().for_each(|thing| batch.push(thing).unwrap());
    let mut ready = batch.ready(things.len()).unwrap();
    for (i, thing) in things.iter().enumerate() {
        let key = format!("k{i}");
        assert_eq!(ready.left(), things.len() - i);
        if i.is_multiple_of(2) {
            one.commit(&key, groups(i), Log::prepare(thing).unwrap());
            shared.commit_next(&key, groups(i), &mut ready);
        } else {
            let kind = i / 2 % 3;
            let before = one.commit_with_history(&key, groups(i), Log::prepare(thing).unwrap(), kind);
            let now = shared.commit_next_with_history(&key, groups(i), &mut ready, kind);
            assert_eq!(std::mem::discriminant(&before), std::mem::discriminant(&now), "{i}");
            assert!(match (before, now) {
                (Prior::One(before), Prior::One(now)) => before.0 == now.0,
                _ => true,
            });
        }
    }
    assert_eq!(ready.left(), 0);
    assert_eq!(saved(&mut one), saved(&mut shared));
    for (i, thing) in things.iter().enumerate() {
        assert_eq!(shared.get(&format!("k{i}")).unwrap().0, thing.0);
    }
    assert!(shared.all().map(|(key, _)| key).eq((0..things.len()).map(|i| format!("k{i}"))));
    for (kind, name) in [(0, "payer"), (1, "a"), (1, "b"), (2, "p"), (2, "q")] {
        let newest_first = (0..things.len()).rev().filter(|&i| groups(i)[kind] == name);
        assert!(shared.of(kind, name).map(|(key, _)| key).eq(newest_first.map(|i| format!("k{i}"))));
    }
}

#[test]
fn a_batch_that_fails_or_is_short_gives_nothing() {
    for fails in [0, 2, 4] {
        let mut batch = Batch::<Text>::default();
        let mut pushed = (0..5).map(|i| batch.push(&Text((i != fails).then(|| "x".repeat(40)))).is_ok());
        assert!((0..5).all(|i| pushed.next() == Some(i < fails)), "{fails}");
        assert!(batch.ready(fails).is_err());
    }
    let mut short = Batch::<Text>::default();
    short.push(&Text(Some("x".into()))).unwrap();
    assert!(short.ready(2).is_err());
    assert_eq!(Batch::<Text>::default().ready(0).unwrap().left(), 0);
    let mut nothing = Batch::<()>::default();
    let mut log = Log::<()>::default();
    (0..3).for_each(|_| nothing.push(&()).unwrap());
    let mut ready = nothing.ready(3).unwrap();
    for key in ["a", "b", "c"] {
        log.commit_next(key, ["g", "g", "g"], &mut ready);
    }
    assert_eq!((ready.left(), log.get("c"), log.of(0, "g").count()), (0, Some(()), 3));
}
