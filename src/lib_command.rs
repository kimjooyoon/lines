use super::*;

/// What `ask` answers is JSON without a newline, or for a `batch` one such line for each call.
pub fn main(help: impl Fn() -> Value, ask: impl Fn(&str, &str, &str) -> Result<String, String>) -> ExitCode {
    run(std::env::args().skip(1).collect(), help, ask)
}

pub(super) fn run(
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
