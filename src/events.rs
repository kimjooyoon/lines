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
    fn words(&self) -> impl Iterator<Item = &'static str> {
        self.0.split(' ')
    }

    pub fn is_called(&self, name: &str) -> bool {
        self.words().next() == Some(name)
    }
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
    let is_name = |wanted: &str| matches!(wanted.trim_matches(['[', ']']), "NAME" | "WHO");
    let is_right = |word: &str| word.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '.');
    match event.words().zip(&words).find(|(wanted, word)| is_name(wanted) && !is_right(word)) {
        Some((_, word)) => Err(format!("{word} isn't a name: use letters, digits, `-` and `.`")),
        None => Ok(words),
    }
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

/// Some event for a test. `roll` gives a number below another one, and `word` something to write for a word.
pub fn any(events: &[Event], roll: &mut dyn FnMut(u64) -> u64, word: &mut dyn FnMut(&str) -> String) -> String {
    let mut words = events[roll(events.len() as u64) as usize].words();
    let mut line = words.next().unwrap_or_default().to_string();
    for wanted in words {
        if wanted.starts_with('[') && roll(2) == 0 {
            break;
        }
        line += &format!(" {}", word(wanted.trim_matches(['[', ']'])));
    }
    line
}

fn split(line: &str) -> Vec<&str> {
    line.split('#').next().unwrap_or_default().split_whitespace().collect()
}
