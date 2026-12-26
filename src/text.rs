use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::ops::ControlFlow;
use std::ops::Range;
use std::os::unix::fs::FileExt;

use sha2::digest::Output;
use sha2::{Digest, Sha256};

use crate::sign;

pub enum Text {
    File(File),
    Memory(String),
    Supposed(Box<Text>, u64, String),
}

impl Text {
    fn read_at(&self, buffer: &mut [u8], at: u64) -> Result<usize> {
        match self {
            Text::File(file) => loop {
                match file.read_at(buffer, at) {
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    result => return result,
                }
            },
            Text::Memory(text) => Ok(copy(text, at, buffer)),
            Text::Supposed(text, end, _) if at < *end => {
                let length = (end - at).min(buffer.len() as u64) as usize;
                text.read_at(&mut buffer[..length], at)
            }
            Text::Supposed(_, end, more) => Ok(copy(more, at - end, buffer)),
        }
    }

    pub fn lines(&self, between: Range<u64>, mut each: impl FnMut(u64, &str)) -> Result<u64> {
        self.raw_lines(between, |at, raw| each(at, statement(raw)))
    }

    fn line_end(&self, start: u64, end: u64) -> Result<Option<u64>> {
        let mut from = start;
        let mut first = [0; 4096];
        let mut rest = Vec::new();
        while from < end {
            let buffer = if from == start {
                &mut first[..]
            } else {
                rest.resize(1 << 16, 0);
                &mut rest[..]
            };
            let room = (end - from).min(buffer.len() as u64) as usize;
            let read = self.read_at(&mut buffer[..room], from)?;
            if read == 0 {
                break;
            }
            if buffer[..read].contains(&b'\n') {
                let i = buffer[..read].iter().position(|&b| b == b'\n').unwrap();
                return Ok(Some(from + i as u64 + 1));
            }
            from += read as u64;
        }
        Ok(None)
    }

    pub fn lines_until(&self, between: Range<u64>, mut visit: impl FnMut(u64, &str) -> ControlFlow<()>) -> Result<u64> {
        self.walk(between, 1024, |at, line| visit(at, statement(line)))
    }

    pub(crate) fn raw_lines(&self, between: Range<u64>, mut each: impl FnMut(u64, &str)) -> Result<u64> {
        self.walk(between, 1 << 16, |at, line| {
            each(at, line);
            ControlFlow::Continue(())
        })
    }

    fn walk(&self, between: Range<u64>, block: u64, mut each: impl FnMut(u64, &str) -> ControlFlow<()>) -> Result<u64> {
        let size = between.end.saturating_sub(between.start).min(block) as usize;
        let mut page = [0; 1024];
        let mut large = if size > page.len() { vec![0; size] } else { Vec::new() };
        let (mut held, mut at) = (0, between.start);
        while at + (held as u64) < between.end {
            let mut buffer = if large.is_empty() { &mut page[..size] } else { &mut large[..] };
            if held == buffer.len() {
                let Some(end) = self.line_end(at + held as u64, between.end)? else {
                    return Ok(at);
                };
                let size = usize::try_from(end - at).map_err(Error::other)?;
                large.try_reserve_exact(size - large.len()).map_err(Error::other)?;
                if large.is_empty() {
                    large.extend_from_slice(&page[..held]);
                }
                large.resize(size, 0);
                buffer = &mut large[..];
            }
            let from = at + held as u64;
            let room = (buffer.len() - held).min(between.end.saturating_sub(from).try_into().unwrap_or(usize::MAX));
            let read = self.read_at(&mut buffer[held..held + room], from)?;
            let seen = held + read;
            let whole = buffer[held..seen].iter().rposition(|byte| *byte == b'\n').map_or(0, |last| held + last + 1);
            let lines = std::str::from_utf8(&buffer[..whole]).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
            for line in lines.split_inclusive('\n') {
                if each(at, line).is_break() {
                    return Ok(at);
                }
                at += line.len() as u64;
            }
            if read == 0 {
                return Ok(at);
            }
            buffer.copy_within(whole..seen, 0);
            held = seen - whole;
        }
        Ok(at)
    }

