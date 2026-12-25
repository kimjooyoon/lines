mod array;
pub mod dice;
pub mod events;
mod log;
mod map;
mod plain;
mod private;
mod sign;
mod snapshot;
mod store;
mod table;
mod text;

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write as _};
use std::os::unix::fs::MetadataExt;
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub use compact_str::{CompactString as Name, format_compact as name};
pub use serde_json::{Value, json};

pub use array::{Array, Part, Whole};
pub use log::{Batch, Log, Prepared, Prior, Ready};
pub use map::Map;
use plain::{data, plain, short};
pub use sign::{Signer, is_signed, key_of, split as split_signature, to_hex};
pub use store::Store;
pub use table::Table;
pub use text::Text;

pub trait Document: Sync {
    const SOURCE: &'static str = "";

    const VALIDATES_ON_ADD: bool = false;

    /// How many bytes a line that is added has at most, with its signature. In JSON a byte takes six at worst, so one
    /// fits into 4 MiB. Longer ones that are in a file already are read.
    const LONGEST_LINE: usize = 1 << 19;

    fn new(text: Text) -> Self;

    fn text(&mut self) -> &mut Text;

    fn check(&self, line: &str) -> Result<(), String>;

    fn add(&mut self, at: u64, line: &str) -> Result<(), String>;

    fn prepare_append<'a>(&mut self, statements: impl Iterator<Item = &'a str>)
    where
        Self: Sized,
    {
        self.prepare_batch(statements.filter_map(|line| line.split_whitespace().next()));
    }

    fn prepare_batch<'a>(&mut self, _verbs: impl Iterator<Item = &'a str>)
    where
        Self: Sized,
    {
    }

    fn settle(&mut self) {}

    /// Takes over what `previous` keeps beside its lines, such as what its readers were last told.
    /// False if it cannot. Either `self` has read the file further. Or an append failed: then the text
    /// of `previous` still is [`Text::Supposed`], its lines from the end told there on are not in the
    /// file, and `self` has exactly the lines before them. If the file has other lines by the time it
    /// can be read again, `previous` is dropped without a call. The [`Document::parts`] of `previous`
    /// may be gone, so take only what it keeps beside them.
    fn resume_from(&mut self, _previous: &mut Self) -> bool
    where
        Self: Sized,
    {
        false
    }

    fn parts(&mut self) -> Vec<&mut dyn Part> {
        Vec::new()
    }

    fn prepare(&mut self, _question: &str) -> Result<usize, String> {
        Ok(0)
    }

    fn supposes(_question: &str) -> bool {
        false
    }

    fn signer<'a>(&self, line: &'a str) -> Signer<'a>;
}

/// What `ask` answers is JSON without a newline, or for a `batch` one such line for each call.
pub fn main(help: impl Fn() -> Value, ask: impl Fn(&str, &str, &str) -> Result<String, String>) -> ExitCode {
    run(std::env::args().skip(1).collect(), help, ask)
}

