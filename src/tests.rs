//! Attacks on the files and the server, with a language as small as can be: every
//! line is a number, and has to be larger than the one before it.

use crate::*;

struct Numbers {
    text: Text,
    last: u64,
    count: u64,
}

impl Document for Numbers {
    fn new(text: Text) -> Self {
        Numbers { text, last: 0, count: 0 }
    }

    fn text(&mut self) -> &mut Text {
        &mut self.text
    }

    fn check(&self, line: &str) -> Result<(), String> {
        let number: u64 = line.parse().map_err(|_| "not a number")?;
        if number > self.last { Ok(()) } else { Err("too small".into()) }
    }

    fn add(&mut self, _: u64, line: &str) -> Result<(), String> {
        self.check(line)?;
        (self.last, self.count) = (line.parse().unwrap(), self.count + 1);
        Ok(())
    }
}

const TOOL: Tool<Numbers> = Tool {
    name: "numbers",
    statement: "NUMBER",
    questions: &[Question {
        name: "state",
        argument: None,
        help: "the last one, and how many",
        answer: |d, _| Ok(json!([d.last, d.count])),
    }],
};

fn file(name: &str) -> String {
    std::env::temp_dir().join(format!("lines-{name}-{}", std::process::id())).to_str().unwrap().to_string()
}

#[test]
fn a_kept_document_is_the_same_as_one_read_afresh() {
    let file = file("kept");
    let mut kept = Store::new(&file);
    // Lines added, a line cut short and finished later, history rewritten, a mistake, and its repair.
    for text in ["1\n", "1\n2\n", "1\n2\n3", "1\n2\n35\n", "1\n4\n", "1\n4\n2\n", "1\n4\n5\n", "", "7", "7\r\n8\r\n"] {
        std::fs::write(&file, text).unwrap();
        let fresh = TOOL.ask(&mut Store::new(&file), "state", "");
        assert_eq!(TOOL.ask(&mut kept, "state", ""), fresh, "{text:?}");
    }
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn agents_that_write_at_once_lose_nothing() {
    let file = file("agents");
    let write = || {
        let mut store = Store::new(&file);
        // Each adds the number after the last one it saw. Some come too late, and try again.
        (0..25).for_each(|_| {
            loop {
                let next = store.read().map_or(1, |d: &Numbers| d.last + 1);
                if store.add(&next.to_string()).is_ok() {
                    break;
                }
            }
        });
    };
    std::thread::scope(|scope| (0..8).for_each(|_| _ = scope.spawn(write)));
    assert_eq!(TOOL.ask(&mut Store::new(&file), "state", "").unwrap(), "[200,200]");
    assert!(TOOL.ask(&mut Store::new(&file), "add", "201\n202").is_err());
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn the_server_answers_whatever_it_is_sent() {
    let file = file("server");
    std::fs::write(&file, "5\n").unwrap();
    let mut store = Store::new(&file);
    let mut ask = |message: &str| TOOL.reply(&mut store, message);
    let call = |name: &str, argument: &str| {
        format!(r#"{{"id":1,"method":"tools/call","params":{{"name":"{name}","arguments":{{"a":"{argument}"}}}}}}"#)
    };
    assert_eq!(ask(&call("state", "")).unwrap()["result"]["content"][0]["text"], "[5,1]");
    assert_eq!(ask(&call("add", "6")).unwrap()["result"]["isError"], false);
    assert_eq!(ask(&call("add", "6")).unwrap()["result"]["isError"], true);
    assert_eq!(ask(&call("rm", "x")).unwrap()["result"]["isError"], true);
    assert_eq!(ask(&call("state", "")).unwrap()["result"]["content"][0]["text"], "[6,2]");
    for message in ["", "{", "[]", "null", r#"{"method":"ping"}"#, r#"{"id":1}"#, r#"{"id":1,"method":"tools/call"}"#] {
        ask(message);
    }
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn lines_are_whole_wherever_the_buffer_ends() {
    for length in [1, 100, 65_534, 65_535, 65_536, 65_537, 200_000] {
        let long = "가".repeat(length);
        let text = format!("{long}\r\n\nlast {long}");
        let (mut lines, mut at) = (Vec::new(), Vec::new());
        let reader = Text::Memory(text.clone());
        let end = reader.lines(0..u64::MAX, |start, line| {
            lines.push(line.to_string());
            at.push(start);
        });
        assert_eq!(end.unwrap(), text.len() as u64);
        assert_eq!(lines, [long.clone(), String::new(), format!("last {long}")]);
        assert_eq!(reader.line(at[2]).unwrap(), lines[2]);
        assert_eq!(reader.word(at[2] + 5).unwrap(), long);
    }
}

#[test]
fn a_table_finds_what_was_put_in_and_nothing_else() {
    let mut table = Table::default();
    for number in 0..5000 {
        assert_eq!(table.find(&number.to_string(), |entry| entry == number), None);
        assert_eq!(table.push(&number.to_string()), number);
    }
    assert!((0..5000).all(|number| table.find(&number.to_string(), |entry| entry == number) == Some(number)));
}
