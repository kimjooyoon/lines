use super::*;

const REPLIES: Tool<Numbers> = Tool {
    name: "replies",
    statement: || "N".into(),
    questions: &[
        Question::new("sized", "bytes", "a reply of this many bytes", |_, n| {
            Ok("x".repeat(n.parse().map_err(|_| "not a number")?).into())
        }),
        Question::new("say", "word", "the same word", |_, word| Ok(word.into())),
        Question::new("two", "word", "two lines", |_, word| Ok(format!("{word}\n둘").into())),
    ],
};

const CHILD: &str = "LINES_REPLY_CHILD";

#[test]
fn reply_child() {
    let Ok(place) = std::env::var(CHILD) else { return };
    let mut out = std::io::stdout();
    out.write_all(b"\n\x02\n").and_then(|()| out.flush()).unwrap();
    if std::env::var_os("LINES_REPLY_JOINED").is_some() {
        let requests = std::io::read_to_string(std::io::stdin()).unwrap();
        let replies = REPLIES.batch(&mut Store::new(&place), &requests);
        writeln!(out, "{replies}").unwrap();
    } else {
        let _ = REPLIES.run(vec![place, "batch".into(), "-".into()]);
    }
    eprintln!("peak {}", peak());
    std::process::exit(0);
}

struct Replied {
    out: Vec<u8>,
    first: std::time::Duration,
    total: std::time::Duration,
    peak: u64,
}

fn replied(requests: &str, joined: bool, delay: u64, keep: bool) -> Replied {
    let place = file("replies");
    std::fs::write(&place, "").unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([&*test_name(module_path!(), "reply_child"), "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, &place);
    if joined {
        command.env("LINES_REPLY_JOINED", "1");
    }
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut said = BufReader::new(child.stdout.take().unwrap());
    let mut line = Vec::new();
    while line != b"\x02\n" {
        line.clear();
        assert_ne!(said.read_until(b'\n', &mut line).unwrap(), 0, "no marker");
    }
    let start = Instant::now();
    child.stdin.take().unwrap().write_all(requests.as_bytes()).unwrap();
    let (mut out, mut first, mut length) = (Vec::new(), None, 0);
    let mut part = vec![0; 64 << 10];
    loop {
        let read = said.read(&mut part).unwrap();
        if read == 0 {
            break;
        }
        first.get_or_insert_with(|| start.elapsed());
        length += read;
        if keep {
            out.extend_from_slice(&part[..read]);
        }
        thread::sleep(Duration::from_micros(delay));
    }
    let total = start.elapsed();
    let done = child.wait_with_output().unwrap();
    assert!(done.status.success() && length > 0);
    let errors = String::from_utf8(done.stderr).unwrap();
    let peak = errors.lines().find_map(|line| line.strip_prefix("peak ")).unwrap().parse().unwrap();
    std::fs::remove_file(place).unwrap();
    Replied { out, first: first.unwrap(), total, peak }
}

#[test]
fn streamed_and_joined_replies_carry_the_same_bytes() {
    let mixed = "sized 0\nsized 300000\n\ntwo 서울\nsay 부산\nnothing x\nbatch say 1\nsized 64\n";
    let long = "x".repeat(300000);
    let tools = ["sized", "say", "two", "add", "forget", "batch", "key"];
    let refused = [json!({"error":"no_tool","tool":"nothing","tools":tools}), json!({"error":"batch_in_batch"})];
    let said = [json!(""), json!(long), json!("서울\n둘"), json!("부산")];
    let last = [json!("x".repeat(64))];
    let wanted = said.iter().chain(&refused).chain(&last);
    let wanted: String = wanted.map(|said| format!("{said}\n")).collect();
    for joined in [false, true] {
        let got = replied(mixed, joined, 0, true);
        assert_eq!(String::from_utf8(got.out).unwrap(), wanted, "{joined}");
    }
}

#[test]
fn a_bundle_that_cannot_be_kept_is_answered_by_its_error() {
    let path = file("unkept");
    let (out, said) = sync_channel(WAITING);
    let (done, drained) = sync_channel(4);
    let (_reader, pipe) = std::io::pipe().unwrap();
    let pipe = File::from(std::os::fd::OwnedFd::from(pipe));
    out.send(("a".to_string(), Vec::new(), Some(done.clone()))).unwrap();
    out.send(("b".to_string(), Vec::new(), None)).unwrap();
    out.send(("c".to_string(), vec![pipe], Some(done))).unwrap();
    out.send(("d".to_string(), Vec::new(), None)).unwrap();
    drop(out);
    give_out(&said, File::create(&path).unwrap());
    assert_eq!(drained.try_iter().count(), 2);
    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!((lines.len(), lines[0], lines[3]), (4, "a", "d"), "{text}");
    assert!(lines[1] == lines[2] && lines[1].starts_with(r#"{"error":"done_but_not_synced","said":"#), "{text}");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_closed_output_takes_the_rest_without_holding_the_sender() {
    struct Closed;
    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }
    let (out, said) = sync_channel(WAITING);
    let writer = thread::spawn(move || give_out(&said, Closed));
    let mut output = Output { out, writer, bytes: 0 };
    for _ in 0..100 {
        output.send("x".repeat(WINDOW / 3), Vec::new());
    }
    drop(output.out);
    output.writer.join().unwrap();
}

#[test]
#[ignore = "a measurement"]
fn reply_cost() {
    const REPEATS: usize = 5;
    for (count, named) in [(1000, "1k"), (100_000, "100k")] {
        for size in [64, 4096] {
            let requests = format!("sized {size}\n").repeat(count);
            for (speed, delay) in [("fast", 0), ("slow", 200)] {
                for (way, joined) in [("off", false), ("joined", true)] {
                    let runs: Vec<Replied> = (0..REPEATS).map(|_| replied(&requests, joined, delay, false)).collect();
                    let values: [(&str, &str, Vec<u128>); 3] = [
                        ("first", "us", runs.iter().map(|run| run.first.as_micros()).collect()),
                        ("total", "us", runs.iter().map(|run| run.total.as_micros()).collect()),
                        ("rss", "bytes", runs.iter().map(|run| u128::from(run.peak)).collect()),
                    ];
                    for (what, unit, mut values) in values {
                        let name = format!("replies.{named}.{size}.{speed}.{way}.{what}");
                        println!("raw {name} {values:?}");
                        values.sort();
                        println!("measured {name} {} {unit}", values[REPEATS / 2]);
                    }
                }
            }
        }
    }
}