fn run(
    args: Vec<String>,
    help: impl Fn() -> Value,
    ask: impl Fn(&str, &str, &str) -> Result<String, String>,
) -> ExitCode {
    SAID.store(0, Relaxed);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        [place, tool, ref words @ ..] => {
            let argument = match words {
                [before @ .., "-"] => {
                    let input = std::io::read_to_string(std::io::stdin()).map_err(|e| told("io", e));
                    input.map(
                        |input| if before.is_empty() { input } else { format!("{} {input}", joined(tool, before)) },
                    )
                }
                _ => Ok(joined(tool, words)),
            };
            argument.and_then(|argument| {
                STREAM.set(tool == "batch");
                let answer = ask(place, tool, &argument);
                STREAM.set(false);
                answer
            })
        }
        _ => Ok(help().to_string()),
    };
    if let Some(Output { out, writer, .. }) = OUT.lock().unwrap().take() {
        drop(out);
        _ = writer.join();
    }
    match result.and_then(|answer| keep(written()).map(|()| answer)) {
        Ok(answer) => {
            if let Some(rest) = answer.trim_end().get(SAID.load(Relaxed)..).filter(|rest| !rest.is_empty()) {
                _ = writeln!(std::io::stdout(), "{rest}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            println!("{}", fault(&error));
            ExitCode::FAILURE
        }
    }
}

fn told(code: &str, error: impl ToString) -> String {
    json!({"error":code,"said":error.to_string()}).to_string()
}

fn warn(code: &str, file: &str, count: usize) {
    eprintln!("{}", json!({"warning":code,"file":file,"count":count}));
}

/// An error as data: {"error":CODE, ..}. A refusal of a document is a text, which is in `because`; its code is
/// the word_with_underscores before the first `: ` if there is one, else `refused`.
pub fn fault(error: &str) -> Value {
    if let Some(known) = error.parse().ok().filter(|known: &Value| known["error"].is_string()) {
        return known;
    }
    let statement = error.strip_prefix("statement ").and_then(|rest| rest.split_once(": "));
    let statement = statement.and_then(|(at, rest)| Some((at.parse::<u64>().ok()?, rest)));
    let because = statement.map_or(error, |(_, rest)| rest);
    let is_code = |word: &str| word.contains('_') && word.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    let (code, because) = because.split_once(": ").filter(|(word, _)| is_code(word)).unwrap_or(("refused", because));
    let mut fault = json!({"error":code,"because":because});
    if let Some((at, _)) = statement {
        fault["statement"] = at.into();
    }
    fault
}

static WRITTEN: Mutex<Vec<File>> = Mutex::new(Vec::new());

fn keep_later(file: File) {
    _ = file.unlock();
    if SAID.load(Relaxed) != NOBODY {
        WRITTEN.lock().unwrap().push(file);
    }
}

fn written() -> Vec<File> {
    std::mem::take(&mut *WRITTEN.lock().unwrap())
}

fn keep(files: Vec<File>) -> Result<(), String> {
    let name = |file: File| file.metadata().map(|about| ((about.dev(), about.ino()), file));
    let files = files.into_iter().map(name).collect::<std::io::Result<HashMap<_, _>>>();
    let kept = files.and_then(|files| files.values().try_for_each(File::sync_data));
    // It is done, but the disk may lose it.
    kept.map_err(|e| told("done_but_not_synced", e))
}

static SAID: AtomicUsize = AtomicUsize::new(NOBODY);
const NOBODY: usize = usize::MAX;

type Said = (String, Vec<File>, Option<SyncSender<()>>);

struct Output {
    out: SyncSender<Said>,
    writer: JoinHandle<()>,
    bytes: usize,
}

impl Output {
    fn send(&mut self, answer: String, files: Vec<File>) {
        self.bytes += answer.capacity();
        if self.bytes >= WINDOW {
            self.bytes = 0;
            let (done, wait) = sync_channel(0);
            if self.out.send((answer, files, Some(done))).is_ok() {
                let _ = wait.recv();
            }
        } else {
            _ = self.out.send((answer, files, None));
        }
    }
}

static OUT: Mutex<Option<Output>> = Mutex::new(None);

fn give_out(said: &Receiver<Said>, output: impl io::Write) {
    let mut output = BufWriter::with_capacity(65536, output);
    while let Ok(first) = said.recv() {
        let end = Instant::now() + MOMENT;
        let more = std::iter::from_fn(|| said.recv_timeout(end.saturating_duration_since(Instant::now())).ok());
        let (mut answers, mut files, mut done) = (Vec::new(), Vec::new(), None);
        for (answer, writes, drain) in std::iter::once(first).chain(more.take(WAITING)) {
            answers.push(answer);
            files.extend(writes);
            if drain.is_some() {
                done = drain;
                break;
            }
        }
        let error = keep(files).err().map(|e| line(Err(e)));
        for answer in answers {
            _ = writeln!(output, "{}", error.as_ref().unwrap_or(&answer));
        }
        _ = output.flush();
        if let Some(done) = done {
            _ = done.send(());
        }
    }
}

pub fn say(answer: String) -> String {
    if SAID.load(Relaxed) != NOBODY {
        send(answer.clone());
    }
    answer
}

fn send(answer: String) {
    let mut out = OUT.lock().unwrap();
    let output = out.get_or_insert_with(|| {
        let (out, said) = sync_channel(WAITING);
        Output { out, writer: std::thread::spawn(move || give_out(&said, io::stdout())), bytes: 0 }
    });
    SAID.fetch_add(answer.len() + 1, Relaxed);
    output.send(answer, written());
}

thread_local! {
    static STREAM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn answers(lines: impl Iterator<Item = String>) -> String {
    if STREAM.get() {
        lines.for_each(send);
        return String::new();
    }
    let mut text = String::new();
    for line in lines {
        text.push_str(&say(line));
        text.push('\n');
    }
    text.pop();
    text
}

const WAITING: usize = 32;
const WINDOW: usize = 256 * 1024;

const MOMENT: Duration = Duration::from_millis(4);

fn joined(tool: &str, words: &[&str]) -> String {
    let is_text = |word: &str| {
        (tool == "add" && words.len() > 1 || words.get(1) == Some(&"by")) && word.contains(' ') && !word.contains('"')
    };
    let quoted = |word: &&str| if is_text(word) { format!("\"{word}\"") } else { word.to_string() };
    words.iter().map(quoted).collect::<Vec<_>>().join(" ")
}

pub fn calls(batch: &str) -> impl Iterator<Item = (&str, &str)> {
    let lines = batch.lines().map(str::trim).filter(|line| !line.is_empty());
    lines.map(|line| line.split_once(' ').unwrap_or((line, "")))
}

pub fn line(answer: Result<String, String>) -> String {
    answer.unwrap_or_else(|error| fault(&error).to_string())
}

fn call(name: &str, argument: &str) -> String {
    format!("{name} {}", argument.to_uppercase()).trim_end().into()
}

pub struct Tool<D: 'static> {
    pub name: &'static str,
    pub statement: fn() -> String,
    pub questions: &'static [Question<D>],
}

pub struct Question<D> {
    pub name: &'static str,
    argument: &'static str,
    help: &'static str,
    pub answer: fn(&D, &str) -> Result<Value, String>,
}

impl<D> Question<D> {
    pub const fn new(
        name: &'static str,
        argument: &'static str,
        help: &'static str,
        answer: fn(&D, &str) -> Result<Value, String>,
    ) -> Self {
        Self { name, argument, help, answer }
    }
}

impl<D: Document> Tool<D> {
    pub fn main(&self) -> ExitCode {
        self.run(std::env::args().skip(1).collect())
    }

    fn run(&self, args: Vec<String>) -> ExitCode {
        run(
            args,
            || self.help(),
            |file, tool, argument| {
                let mut store = Store::new(file);
                match tool {
                    "batch" => Ok(self.batch(&mut store, argument)),
                    "key" => {
                        let (statement, added) = store.key(argument)?;
                        Ok(json!({"statement":statement,"added":added}).to_string())
                    }
                    _ => self.data(&mut store, tool, argument),
                }
            },
        )
    }

    /// Each call, and what it is for.
    pub fn list(&self) -> impl Iterator<Item = (String, &'static str)> {
        self.questions.iter().map(|q| (call(q.name, q.argument), q.help))
    }

    fn help(&self) -> Value {
        let add = format!("add statements, one on a line, all or none: {}", (self.statement)());
        let own = json!([
            [
                "batch CALLS",
                "many calls in one: `TOOL ARGUMENT` on each line, answered in the same order, one on a line"
            ],
            ["add STATEMENTS", add],
            ["forget TEXT", "lose a private text of yours for good, which was added as \"~TEXT\""],
            ["key NAME", "a key for who signs here; the first one is the admin, who adds the statements of the others"],
        ]);
        let calls: Vec<Value> = self.list().map(|call| json!(call)).collect();
        json!({"argv":[self.name, "FILE", "TOOL", "ARGUMENT"],"calls":calls,"own":own})
    }

    /// The answer as JSON on one line.
    pub fn data(&self, store: &mut Store<D>, name: &str, argument: &str) -> Result<String, String> {
        if !["add", "forget"].contains(&name) {
            let Some(question) = self.questions.iter().find(|question| question.name == name) else {
                let names = self.questions.iter().map(|question| question.name);
                let names: Vec<&str> = names.chain(["add", "forget", "batch", "key"]).collect();
                return Err(json!({"error":"no_tool","tool":name,"tools":names}).to_string());
            };
            if argument.trim().is_empty() && !question.argument.is_empty() {
                return Err(json!({"error":"no_argument","call":call(name, question.argument)}).to_string());
            }
        }
        let private = store.private();
        Ok(match self.value(store, name, argument)? {
            // A text that is the answer isn't cut.
            Value::String(text) => private.told(text).into(),
            value => data(value, &private),
        }
        .to_string())
    }

    /// The answer as text, see [`plain::plain`].
    pub fn ask(&self, store: &mut Store<D>, name: &str, argument: &str) -> Result<String, String> {
        let private = store.private();
        Ok(private.reveal(match self.value(store, name, argument)? {
            Value::String(text) => text,
            value => plain(&value),
        }))
    }

    fn value(&self, store: &mut Store<D>, name: &str, argument: &str) -> Result<Value, String> {
        match name {
            "add" => store.add(argument).map(|count| json!({"added":count})),
            _ if D::supposes(name) => self.answer(&store.suppose(name, argument)?, name, argument),
            "forget" => match store.forget(argument.trim())? {
                (0, 0) => Err(json!({"error":"no_such_text"}).to_string()),
                (0, others) => Err(json!({"error":"signed_by_others","count":others}).to_string()),
                (gone, 0) => Ok(json!({"forgot":gone})),
                (gone, stay) => Ok(json!({"forgot":gone,"signed_by_others":stay})),
            },
            _ => self.answer(store.ready([name])?, name, argument),
        }
    }

    fn answer(&self, document: &D, name: &str, argument: &str) -> Result<Value, String> {
        let question = self.questions.iter().find(|question| question.name == name);
        let question = question.ok_or_else(|| format!("no tool {name}"))?;
        if argument.trim().is_empty() && !question.argument.is_empty() {
            return Err(format!("{name} needs a {}", question.argument));
        }
        (question.answer)(document, argument.trim())
    }

    fn batch(&self, store: &mut Store<D>, requests: &str) -> String {
        let mut answer = |(name, argument)| match name {
            "batch" => Err(json!({"error":"batch_in_batch"}).to_string()),
            _ => self.data(store, name, argument),
        };
        answers(calls(requests).map(|call| line(answer(call))))
    }
}

#[cfg(test)]
mod tests;
