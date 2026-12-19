//! Answers in as few words as hold them, on one line: `cost 3, steps [by name: ann a; bob b]`. What is empty or false
//! is left out, and things that are alike name their fields once. A text that could be misread is in JSON's quotes.

use std::collections::BTreeSet;

use serde_json::Value;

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
    let words = |values: Vec<String>, between: &str| values.join(between);
    if values.len() < 2 || !values.iter().all(Value::is_object) {
        return words(values.iter().map(word).collect(), " ");
    }
    let fields = values.iter().filter_map(Value::as_object).flatten();
    let names: BTreeSet<&String> = fields.filter(|(_, value)| !says_nothing(value)).map(|(name, _)| name).collect();
    let row = |value: &Value| words(names.iter().map(|name| word(&value[name.as_str()])).collect(), " ");
    let head: Vec<&str> = names.iter().map(|name| name.as_str()).collect();
    format!("{}: {}", head.join(" "), words(values.iter().map(row).collect(), "; "))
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