    pub fn line(&self, at: u64) -> Result<String> {
        let mut first = [0; 512];
        let n = self.read_at(&mut first, at)?;
        if n == 0 {
            return Ok(String::new());
        }
        if let Some(end) = first[..n].iter().position(|b| *b == b'\n') {
            let line = std::str::from_utf8(&first[..end]).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
            return Ok(statement(line).to_owned());
        }
        let mut line = first[..n].to_vec();
        let mut buffer = [0; 8192];
        loop {
            let read = self.read_at(&mut buffer, at + line.len() as u64)?;
            let end = buffer[..read].iter().position(|byte| *byte == b'\n');
            line.extend_from_slice(&buffer[..end.unwrap_or(read)]);
            if end.is_some() || read == 0 {
                break;
            }
        }
        let mut line = String::from_utf8(line).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
        line.truncate(statement(&line).len());
        Ok(line)
    }

    pub(crate) fn hash(&self, mut hash: Sha256, mut at: u64, length: u64) -> Result<Output<Sha256>> {
        let mut buffer = vec![0; (length - at).min(1 << 16) as usize];
        while at < length {
            let wanted = (length - at).min(buffer.len() as u64) as usize;
            let read = self.read_at(&mut buffer[..wanted], at)?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
            at += read as u64;
        }
        Ok(hash.finalize())
    }
}

fn copy(text: &str, at: u64, buffer: &mut [u8]) -> usize {
    let rest = text.as_bytes().get(at as usize..).unwrap_or(&[]);
    let length = rest.len().min(buffer.len());
    buffer[..length].copy_from_slice(&rest[..length]);
    length
}

fn statement(raw: &str) -> &str {
    let (statement, _) = sign::split(raw);
    if sign::is_key(statement) { "" } else { statement }
}

#[test]
fn bounded_reads_stop_before_partial_records_across_a_join() {
    let bytes = "skip\n한글\na\nlast\n";
    for (join, _) in bytes.char_indices() {
        let text = Text::Supposed(Box::new(Text::Memory(bytes.into())), join as u64, bytes[join..].into());
        for start in [0, 5, 12, 14, bytes.len(), bytes.len() + 1] {
            for end in 0..=bytes.len() + 2 {
                let mut rows = String::new();
                let at = text
                    .raw_lines(start as u64..end as u64, |pos, raw| {
                        assert_eq!(pos as usize, start + rows.len());
                        rows.push_str(raw);
                    })
                    .unwrap();
                let range = bytes.as_bytes().get(start..end.min(bytes.len())).unwrap_or_default();
                let whole = range.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
                assert_eq!(rows.as_bytes(), &range[..whole]);
                assert_eq!(at as usize, start + whole);
            }
        }
    }
}

#[test]
fn replay_stops_at_the_last_terminator_across_buffers_and_ranges() {
    let block = 1 << 16;
    for n in [block - 1, block, block + 1, 2 * block, 3 * block + 7] {
        let long = "x".repeat(n);
        let body = format!("a\n{long}\n한글\n{long}");
        let last = (body.len() - n) as u64;
        let text = Text::Memory(body);
        for end in [n as u64 + 2, n as u64 + 3, last - 1, last, u64::MAX] {
            let mut rows = vec![];
            let at = text.raw_lines(2..end, |start, line| rows.push((start, line.len()))).unwrap();
            let mut want = vec![];
            if end >= n as u64 + 3 {
                want.push((2, n + 1));
            }
            if end >= last {
                want.push((n as u64 + 3, 7));
            }
            assert_eq!(rows, want);
            assert_eq!(at, want.last().map_or(2, |(pos, len)| pos + *len as u64));
        }
    }
}

#[test]
fn a_long_supposed_line_can_end_after_the_join() {
    let prefix = "x".repeat(70000);
    let text = Text::Supposed(Box::new(Text::Memory(prefix.clone())), 70000, "가\nb\n".into());
    let mut rows = vec![];
    let at = text.raw_lines(0..u64::MAX, |pos, line| rows.push((pos, line.to_owned()))).unwrap();
    assert_eq!(rows, [(0, format!("{prefix}가\n")), (70004, "b\n".into())]);
    assert_eq!(at, 70006);
}

