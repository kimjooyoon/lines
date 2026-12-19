//! The events of a language as a table: how each is written, who signs it, and what it does. What reads a line, says how
//! it should be, and finds its signer follows from that, and so do random lines for tests. A new event is one new line.

use crate::Signer;

/// Who signs an event.
pub enum By {
    Admin,
    Nobody,
    /// The one named by this word. The event's own name is word 0.
    Word(usize),
}

/// How it is written, like `offer NAME WHO N [WHO]`, who signs it, and what it does. `NAME` and `WHO` are names.
pub struct Event(pub &'static str, pub By, pub &'static str);

impl Event {
    pub(crate) fn words(&self) -> impl Iterator<Item = &'static str> {
        self.0.split(' ')
    }

    pub fn is_called(&self, name: &str) -> bool {
        self.words().next() == Some(name)
    }
}

/// A name of somebody or something is at most this long, and one that is put together from others is at most as long as
/// [`LONG_NAME`]. Whoever is told about it reads all of it.
pub const NAME: usize = 100;
pub const LONG_NAME: usize = 500;

/// Letters, digits, dashes and dots, and no more than `most`. The letters are few, since others look like these: whoever
/// has the name `bob` with a Cyrillic letter in it could sell as `bob`, and `김` can also be written with three signs.
pub fn name(word: &str, most: usize) -> Result<&str, String> {
    if word.len() <= most
        && word.chars().all(|c| matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '.' | '가'..='힣'))
    {
        return Ok(word);
    }
    Err(format!(
        "{} isn't a name: use a-z, A-Z, 가-힣, digits, `-` and `.`, at most {most}; other letters can look like these",
        crate::short(word)
    ))
}

/// The words of a line, without its comment. They are as many as the event wants, and the names are names.
pub fn words<'a>(events: &[Event], line: &'a str) -> Result<Vec<&'a str>, String> {
    let words = split(line);
    let Some(first) = words.first() else { return Ok(words) };
    let Some(event) = events.iter().find(|event| event.is_called(first)) else {
        return Err(format!("no event {first}: {}", usage(events)));
    };
    let (least, most) = (event.words().filter(|word| !word.starts_with('[')).count(), event.words().count());
    if !(least..=most).contains(&words.len()) {
        return Err(format!("write it as `{}`", event.0));
    }
    for (wanted, word) in event.words().zip(&words) {
        match wanted.trim_matches(['[', ']']) {
            "NAME" => _ = name(word, LONG_NAME)?,
            "WHO" => _ = name(word, NAME)?,
            _ => {}
        }
    }
    Ok(words)
}

/// All events in one line.
pub fn usage(events: &[Event]) -> String {
    events.iter().map(|event| event.0).collect::<Vec<_>>().join(", ")
}

/// For [`Document::signer`](crate::Document::signer).
pub fn signer<'a>(events: &[Event], line: &'a str) -> Signer<'a> {
    let words = split(line);
    let Some(first) = words.first() else { return Signer::Nobody };
    match events.iter().find(|event| event.is_called(first)).map(|event| &event.1) {
        Some(By::Nobody) => Signer::Nobody,
        Some(By::Word(at)) => words.get(*at).map_or(Signer::Admin, |who| Signer::Name(who)),
        Some(By::Admin) | None => Signer::Admin,
    }
}

fn split(line: &str) -> Vec<&str> {
    line.split('#').next().unwrap_or_default().split_whitespace().collect()
}
