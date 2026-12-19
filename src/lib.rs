//! Makes a command and an MCP server from a language whose documents are files of lines.
//!
//! A document only grows, one statement on a line. The language says what a line means, and
//! which questions a document answers, and who may say what; see [`Document`] and [`Tool`]. This crate does the rest:
//! it reads only the new lines, lets several agents write at once, and answers in JSON.

mod array;
mod mcp;
mod plain;
mod private;
mod sign;
mod snapshot;
mod store;
mod table;
mod text;

use std::collections::BTreeSet;
use std::process::ExitCode;
use std::thread;

pub use serde_json::{Value, json};

pub use array::{Array, Part, Whole};
pub use bytemuck;
use plain::plain;
use private::Private;
pub use sign::Signer;
pub use store::Store;
pub use table::Table;
pub use text::Text;

/// What a language knows of a document.
pub trait Document: Sync {
    fn new(text: Text) -> Self;

    /// The text, which is replaced when the file has grown.
    fn text(&mut self) -> &mut Text;

    /// Can this be the next line? If not, why?
    fn check(&self, line: &str) -> Result<(), String>;

    /// Takes in the next line of the text, which starts at this position. If that fails,
    /// this document is used no more.
    fn add(&mut self, at: u64, line: &str) -> Result<(), String>;

    /// Everything that is known of the document, but for the text. It is saved, so that the next process
    /// needn't read the document again. Without parts, it isn't.
    fn parts(&mut self) -> Vec<&mut dyn Part> {
        Vec::new()
    }

    /// Works out what this question needs, if that is to be kept. Returns how much was worked out: it is
    /// saved too if it is a lot.
    fn prepare(&mut self, _question: &str) -> Result<usize, String> {
        Ok(0)
    }

    /// Is the argument of this question statements? Then it is asked of the document as it would be with them, after
    /// `prepare` was called without them and with them. Nothing is added.
    fn supposes(_question: &str) -> bool {
        false
    }

    /// Who has to sign this line, in a document with keys? It may be a line that can't be added.
    /// Only the line may matter, not what came before it: `forget` asks again later.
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
    /// What is said as `plain` writes it, or a string of statements, which is given as it is.
    pub answer: fn(&D, &str) -> Result<Value, String>,
}

impl<D: Document> Tool<D> {
    /// The `main` of the language's program:
    ///
    /// ```text
    /// PROGRAM                     the tools
    /// PROGRAM FILE mcp            the server, over standard input and output
    /// PROGRAM FILE key NAME       makes a key, for a person to decide; not a tool
    /// PROGRAM FILE TOOL ARGUMENT  one answer; `-` reads the argument from the input
    /// ```
    pub fn main(&self) -> ExitCode {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let result = match args[..] {
            [file, "mcp"] => return self.serve(&mut Store::new(file)),
            [file, "key", name] => Store::<D>::new(file)
                .key(name)
                .map(|(statement, added)| plain(&json!({"statement": statement, "added": added}))),
            [file, name, "-"] => std::io::read_to_string(std::io::stdin())
                .map_err(|e| e.to_string())
                .and_then(|argument| self.ask(&mut Store::new(file), name, &argument)),
            [file, name, ref argument @ ..] => self.ask(&mut Store::new(file), name, &argument.join(" ")),
            _ => Ok(self.help()),
        };
        match result {
            Ok(answer) => {
                println!("{answer}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                println!("error: {error}");
                ExitCode::FAILURE
            }
        }
    }

    fn help(&self) -> String {
        let one = |q: &Question<D>| {
            format!(
                "{}{}: {}\n",
                q.name,
                q.argument.map(|a| format!(" {}", a.to_uppercase())).unwrap_or_default(),
                q.help
            )
        };
        let questions: String = self.questions.iter().map(one).collect();
        format!(
            "{questions}batch: many lines of `TOOL ARGUMENT`, answered one on a line\nadd: {}\nforget TEXT: loses a private text of yours for good; it was added as \"~TEXT\"",
            self.statement
        )
    }

    /// Answers a question, adds statements, or does many of both.
    pub fn ask(&self, store: &mut Store<D>, name: &str, argument: &str) -> Result<String, String> {
        match name {
            "add" => store.add(argument).map(|count| format!("added {count}")),
            "batch" => self.batch(store, argument),
            _ if D::supposes(name) => self.answer(&store.suppose(name, argument)?, &store.private(), name, argument),
            "forget" => match store.forget(argument.trim())? {
                (0, 0) => Err("no private text is exactly this".into()),
                (0, _) => Err("only who signed this text, or the admin, can forget it".into()),
                (gone, 0) => Ok(format!("forgot {gone}")),
                (gone, stay) => Ok(format!("forgot {gone}; {stay} signed by others stay")),
            },
            _ => {
                let private = store.private();
                self.answer(store.ready([name])?, &private, name, argument)
            }
        }
    }

    fn answer(&self, document: &D, private: &Private, name: &str, argument: &str) -> Result<String, String> {
        let question = self.questions.iter().find(|question| question.name == name);
        let names = || self.questions.iter().map(|question| question.name).collect::<Vec<_>>().join(", ");
        let question = question.ok_or_else(|| format!("no tool {name}: use {}, add, forget or batch", names()))?;
        if let Some(wanted) = question.argument.filter(|_| argument.trim().is_empty()) {
            return Err(format!("{name} needs a {wanted}"));
        }
        Ok(private.reveal(match (question.answer)(document, argument.trim())? {
            Value::String(text) => text,
            value => plain(&value),
        }))
    }

    /// Does what each line says, `TOOL ARGUMENT`. Questions between two additions see the same document, and are
    /// answered side by side. The answers are in order, one on a line; several statements are a JSON string here.
    fn batch(&self, store: &mut Store<D>, requests: &str) -> Result<String, String> {
        let requests: Vec<(&str, &str)> = requests
            .lines()
            .map(|line| line.trim().split_once(' ').unwrap_or((line.trim(), "")))
            .filter(|(name, _)| !name.is_empty())
            .collect();
        let line = |result: Result<String, String>| match result {
            Ok(answer) if !answer.contains('\n') => answer,
            Ok(text) => json!(text).to_string(),
            Err(error) => format!("error: {}", error.replace('\n', " ")),
        };
        let alone = |name: &str| ["add", "forget"].contains(&name) || D::supposes(name);
        let mut answers = Vec::new();
        for group in requests.chunk_by(|one, next| !alone(one.0) && !alone(next.0)) {
            if alone(group[0].0) {
                answers.push(line(self.ask(store, group[0].0, group[0].1)));
                continue;
            }
            let names: BTreeSet<&str> = group.iter().map(|(name, _)| *name).collect();
            let private = &store.private();
            let document = store.ready(names)?;
            let answer = |part: &[(&str, &str)]| -> Vec<String> {
                part.iter().map(|(name, argument)| line(self.answer(document, private, name, argument))).collect()
            };
            let workers = thread::available_parallelism().map_or(1, |n| n.get());
            if group.len() < 64 {
                answers.extend(answer(group));
                continue;
            }
            thread::scope(|scope| {
                let parts = group.chunks(group.len().div_ceil(workers));
                let running: Vec<_> = parts.map(|part| scope.spawn(move || answer(part))).collect();
                running.into_iter().for_each(|part| answers.extend(part.join().expect("no panic")));
            });
        }
        Ok(answers.join("\n"))
    }
}

#[cfg(test)]
mod tests;