#[test]
fn invalid_utf8_in_a_torn_file_is_checked_only_when_complete() {
    use std::io::Write;
    let path = std::env::temp_dir().join(format!("tail-{}", std::process::id()));
    let mut out = File::create_new(&path).unwrap();
    let text = Text::File(File::open(&path).unwrap());
    std::fs::remove_file(path).unwrap();
    out.write_all(b"a\n").unwrap();
    out.write_all(&vec![0xff; 200000]).unwrap();
    assert_eq!(text.raw_lines(0..u64::MAX, |_, line| assert_eq!(line, "a\n")).unwrap(), 2);
    out.write_all(b"\n").unwrap();
    assert_eq!(text.raw_lines(2..u64::MAX, |_, _| panic!()).unwrap_err().kind(), ErrorKind::InvalidData);
}

#[test]
fn bounded_visitor_returns_the_first_unvisited_offset() {
    use ControlFlow::{Break, Continue};
    for size in [0, 511, 1023, 1024, 1025, 65535, 65536, 65537] {
        let raw = format!("a\n{}\n\u{d55c}\r\nkey account x\ndone\ntail", "x".repeat(size));
        for join in [0, 1, size + 1, raw.len()] {
            let text = Text::Supposed(Box::new(Text::Memory(raw[..join].into())), join as u64, raw[join..].into());
            let mut all = vec![];
            let span = 0..raw.len() as u64;
            let end = text.lines(span.clone(), |at, line| all.push((at, line.to_owned()))).unwrap();
            for take in 0..=all.len() {
                let mut seen = vec![];
                let next = text
                    .lines_until(span.clone(), |at, line| {
                        if seen.len() == take {
                            return Break(());
                        }
                        seen.push((at, line.to_owned()));
                        Continue(())
                    })
                    .unwrap();
                assert_eq!(next, all.get(take).map_or(end, |r| r.0));
                assert_eq!(seen, all[..take]);
                let last = text
                    .lines_until(next..span.end, |at, line| {
                        seen.push((at, line.to_owned()));
                        Continue(())
                    })
                    .unwrap();
                assert_eq!(end, last);
                assert_eq!(seen, all);
            }
        }
    }
}

#[test]
fn stopped_page_defers_unvisited_block_errors_only() {
    let path = std::env::temp_dir().join(format!("unvisited-{}", std::process::id()));
    let mut data = b"a\n".repeat(40000);
    data.extend([255, b'\n']);
    std::fs::write(&path, data).unwrap();
    let text = Text::File(File::open(&path).unwrap());
    std::fs::remove_file(&path).unwrap();
    let end = 1 << 20;
    let next = text
        .lines_until(0..end, |at, _| if at == 16 { ControlFlow::Break(()) } else { ControlFlow::Continue(()) })
        .unwrap();
    assert_eq!(next, 16);
    assert!(text.lines_until(next..end, |_, _| ControlFlow::Continue(())).is_err());
    assert!(text.lines(0..end, |_, _| {}).is_err());
}

#[test]
fn page_growth_keeps_prefixes_and_skips_incomplete_tails() {
    let mut content = String::new();
    let mut expected = Vec::new();
    for n in [32, 1024, 1025, 5119, 5120, 5121, 65535, 65536, 65537, 131077, 2] {
        expected.push((content.len() as u64, n - 1));
        content.push_str(&"a".repeat(n - 1));
        content.push('\n');
    }
    let end = content.len() as u64;
    content.push_str(&"b".repeat(144000));
    for split in [1, 1024, 4097, 5121, 65537, 131077, end as usize + 1] {
        let text =
            Text::Supposed(Box::new(Text::Memory(content[..split].into())), split as u64, content[split..].into());
        let mut got = Vec::new();
        let mut at = 0;
        for _ in 0..=expected.len() {
            let before = got.len();
            let next = text
                .lines_until(at..u64::MAX, |pos, line| {
                    if got.len() > before {
                        return ControlFlow::Break(());
                    }
                    got.push((pos, line.len()));
                    ControlFlow::Continue(())
                })
                .unwrap();
            assert!(next > at || at == end);
            at = next;
        }
        assert_eq!(got, expected);
        assert_eq!(at, end);
    }
}
