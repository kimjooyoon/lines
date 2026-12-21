use std::borrow::Cow;
use std::collections::BTreeSet;

use serde_json::Value;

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
