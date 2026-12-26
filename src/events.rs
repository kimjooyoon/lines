use crate::Signer;
use std::borrow::Cow;

pub enum By {
    Admin,
    Nobody,
    Word(usize),
}

pub struct Event(pub &'static str, pub By, pub &'static str);

impl Event {
    pub(crate) fn words(&self) -> impl Iterator<Item = &'static str> {
        self.0.split(' ')
    }

    pub fn is_called(&self, name: &str) -> bool {
        let pattern = self.0.as_bytes();
        matches!(pattern.get(name.len()), None | Some(b' '))
            && pattern.starts_with(name.as_bytes())
            && !name.as_bytes().contains(&b' ')
    }
}

pub const NAME: usize = 100;
pub const LONG_NAME: usize = 500;

pub const NEW_NAME_V1: u8 = 1;

pub fn new_name(word: &str, most: usize) -> bool {
    !word.is_empty()
        && word.len() <= most
        && word.bytes().fold(true, |ok, b| ok & (b.is_ascii_alphanumeric() | (b == b'-') | (b == b'.')))
}

pub fn name(word: &str, most: usize) -> Result<&str, String> {
    let valid = || {
        if word.len() >= 32 && word.is_ascii() {
            return word.bytes().fold(true, |ok, b| ok & (b.is_ascii_alphanumeric() | (b == b'-') | (b == b'.')));
        }
        word.chars().all(|c| matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '.' | '가'..='힣'))
    };
    if word.len() <= most && valid() {
        return Ok(word);
    }
    Err(not_a_name(word, most))
}

#[cold]
pub(crate) fn not_a_name(word: &str, most: usize) -> String {
    format!(
        "{} isn't a name: use a-z, A-Z, 가-힣, digits, `-` and `.`, at most {most}; other letters can look like these",
        crate::short(word)
    )
}

#[cfg(test)]
pub fn words<'a>(events: &[Event], line: &'a str) -> Result<Vec<&'a str>, String> {
    words_in(events, line, &mut []).map(Cow::into_owned)
}

pub fn words_in<'a, 'b>(
    events: &[Event],
    line: &'a str,
    buffer: &'b mut [&'a str],
) -> Result<Cow<'b, [&'a str]>, String> {
    let mut input = split(line);
    let Some(first) = input.next() else { return Ok(Cow::Borrowed(&[])) };
    let Some(event) = events.iter().find(|event| event.is_called(first)) else {
        return Err(format!("no event {first}: {}", usage(events)));
    };
    let input = std::iter::once(first).chain(input);
    let (least, most) =
        event.words().fold((0, 0), |(least, most), w| (least + usize::from(!w.starts_with('[')), most + 1));
    let wrong = || format!("write it as `{}`", event.0);
    let words = if most <= buffer.len() {
        let mut n = 0;
        for word in input {
            if n == most {
                return Err(wrong());
            }
            buffer[n] = word;
            n += 1;
        }
        Cow::Borrowed(&buffer[..n])
    } else {
        Cow::Owned(input.take(most + 1).collect::<Vec<_>>())
    };
    if !(least..=most).contains(&words.len()) {
        return Err(wrong());
    }
    for (wanted, word) in event.words().zip(words.iter()) {
        match wanted.trim_matches(['[', ']']) {
            "NAME" => _ = name(word, LONG_NAME)?,
            "WHO" => _ = name(word, NAME)?,
            _ => {}
        }
    }
    Ok(words)
}

pub fn usage(events: &[Event]) -> String {
    events.iter().map(|event| event.0).collect::<Vec<_>>().join(", ")
}

pub fn signer<'a>(events: &[Event], line: &'a str) -> Signer<'a> {
    let mut words = split(line);
    let Some(first) = words.next() else { return Signer::Nobody };
    match events.iter().find(|event| event.is_called(first)).map(|event| &event.1) {
        Some(By::Nobody) => Signer::Nobody,
        Some(By::Word(0)) => Signer::Name(first),
        Some(By::Word(at)) => words.nth(*at - 1).map_or(Signer::Admin, Signer::Name),
        Some(By::Admin) | None => Signer::Admin,
    }
}

fn split(line: &str) -> std::str::SplitWhitespace<'_> {
    line.split('#').next().unwrap_or_default().split_whitespace()
}

