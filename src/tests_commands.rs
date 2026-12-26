use super::*;

#[test]
fn a_tool_answers_whatever_it_is_asked() {
    let file = file("tool");
    std::fs::write(&file, "5\n").unwrap();
    let mut store = Store::new(&file);
    let mut ask = |name: &str, argument: &str| TOOL.ask(&mut store, name, argument);
    assert_eq!(ask("state", "").unwrap(), "5 1");
    assert!(ask("add", "6").is_ok() && ask("add", "6").is_err() && ask("rm", "x").is_err() && ask("", "").is_err());
    assert_eq!(ask("say", " ").unwrap_err(), "say needs a word");
    assert_eq!((ask("say", "it").unwrap(), ask("state", "").unwrap()), ("it".into(), "6 2".into()));
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn a_shell_takes_no_quotes_away() {
    for (tool, words, wanted) in [
        ("add", &["note", "n", "by", "ann", "it is late"][..], "note n by ann \"it is late\""),
        ("add", &["note n by ann \"it is late\""], "note n by ann \"it is late\""),
        ("add", &["note n", "\"it is late\""], "\"note n\" \"it is late\""),
        ("add", &["retract n by ann"], "retract n by ann"),
        ("say", &["it is", "late"], "it is late"),
        ("note", &["n", "by", "ann", "it is late"], "n by ann \"it is late\""),
    ] {
        assert_eq!(joined(tool, words), wanted);
    }
}

#[test]
fn a_batch_answers_in_order() {
    let _alone = SAYS.lock();
    let file = file("batch");
    std::fs::write(&file, "").unwrap();
    let mut store = Store::new(&file);
    let requests: String = (1..=300).map(|i| format!("add {i}\n{}", "state\n".repeat(i % 90))).collect();
    let mut wanted = Vec::new();
    for i in 1..=300 {
        wanted.push(r#"{"added":1}"#.to_string());
        wanted.extend(std::iter::repeat_n(format!("[{i},{i}]"), i % 90));
    }
    assert_eq!(TOOL.batch(&mut store, &requests), wanted.join("\n"));
    let mixed = TOOL.batch(&mut store, "add 5\n\nnothing x\nbatch state\nstate");
    let mixed: Vec<Value> = mixed.lines().map(|line| line.parse().unwrap()).collect();
    let codes: Vec<&Value> = mixed[..3].iter().map(|said| &said["error"]).collect();
    assert_eq!(codes, ["refused", "no_tool", "batch_in_batch"]);
    assert!(mixed.len() == 4 && mixed[3] == json!([300, 300]), "{mixed:?}");
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn answers_are_short() {
    let same = |value: Value, said: &str| assert_eq!(crate::plain::plain(&value), said);
    same(json!({"cost": 0, "late": false, "lacks": [], "open": true, "who": "ann"}), "cost 0, open, who ann");
    same(json!({"steps": [{"by": "ann", "n": 1}, {"by": "b b", "n": null}]}), r#"steps [by n: ann 1; "b b" -]"#);
    same(json!({"a": ["x", "-", "y,z"], "b": {"c": 1}}), r#"a [x "-" "y,z"], b (c 1)"#);
    same(json!({"a": []}), "nothing");
    let many = |value: Value| json!({"all": vec![value; 5000]});
    assert!(crate::plain::plain(&many(json!(1))).ends_with("1 1 and 4900 more]"));
    assert!(crate::plain::plain(&many(json!({"a": 1, "b": "x"}))).ends_with("1 x; 1 x and 4900 more]"));
    same(json!(["x".repeat(500)]), &"x".repeat(500));
    same(json!("x".repeat(507)), &format!("\"{} .. and 7 more bytes\"", "x".repeat(500)));
    assert!(events::name(&"x".repeat(100), 100).is_ok() && events::name(&"x".repeat(101), 100).is_err());
    let said = crate::plain::plain(&json!({"text": "{e9}\" ".repeat(90_000)}));
    assert!(said.len() < 1500 && said.ends_with("more bytes\""), "{said}");
}

#[test]
fn an_answer_says_what_it_leaves_out() {
    let data = |value| crate::plain::data(value, &crate::private::Private::new("nowhere"));
    let all =
        json!({"cost":0,"late":false,"lacks":[],"none":{"a":null},"open":true,"steps":[{"by":"ann","n":null}, null]});
    assert_eq!(data(all), json!({"cost":0,"open":true,"steps":[{"by":"ann"}, null]}));
    let many = data(json!({"all":vec![1; 5000]}));
    assert_eq!((many["all"].as_array().unwrap().len(), &many["all"][100]), (101, &json!({"cut":4900})));
    assert_eq!(data(json!(["서".repeat(501)]))[0], json!({"start":"서".repeat(500),"cut":3}));
}

#[test]
fn an_error_is_one_value_with_a_code() {
    let known = json!({"error":"no_tool","tool":"x"});
    assert_eq!(crate::fault(&known.to_string()), known);
    for (said, wanted) in [
        ("a: b", json!({"error":"refused","because":"a: b"})),
        ("order_reserved: x by y", json!({"error":"order_reserved","because":"x by y"})),
        ("statement 12: no kind", json!({"error":"refused","because":"no kind","statement":12})),
        (
            "statement 2: ledger_changed: ask again",
            json!({"error":"ledger_changed","because":"ask again","statement":2}),
        ),
        ("{\"cost\":1}", json!({"error":"refused","because":"{\"cost\":1}"})),
    ] {
        assert_eq!(crate::fault(said), wanted);
    }
}

// Run by the next test: a call as a program gets it.
#[test]
fn call_child() {
    let Ok(args) = std::env::var("LINES_CALL_CHILD") else { return };
    println!();
    let done = TOOL.run(args.split_terminator('|').map(String::from).collect());
    std::process::exit(i32::from(done != std::process::ExitCode::SUCCESS));
}

#[test]
fn a_program_prints_only_values() {
    let path = file("values");
    std::fs::write(&path, "5\n7").unwrap();
    let call = |args: &str, input: &str| {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args([&*test_name(module_path!(), "call_child"), "--exact", "--nocapture", "--test-threads=1", "-q"]);
        command.env("LINES_CALL_CHILD", args).env("LINES_CACHE", format!("{path}.cache"));
        let pipes = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = pipes.spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let done = child.wait_with_output().unwrap();
        let values = |text: Vec<u8>| -> Vec<Value> {
            let text = String::from_utf8(text).unwrap();
            let lines = text.lines().filter(|line| !line.is_empty() && !line.starts_with("running "));
            lines.map(|line| line.parse().unwrap_or_else(|_| panic!("{args}: {line}"))).collect()
        };
        (done.status.success(), values(done.stdout), values(done.stderr))
    };
    let unfinished = json!({"warning":"last_line_not_counted","file":path,"count":1});
    assert_eq!(call(&format!("{path}|state"), ""), (true, vec![json!([5, 1])], vec![unfinished]));
    let removed = json!({"warning":"last_line_taken_out","file":path,"count":1});
    let (done, said, warned) = call(&format!("{path}|add|6"), "");
    assert!(done && said == [json!({"added":1})] && warned.contains(&removed), "{said:?} {warned:?}");
    let help = call("", "").1.remove(0);
    assert!(help["calls"].as_array().is_some_and(|calls| calls.len() == TOOL.questions.len()), "{help}");
    for (args, code) in
        [("nothing", "no_tool"), ("say", "no_argument"), ("add|x", "refused"), ("forget|x", "no_such_text")]
    {
        let (done, said, _) = call(&format!("{path}|{args}"), "");
        assert!(!done && said.len() == 1 && said[0]["error"] == code, "{args}: {said:?}");
    }
    let (done, said, _) = call(&format!("{path}|batch|-"), "state\nadd x\nbatch state\n");
    assert!(done && said.len() == 3 && said[0] == json!([6, 2]) && said[1]["error"] == "refused", "{said:?}");
    assert_eq!(call(&format!("{path}|batch|-"), "").1, Vec::<Value>::new());
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn nothing_prints_prose() {
    let prints = [
        "println!(\"{}\", fault(&error));",
        "eprintln!(\"{}\", json!({\"warning\":code,\"file\":file,\"count\":count}));",
        "eprintln!(\"{}\", serde_json::json!({\"round\": round, \"seed\": seed, \"test\": test}));",
        "println!(\"{{\\\"round\\\":{round},\\\"seed\\\":{seed},\\\"result\\\":{result:?}}}\");",
    ];
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src")).unwrap() {
        let path = entry.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        let used = text.split("#[test]").next().unwrap().lines().map(str::trim);
        for line in used.filter(|line| line.contains("println!(") && !path.ends_with("tests.rs")) {
            assert!(prints.contains(&line), "{path:?} prints: {line}");
        }
    }
}

#[test]
fn a_call_and_an_answer_are_one_line() {
    let calls: Vec<_> = crate::calls(" why a \n\ncount\nfind  b c").collect();
    assert_eq!(calls, [("why", "a"), ("count", ""), ("find", " b c")]);
    assert_eq!(crate::line(Ok("[1]".into())), "[1]");
    assert_eq!(crate::line(Err("a\nb".into())), r#"{"because":"a\nb","error":"refused"}"#);
}

#[test]
fn an_answer_is_out_at_once_and_what_it_says_is_kept() {
    let _alone = SAYS.lock();
    let path = file("kept-before");
    let both = [path.clone(), format!("{path}.private")];
    let number = |about: std::fs::Metadata| std::os::unix::fs::MetadataExt::ino(&about);
    let waits = || {
        let written = crate::WRITTEN.lock().unwrap();
        let written: Vec<u64> = written.iter().map(|file| number(file.metadata().unwrap())).collect();
        both.iter().filter(|path| written.contains(&number(std::fs::metadata(path).unwrap()))).count()
    };
    let mut store = Store::<Notes>::with_keys(&path, "nowhere".into());
    store.add("a \"~one\"").unwrap();
    assert_eq!((say("added 1".into()), SAID.load(Relaxed)), ("added 1".into(), NOBODY));
    assert_eq!(waits(), 0, "nobody waits for an answer");
    SAID.store(0, Relaxed);
    store.add("b \"~two\"").unwrap();
    assert_eq!(waits(), 2);
    assert_eq!(say("added 1".into()), "added 1");
    assert!(SAID.swap(NOBODY, Relaxed) >= "added 1\n".len());
    assert_eq!(waits(), 0);
    both.iter().for_each(|path| std::fs::remove_file(path).unwrap());
}

#[test]
fn large_batches_drain_by_capacity_and_keep_order_across_flushes() {
    let path = file("drained");
    let sink = File::create(&path).unwrap();
    let (out, said) = sync_channel(WAITING);
    let mut output = Output { out, writer: thread::spawn(move || give_out(&said, sink)), bytes: 0 };
    let mut expected = String::new();
    for size in [WINDOW - 1, 1, WINDOW + 1, 0, 3] {
        let mut answer = String::with_capacity(size);
        if size > WINDOW {
            answer.push_str(&"가".repeat(size / 3));
        } else if size > 0 {
            answer.push('x');
        }
        expected.push_str(&answer);
        expected.push('\n');
        output.send(answer, Vec::new());
        if size == 1 || size > WINDOW {
            assert_eq!(output.bytes, 0);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        }
    }
    drop(output.out);
    output.writer.join().unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn disconnected_output_releases_a_large_sender() {
    let (out, said) = sync_channel(WAITING);
    let writer = thread::spawn(move || drop(said));
    let mut output = Output { out, writer, bytes: 0 };
    output.send("x".repeat(WINDOW), Vec::new());
    output.send("x".repeat(WINDOW), Vec::new());
    output.writer.join().unwrap();
}
