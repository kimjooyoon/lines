use super::*;

#[test]
fn a_table_of_events_is_a_language() {
    use crate::events::{By, Event, signer, usage, words};
    let events = [
        Event("pay WHO NAME N [WHO] [HASH]", By::Word(1), "pays"),
        Event("day", By::Admin, "a day"),
        Event("check HEX", By::Nobody, "adds a program"),
    ];
    assert_eq!(usage(&events), "pay WHO NAME N [WHO] [HASH], day, check HEX");
    for (line, count) in [("", 0), ("# day", 0), ("day # x", 1), ("pay a b 1", 4), ("pay a b.c-1 x/y d e/f", 6)] {
        assert_eq!(words(&events, line).map(|words| words.len()), Ok(count), "{line}");
    }
    for (line, wrong) in [
        ("pays a b 1", "no event pays"),
        ("pay a b", "write it as `pay WHO"),
        ("pay a b 1 c d e", "write it as `pay WHO"),
        ("day 2", "write it as `day`"),
        ("pay a/b c 1", "a/b isn't a name"),
        ("pay a b 1 c/d", "c/d isn't a name"),
    ] {
        assert!(words(&events, line).is_err_and(|e| e.starts_with(wrong)), "{line}");
    }
    let signed = |line| match signer(&events, line) {
        Signer::Name(who) => who.to_string(),
        Signer::Admin => "ADMIN".into(),
        Signer::Nobody => "NOBODY".into(),
    };
    let by = ["pay a b 1", "pay", "day", "what a b", "check 00", "", "# pay a"].map(signed);
    assert_eq!(by, ["a", "ADMIN", "ADMIN", "ADMIN", "NOBODY", "NOBODY", "NOBODY"]);
    let mut dice = Dice(1);
    let lines: BTreeSet<String> = (0..200).map(|_| dice.event(&events, &mut |word| word.to_lowercase())).collect();
    assert!(lines.iter().all(|line| words(&events, line).is_ok()), "{lines:?}");
    assert!(lines.contains("day") && lines.iter().any(|line| line.ends_with("who hash")), "{lines:?}");
}

#[test]
fn no_name_looks_like_another_one() {
    for name in ["bob", "Bob-2.x", "김철수"] {
        assert_eq!(events::name(name, 100), Ok(name));
    }
    let others = [
        "b\u{43e}b",
        "\u{1100}\u{1175}\u{11b7}",
        "b\u{f3}b",
        "bo\u{301}b",
        "\u{ff42}ob",
        "bo\u{200b}b",
        "a_b",
        "\u{3163}",
    ];
    for name in others {
        assert!(events::name(name, 100).unwrap_err().contains("can look like these"), "{name}");
    }
}

fn said_before(word: &str, most: usize) -> Result<&str, String> {
    let ok = |c| matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '.' | '가'..='힣');
    if word.len() <= most && word.chars().all(ok) {
        return Ok(word);
    }
    Err(format!(
        "{} isn't a name: use a-z, A-Z, 가-힣, digits, `-` and `.`, at most {most}; other letters can look like these",
        crate::short(word)
    ))
}