#[test]
fn borrowed_event_words_preserve_arity_errors_and_signer_positions() {
    let events = [
        Event("give NAME WHO [N]", By::Word(2), ""),
        Event("self", By::Word(0), ""),
        Event("long NAME WHO N WHO NAME NAME", By::Word(6), ""),
        Event("note", By::Nobody, ""),
    ];
    let mut space = [""; 4];
    let row = "  give\t김.1\u{2003}나# comment";
    let parsed = words_in(&events, row, &mut space).unwrap();
    assert!(matches!(parsed, Cow::Borrowed(_)));
    assert_eq!(&*parsed, ["give", "김.1", "나"]);
    assert_eq!(signer(&events, row), Signer::Name("나"));
    assert_eq!(signer(&events, "self"), Signer::Name("self"));
    assert_eq!(signer(&events, "give x # nobody"), Signer::Admin);
    assert_eq!(signer(&events, "# empty"), Signer::Nobody);
    assert_eq!(signer(&events, "note"), Signer::Nobody);
    assert_eq!(signer(&events, "unknown"), Signer::Admin);
    let long = "long a b 5 c d e";
    assert!(matches!(words_in(&events, long, &mut space).unwrap(), Cow::Owned(_)));
    assert_eq!(words(&events, long).unwrap(), ["long", "a", "b", "5", "c", "d", "e"]);
    assert_eq!(signer(&events, long), Signer::Name("e"));
    let excess = format!("give ? bad 10 {}", "x ".repeat(100000));
    for line in ["give ?", &excess] {
        assert_eq!(words_in(&events, line, &mut space).unwrap_err(), "write it as `give NAME WHO [N]`");
        assert_eq!(words(&events, line).unwrap_err(), "write it as `give NAME WHO [N]`");
    }
    assert!(words_in(&events, "give ? a", &mut space).unwrap_err().starts_with("? isn't a name"));
}

#[test]
fn event_names_match_whole_verbs_and_signers_count_from_zero() {
    let events = [
        Event("offer NAME WHO", By::Word(2), ""),
        Event("off WHO", By::Word(1), ""),
        Event("officer", By::Word(0), ""),
        Event("가 나", By::Word(1), ""),
    ];
    for event in &events {
        for query in ["", "of", "off", "offer", "offer NAME", "offer NAME WHO", "officer", "가", "가 나", "가나다"]
        {
            assert_eq!(event.is_called(query), event.words().next() == Some(query));
        }
    }
    for sep in [" ", "\t", "\r\n", "\u{b}", "\u{2003}"] {
        let row = format!("{sep}off{sep}김# note");
        assert_eq!(signer(&events, &row), Signer::Name("김"));
        assert_eq!(words(&events, &row).unwrap(), ["off", "김"]);
    }
    assert_eq!(signer(&events, "officer# no argument"), Signer::Name("officer"));
    assert_eq!(signer(&events, "가 나"), Signer::Name("나"));
    assert_eq!(signer(&events, "off # missing"), Signer::Admin);
    assert_eq!(signer(&events, "offer id # missing"), Signer::Admin);
    assert_eq!(signer(&events, "of who"), Signer::Admin);
}

#[test]
fn long_ascii_names_match_the_character_rules_at_each_boundary() {
    for len in [31, 32, 33, NAME, 231, LONG_NAME, LONG_NAME + 1] {
        for index in [0, len / 2, len - 1] {
            for b in 0..=127u8 {
                let mut bytes = vec![b'a'; len];
                bytes[index] = b;
                let word = std::str::from_utf8(&bytes).unwrap();
                for most in [NAME, LONG_NAME] {
                    let valid = len <= most && matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.');
                    assert_eq!(name(word, most).is_ok(), valid, "{len} {index} {b}");
                }
            }
        }
    }
    let prefix = "a".repeat(LONG_NAME - 3);
    for (end, valid) in [("가", true), ("힣", true), ("ᄀ", false), ("а", false), ("가a", false)] {
        assert_eq!(name(&format!("{prefix}{end}"), LONG_NAME).is_ok(), valid);
    }
}

#[test]
fn new_name_admission_does_not_reinterpret_references() {
    assert_eq!(NEW_NAME_V1, 1);
    for most in [NAME, LONG_NAME] {
        assert!(!new_name("", most));
        assert!(name("", most).is_ok());
        for len in [1, 31, 32, 33, most, most + 1] {
            for at in [0, len / 2, len - 1] {
                let mut row = vec![b'a'; len];
                for byte in 0..=127 {
                    row[at] = byte;
                    let s = std::str::from_utf8(&row).unwrap();
                    let allowed = matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.');
                    assert_eq!(new_name(s, most), len <= most && allowed);
                }
            }
        }
        for s in ["A0.-", "007", ".", "-"] {
            assert!(new_name(s, most));
        }
        for s in ["x_y", "x y", "x#y", "a/b", "e\u{301}", "\u{ac00}", "a\u{d7a3}"] {
            assert!(!new_name(s, most));
        }
    }
    assert!(!new_name("A", 0));
    let events = [Event("show NAME WHO", By::Word(2), "")];
    let row = "show \u{ac00}.01 \u{d7a3}# original";
    let mut space = [""; 3];
    let fields = words_in(&events, row, &mut space).unwrap();
    assert_eq!(&*fields, ["show", "\u{ac00}.01", "\u{d7a3}"]);
    assert_eq!(signer(&events, row), Signer::Name("\u{d7a3}"));
    assert!(!new_name(fields[1], LONG_NAME));
    assert!(!new_name(fields[2], NAME));
}
