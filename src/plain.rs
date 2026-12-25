use std::borrow::Cow;
use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::private::Private;

const SHOWN: usize = 100;
const LONG: usize = 500;

pub fn short(text: &str) -> Cow<'_, str> {
    match text.char_indices().nth(LONG) {
        Some((end, _)) => format!("{} .. and {} more bytes", &text[..end], text.len() - end).into(),
        None => text.into(),
    }
}

fn says_nothing(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(yes) => !yes,
        Value::Number(_) => false,
        Value::String(text) => text.is_empty(),
        Value::Array(values) => values.is_empty(),
        Value::Object(fields) => fields.values().all(says_nothing),
    }
}

fn word(value: &Value) -> String {
    match value {
        nothing if says_nothing(nothing) => "-".to_string(),
        Value::String(text) if text.len() > LONG => Value::String(short(text).into()).to_string(),
        Value::String(text) if text == "-" || text.contains(|c: char| c.is_whitespace() || ",;:()[]\"".contains(c)) => {
            value.to_string()
        }
        Value::String(text) => text.clone(),
        Value::Array(values) => format!("[{}]", list(values)),
        Value::Object(_) => format!("({})", plain(value)),
        other => other.to_string(),
    }
}

fn list(values: &[Value]) -> String {
    let (values, rest) = values.split_at(values.len().min(SHOWN));
    let more = if rest.is_empty() { String::new() } else { format!(" and {} more", rest.len()) };
    if values.len() < 2 || !values.iter().all(Value::is_object) {
        return values.iter().map(word).collect::<Vec<_>>().join(" ") + &more;
    }
    let fields = values.iter().filter_map(Value::as_object).flatten();
    let names: BTreeSet<&String> = fields.filter(|(_, value)| !says_nothing(value)).map(|(name, _)| name).collect();
    let row = |value: &Value| names.iter().map(|name| word(&value[name.as_str()])).collect::<Vec<_>>().join(" ");
    let head: Vec<&str> = names.iter().map(|name| name.as_str()).collect();
    format!("{}: {}{more}", head.join(" "), values.iter().map(row).collect::<Vec<_>>().join("; "))
}

/// An answer as it is printed: a field that isn't there is null, false or empty, a longer list ends with
/// {"cut":N}, and a longer text is {"start":TEXT,"cut":BYTES}.
pub fn data(value: Value, private: &Private) -> Value {
    match value {
        Value::Object(fields) => {
            let fields = fields.into_iter().filter(|(_, value)| !says_nothing(value));
            fields.map(|(name, value)| (name, data(value, private))).collect()
        }
        Value::Array(values) => {
            let cut = values.len().saturating_sub(SHOWN);
            let shown = values.into_iter().take(SHOWN).map(|value| data(value, private));
            shown.chain((cut > 0).then(|| json!({"cut":cut}))).collect()
        }
        Value::String(text) => {
            let text = private.told(text);
            match text.char_indices().nth(LONG) {
                Some((end, _)) => json!({"start":&text[..end],"cut":text.len() - end}),
                None => text.into(),
            }
        }
        other => other,
    }
}

/// The same as text, for wtn's server: what it says stays word by word until the trial of outsiders is over.
pub fn plain(value: &Value) -> String {
    let fields = match value {
        nothing if says_nothing(nothing) => return "nothing".to_string(),
        Value::Object(fields) => fields.iter().filter(|(_, value)| !says_nothing(value)),
        Value::Array(values) => return list(values),
        other => return word(other),
    };
    let field = |(name, value): (&String, &Value)| match value {
        Value::Bool(_) => name.clone(),
        value => format!("{name} {}", word(value)),
    };
    fields.map(field).collect::<Vec<_>>().join(", ")
}