pub(super) fn prefix_first(word: &str, most: usize) -> Result<&str, String> {
    let wrong = |b: &u8| b.is_ascii() && !(b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'));
    if word.len() >= 32 && word.as_bytes()[..16].iter().any(wrong) {
        return Err(events::not_a_name(word, most));
    }
    events::name(word, most)
}

#[test]
fn name_errors_are_those_of_the_straightforward_rule_at_every_place() {
    for len in [31, 32, 33, 100, 231, 500, 501] {
        for bad in ["_", " ", "\0", "ᄀ", "а", "é", "가", "힣"] {
            for fill in ["a", "가a", "9.-"] {
                let base: String = fill
                    .chars()
                    .cycle()
                    .scan(0, |n, c| {
                        *n += c.len_utf8();
                        (*n <= len).then_some(c)
                    })
                    .collect();
                let base = format!("{base}{}", "z".repeat(len - base.len()));
                for place in [0, len / 2, len.saturating_sub(bad.len())] {
                    let at = base.floor_char_boundary(place);
                    let end = base.ceil_char_boundary((at + bad.len()).min(len));
                    let tail = len.saturating_sub(at + bad.len()).min(base.len() - end);
                    let word = format!("{}{bad}{}", &base[..at], &base[base.len() - tail..]);
                    for most in [NAME, LONG_NAME] {
                        assert_eq!(events::name(&word, most), said_before(&word, most), "{word:?}");
                        assert_eq!(prefix_first(&word, most), said_before(&word, most), "{word:?}");
                    }
                }
            }
        }
    }
}

fn pays(long: bool, last: Option<&str>) -> String {
    let lines: String = (0..20_000)
        .map(|i| {
            if long == (i % 10 != 0) {
                format!("pay {}{i} {} 5\n", "n".repeat(227), "w".repeat(90))
            } else {
                format!("pay id{i} ann 5\n")
            }
        })
        .collect();
    lines + last.unwrap_or_default()
}

fn replayed<const EARLY: bool>(path: &str) -> Result<(u64, u64), String> {
    let mut store = Store::<Pays<EARLY>>::with_keys(path, "nowhere".into());
    store.read().map(|pays| (*pays.lines, pays.letters))
}

#[test]
fn a_ledger_says_the_same_with_the_names_checked_prefix_first() {
    let path = file("pays-same");
    let bad = format!("pay _{} ann 5\n", "n".repeat(230));
    let korean = format!("pay {}_ 김 5\n", "가".repeat(100));
    for long in [false, true] {
        for last in [None, Some(&bad), Some(&korean)] {
            std::fs::write(&path, pays(long, last.map(|s| s.as_str()))).unwrap();
            let (now, early) = (replayed::<false>(&path), replayed::<true>(&path));
            assert_eq!(now, early);
            assert_eq!(now.is_ok(), last.is_none());
            assert!(now.map_or_else(|error| error.contains("line 20001: "), |said| said.0 == 20_000));
        }
    }
    std::fs::remove_file(path).unwrap();
}

fn middle_and_high(name: &str, mut took: Vec<f64>, unit: &str) {
    took.sort_by(f64::total_cmp);
    println!("measured {name}.median {} {unit}", took[took.len() / 2]);
    println!("measured {name}.p95 {} {unit}", took[took.len() * 95 / 100]);
}

#[test]
#[ignore = "a measurement"]
fn name_cost() {
    let words = [
        ("short.valid", "ann.kim".to_string()),
        ("long.valid", "n".repeat(231)),
        ("korean.valid", "김".repeat(77)),
        ("long.bad_first", format!("_{}", "n".repeat(230))),
        ("long.bad_last", format!("{}_", "n".repeat(230))),
    ];
    for (kind, word) in &words {
        let lines = format!("pay {word} ann 5");
        let mut took: [Vec<f64>; 4] = Default::default();
        for _ in 0..200 {
            for (way, check) in [events::name, prefix_first].into_iter().enumerate() {
                let start = Instant::now();
                for _ in 0..1000 {
                    let _ = std::hint::black_box(check(std::hint::black_box(word), LONG_NAME));
                }
                took[way].push(start.elapsed().as_nanos() as f64 / 1000.0);
            }
            let start = Instant::now();
            for _ in 0..1000 {
                let mut space = [""; 4];
                let line = std::hint::black_box(&lines);
                let events = [Event("pay NAME WHO N", By::Admin, "")];
                let _ = std::hint::black_box(events::words_in(&events, line, &mut space));
            }
            took[2].push(start.elapsed().as_nanos() as f64 / 1000.0);
        }
        let [now, early, words_in, _] = took;
        middle_and_high(&format!("name.{kind}.now"), now, "ns");
        middle_and_high(&format!("name.{kind}.prefix_first"), early, "ns");
        middle_and_high(&format!("name.{kind}.words_in"), words_in, "ns");
    }
    let path = file("pays-cost");
    let bad = format!("pay _{} ann 5\n", "n".repeat(230));
    for (kind, long) in [("mostly_short", false), ("mostly_long", true)] {
        for (end, last) in [("valid", None), ("bad", Some(bad.as_str()))] {
            std::fs::write(&path, pays(long, last)).unwrap();
            let mut took: [Vec<f64>; 2] = Default::default();
            for pair in 0..40 {
                for way in [pair % 2, 1 - pair % 2] {
                    let start = Instant::now();
                    let said = if way == 0 { replayed::<false>(&path) } else { replayed::<true>(&path) };
                    took[way].push(start.elapsed().as_nanos() as f64 / 1000.0);
                    assert_eq!(said.is_ok(), last.is_none());
                }
            }
            let [now, early] = took;
            middle_and_high(&format!("replay.{kind}.{end}.now"), now, "us");
            middle_and_high(&format!("replay.{kind}.{end}.prefix_first"), early, "us");
        }
    }
    std::fs::remove_file(path).unwrap();
}
