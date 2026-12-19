//! Makes a command and an MCP server from a language whose documents are files of lines.
//!
//! A document only grows, one statement on a line. The language says what a line means, and
//! which questions a document answers, and who may say what; see [`Document`] and [`Tool`]. This crate does the rest:
//! it reads only the new lines, lets several agents write at once, and answers in JSON.

mod mcp;
mod sign;
mod store;
mod table;
mod text;

use std::process::ExitCode;

pub use serde_json::{Value, json};

pub use sign::Signer;
pub use store::Store;
pub use table::Table;
pub use text::Text;

/// What a language knows of a document.
pub trait Document {
    fn new(text: Text) -> Self;

    /// The text, which is replaced when the file has grown.
    fn text(&mut self) -> &mut Text;

    /// Can this be the next line? If not, why?
    fn check(&self, line: &str) -> Result<(), String>;

    /// Takes in the next line of the text, which starts at this position. If that fails,
    /// this document is used no more.
    fn add(&mut self, at: u64, line: &str) -> Result<(), String>;

    /// Who has to sign this line, in a document with keys? It may be a line that can't be added.
    fn signer<'a>(&self, line: &'a str) -> Signer<'a>;
}

pub struct Tool<D: 'static> {
    pub name: &'static str,
    /// What a statement looks like, in one line.
    pub statement: &'static str,
    pub questions: &'static [Question<D>],
}

pub struct Question<D> {
    pub name: &'static str,
    /// What the argument is, if it takes one.
    pub argument: Option<&'static str>,
    pub help: &'static str,
    /// JSON, or a string of statements, which is given as it is.
    pub answer: fn(&D, &str) -> Result<Value, String>,
}

impl<D: Document> Tool<D> {
    /// The `main` of the language's program.
    pub fn main(&self) -> ExitCode {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let result = match args[..] {
            [file, "mcp"] => return self.serve(&mut Store::new(file)),
            [file, "key", name] => Store::<D>::new(file)
                .key(name)
                .map(|(statement, added)| json!({"statement": statement, "added": added}).to_string()),
            [file, "add", "-"] => std::io::read_to_string(std::io::stdin())
                .map_err(|e| e.to_string())
                .and_then(|statements| self.ask(&mut Store::new(file), "add", &statements)),
            [file, question, ref argument @ ..] => self.ask(&mut Store::new(file), question, &argument.join(" ")),
            _ => Ok(self.help()),
        };
        match result {
            Ok(ref answer) => println!("{answer}"),
            Err(ref error) => eprintln!("error: {error}"),
        }
        if result.is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
    }

    /// Answers a question, or adds a statement.
    pub fn ask(&self, store: &mut Store<D>, name: &str, argument: &str) -> Result<String, String> {
        if name == "add" {
            return store.add(argument).map(|count| json!({"added": count}).to_string());
        }
        let question = self.questions.iter().find(|question| question.name == name);
        let question = question.ok_or_else(|| format!("no question {name}\n\n{}", self.help()))?;
        if let Some(wanted) = question.argument.filter(|_| argument.is_empty()) {
            return Err(format!("{name} needs a {wanted}"));
        }
        Ok(match (question.answer)(store.read()?, argument)? {
            Value::String(text) => text,
            value => value.to_string(),
        })
    }

    fn help(&self) -> String {
        let mut help = format!("{} FILE QUESTION [ARGUMENT]\n\n", self.name);
        for question in self.questions {
            let call = format!("{} {}", question.name, question.argument.unwrap_or("").to_uppercase());
            help += &format!("  {call:16} {}\n", question.help);
        }
        help += "  add STATEMENTS   check them, and write all or none at the end of the file; `-` reads them from the input\n";
        help += "  key NAME         make a key for a name; in a new document, it becomes the admin's\n";
        help += "  mcp              serve all of this to an agent, over standard input and output\n\n";
        help + &format!("Answers are JSON, or statements for another document. A statement: {}", self.statement)
    }
}

#[cfg(test)]
mod tests;
