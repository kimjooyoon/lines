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
use std::io::{self, BufWriter, Seek as _, Write as _};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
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
use plain::{plain, short};
use private::Private;
pub use sign::{Signer, to_hex};
pub use store::Store;
pub use table::Table;
pub use text::Text;

pub trait Document: Sync {
    const SOURCE: &'static str = "";

    const VALIDATES_ON_ADD: bool = false;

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

pub fn main(help: impl Fn() -> String, ask: impl Fn(&str, &str, &str) -> Result<String, String>) -> ExitCode {
    run(std::env::args().skip(1).collect(), help, ask)
}

fn run(
    args: Vec<String>,
    help: impl Fn() -> String,
    ask: impl Fn(&str, &str, &str) -> Result<String, String>,
) -> ExitCode {
    SAID.store(0, Relaxed);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        [place, tool, ref words @ ..] => {
            let argument = match words {
                [before @ .., "-"] => {
                    let input = std::io::read_to_string(std::io::stdin()).map_err(|e| e.to_string());
                    input.map(
                        |input| if before.is_empty() { input } else { format!("{} {input}", joined(tool, before)) },
                    )
                }
                _ => Ok(joined(tool, words)),
            };
            argument.and_then(|argument| {
                let log = call_log(place);
                let batch = tool == "batch";
                let capture = batch && log.as_ref().is_some_and(regular) && start_record();
                STREAM.set(batch && (log.is_none() || capture));
                let answer = ask(place, tool, &argument);
                STREAM.set(false);
                if let Some(file) = log
                    && let Err(error) = note(file, &format!("{tool} {argument}"), &answer)
                {
                    eprintln!("could not log {tool}: {error}");
                }
                answer
            })
        }
        _ => Ok(help()),
    };
    if let Some(Output { out, writer, .. }) = OUT.lock().unwrap().take() {
        drop(out);
        _ = writer.join();
    }
    match result.and_then(|answer| keep(written()).map(|()| answer)) {
        Ok(answer) => {
            let said = SAID.load(Relaxed);
            if said == 0 || said < answer.trim_end().len() {
                _ = writeln!(std::io::stdout(), "{}", answer.trim_end().get(said..).unwrap_or_default());
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            println!("error: {error}");
            ExitCode::FAILURE
        }
    }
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
    kept.map_err(|e| format!("it is done, but the disk may lose it: {e}"))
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
    static RECORD: std::cell::Cell<Option<io::Result<File>>> = const { std::cell::Cell::new(None) };
}

fn regular(file: &File) -> bool {
    file.metadata().is_ok_and(|m| m.is_file())
}

fn start_record() -> bool {
    let path = std::env::temp_dir().join(format!("lines-replies-{}", std::process::id()));
    let Ok(file) = File::options().read(true).write(true).create_new(true).mode(0o600).open(&path) else {
        return false;
    };
    if std::fs::remove_file(path).is_err() {
        return false;
    }
    RECORD.set(Some(Ok(file)));
    true
}

pub fn answers(lines: impl Iterator<Item = String>) -> String {
    if STREAM.get() {
        if let Some(record) = RECORD.take() {
            let mut output = record.map(|file| BufWriter::with_capacity(65536, file));
            for line in lines {
                if let Ok(writer) = &mut output
                    && let Err(error) = writeln!(writer, "{line}")
                {
                    output = Err(error);
                }
                send(line);
            }
            RECORD.set(Some(output.and_then(|writer| writer.into_inner().map_err(|e| e.into_error()))));
        } else {
            lines.for_each(send);
        }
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

fn call_log(place: &str) -> Option<File> {
    File::options().append(true).open(format!("{}.calls", place.trim_end_matches('/'))).ok()
}

fn note(mut file: File, call: &str, answer: &Result<String, String>) -> io::Result<()> {
    let record = RECORD.take().transpose()?;
    let call = call.trim_end();
    if regular(&file) {
        file.lock()?;
    }
    match (answer, record) {
        (Ok(_), Some(mut record)) => {
            record.rewind()?;
            writeln!(file, "> {call}")?;
            if io::copy(&mut record, &mut file)? == 0 {
                writeln!(file)?;
            }
            Ok(())
        }
        (Ok(text), _) => file.write_all(format!("> {call}\n{text}\n").as_bytes()),
        (Err(error), _) => file.write_all(format!("> {call}\nerror: {error}\n").as_bytes()),
    }
}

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
    match answer {
        Ok(answer) if !answer.contains('\n') => answer,
        Ok(text) => json!(text).to_string(),
        Err(error) => format!("error: {}", error.replace('\n', " ")),
    }
}

fn listed((name, argument, help): (&str, &str, String)) -> String {
    format!("{}: {help}\n", format!("{name} {}", argument.to_uppercase()).trim_end())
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
                if tool != "key" {
                    return self.ask(&mut store, tool, argument);
                }
                let (statement, added) = store.key(argument)?;
                Ok(plain(&json!({"statement": statement, "added": added})))
            },
        )
    }

    pub fn list(&self) -> String {
        self.questions.iter().map(|q| listed((q.name, q.argument, q.help.into()))).collect()
    }

    fn help(&self) -> String {
        let batch = "many calls in one: `TOOL ARGUMENT` on each line, answered in the same order, one on a line".into();
        let add = format!("add statements, one on a line, all or none: {}", (self.statement)());
        let forget = "lose a private text of yours for good, which was added as \"~TEXT\"".into();
        let own = [("batch", "calls", batch), ("add", "statements", add), ("forget", "text", forget)];
        self.list() + &own.map(listed).concat()
    }

    pub fn ask(&self, store: &mut Store<D>, name: &str, argument: &str) -> Result<String, String> {
        let private = store.private();
        match name {
            "add" => store.add(argument).map(|count| format!("added {count}")),
            "batch" => Ok(self.batch(store, argument)),
            _ if D::supposes(name) => self.answer(&store.suppose(name, argument)?, &private, name, argument),
            "forget" => match store.forget(argument.trim())? {
                (0, 0) => Err("no private text is exactly this".into()),
                (0, _) => Err("only who signed this text, or the admin, can forget it".into()),
                (gone, 0) => Ok(format!("forgot {gone}")),
                (gone, stay) => Ok(format!("forgot {gone}; {stay} signed by others stay")),
            },
            _ => self.answer(store.ready([name])?, &private, name, argument),
        }
    }

    fn answer(&self, document: &D, private: &Private, name: &str, argument: &str) -> Result<String, String> {
        let question = self.questions.iter().find(|question| question.name == name);
        let names = || self.questions.iter().map(|question| question.name).collect::<Vec<_>>().join(", ");
        let question = question.ok_or_else(|| format!("no tool {name}: use {}, add, forget or batch", names()))?;
        if argument.trim().is_empty() && !question.argument.is_empty() {
            return Err(format!("{name} needs a {}", question.argument));
        }
        Ok(private.reveal(match (question.answer)(document, argument.trim())? {
            Value::String(text) => text,
            value => plain(&value),
        }))
    }

    fn batch(&self, store: &mut Store<D>, requests: &str) -> String {
        let mut answer = |(name, argument)| match name {
            "batch" => Err("no batch in a batch".into()),
            _ => self.ask(store, name, argument),
        };
        answers(calls(requests).map(|call| line(answer(call))))
    }
}

#[cfg(test)]
mod tests;
