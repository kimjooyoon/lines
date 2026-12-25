use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::sync::OnceLock;
use std::thread;

use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::events;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Signer<'a> {
    Nobody,
    Admin,
    Name(&'a str),
}

#[derive(Default)]
pub struct Keys {
    started: bool,
    admin: Option<String>,
    known: HashMap<String, Known>,
}

struct Known {
    bytes: [u8; 32],
    /// The point that these bytes say, from the first line that it signs on.
    key: OnceLock<Box<VerifyingKey>>,
}

impl Known {
    fn new(bytes: [u8; 32]) -> Self {
        Known { bytes, key: OnceLock::new() }
    }

    fn key(&self) -> Result<&VerifyingKey, String> {
        if let Some(key) = self.key.get() {
            return Ok(key);
        }
        #[cfg(test)]
        crate::tests::POINTS.set(crate::tests::POINTS.get() + 1);
        let key = VerifyingKey::from_bytes(&self.bytes).map_err(|e| e.to_string())?;
        Ok(self.key.get_or_init(|| Box::new(key)))
    }
}

pub struct Check {
    line: usize,
    key: VerifyingKey,
    message: Vec<u8>,
    signature: Signature,
}

pub fn split(line: &str) -> (&str, Option<&str>) {
    let line = line.trim_end_matches(['\n', '\r']);
    let is_signature = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    match line.len().checked_sub(130).and_then(|at| line.split_at_checked(at)) {
        Some((statement, rest)) if rest.starts_with(" ~") && is_signature(&rest[2..]) => (statement, Some(&rest[2..])),
        _ => (line, None),
    }
}

pub fn is_key(statement: &str) -> bool {
    statement
        .trim_start()
        .strip_prefix("key")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

impl Keys {
    pub(crate) fn has_admin(&self) -> bool {
        self.admin.is_some()
    }

    pub fn save(&self) -> String {
        let mut text = format!("{} {}\n", self.started, self.admin.as_deref().unwrap_or(""));
        self.known.iter().for_each(|(name, key)| text += &format!("{name} {}\n", to_hex(&key.bytes)));
        text
    }

    pub fn open(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let (started, admin) = lines.next()?.split_once(' ')?;
        let known =
            |line: &str| line.split_once(' ').and_then(|(name, key)| Some((name.into(), Known::new(from_hex(key)?))));
        let admin = (!admin.is_empty()).then(|| admin.to_string());
        Some(Keys { started: started == "true", admin, known: lines.map(known).collect::<Option<_>>()? })
    }

    pub fn has(&self, statement: &str) -> bool {
        parse_key(statement)
            .is_ok_and(|(name, key)| self.known.get(&name).is_some_and(|known| known.bytes == *key.as_bytes()))
    }

    pub fn signer<'a>(
        &self,
        statement: &'a str,
        signer: impl FnOnce(&'a str) -> Signer<'a>,
    ) -> Result<Option<(String, VerifyingKey)>, String> {
        if is_empty(statement) {
            return Ok(None);
        }
        let Some(admin) = &self.admin else {
            return match is_key(statement) {
                true if self.started => Err("a key has to be the first statement, or come after one that was".into()),
                true => parse_key(statement).map(Some),
                false => Ok(None),
            };
        };
        if is_key(statement) {
            parse_key(statement)?;
        }
        let name = match if is_key(statement) { Signer::Admin } else { signer(statement) } {
            Signer::Nobody => return Ok(None),
            Signer::Admin => admin,
            Signer::Name(name) => name,
        };
        let key = self.known.get(name).ok_or_else(|| format!("{name} has no key here; {admin} can add one"))?;
        Ok(Some((name.into(), *key.key()?)))
    }

    pub fn add<'a>(
        &mut self,
        number: usize,
        statement: &'a str,
        signature: Option<&str>,
        signer: impl FnOnce(&'a str) -> Signer<'a>,
        above: &Sha256,
    ) -> Result<Option<Check>, String> {
        let check = match (self.signer(statement, signer)?, signature) {
            (None, None) => None,
            (None, Some(_)) => return Err("this line has a signature, but needs none".into()),
            (Some((name, _)), None) => return Err(format!("{name} has to sign this")),
            (Some((_, key)), Some(signature)) => {
                let signature = Signature::from_bytes(&from_hex(signature).ok_or("the signature isn't one")?);
                Some(Check { line: number, key, message: message(above, statement), signature })
            }
        };
        if is_key(statement) {
            let (name, key) = parse_key(statement)?;
            self.admin.get_or_insert(name.clone());
            self.known.insert(name, Known::new(key.to_bytes()));
        }
        self.started |= !is_empty(statement);
        Ok(check)
    }

    pub fn sign<'a>(
        &self,
        batch: &mut Batch,
        statement: &'a str,
        signer: impl FnOnce(&'a str) -> Signer<'a>,
        above: &Sha256,
    ) -> Result<std::borrow::Cow<'a, str>, String> {
        let Some((name, key)) = self.signer(statement, signer)? else { return Ok(statement.into()) };
        let own = batch.load(&name)?;
        if own.verifying_key() != key {
            return Err(format!("the key of {name} that is here isn't the one in the document"));
        }
        let signature = own.sign(&message(above, statement));
        Ok(format!("{statement} ~{}", to_hex(&signature.to_bytes())).into())
    }

    pub fn owns<'a>(&self, folder: &Path, statement: &'a str, signer: impl FnOnce(&'a str) -> Signer<'a>) -> bool {
        let is_here = |name: &str| match (read_key(folder, name), self.known.get(name)) {
            (Ok(Some(own)), Some(known)) => *own.verifying_key().as_bytes() == known.bytes,
            _ => false,
        };
        match self.signer(statement, signer) {
            Ok(Some((name, _))) => is_here(&name) || self.admin.as_deref().is_some_and(is_here),
            Ok(None) => true,
            Err(_) => false,
        }
    }
}

pub fn verify(checks: &[Check]) -> Result<(), String> {
    let workers = thread::available_parallelism().map_or(1, |n| n.get());
    let wrong = |part: &[Check]| {
        part.iter().find(|c| c.key.verify_strict(&c.message, &c.signature).is_err()).map(|check| check.line)
    };
    let first = match checks.len() {
        0..32 => wrong(checks),
        length => thread::scope(|scope| {
            let parts = checks.chunks(length.div_ceil(workers));
            let running: Vec<_> = parts.map(|part| scope.spawn(move || wrong(part))).collect();
            running.into_iter().filter_map(|part| part.join().expect("no panic")).min()
        }),
    };
    first.map_or(Ok(()), |line| Err(format!("line {line}: the signature is wrong")))
}

/// The name and the key of a statement `key NAME KEY ID`, if a document would take it.
pub fn key_of(statement: &str) -> Result<(String, [u8; 32]), String> {
    parse_key(statement).map(|(name, key)| (name, key.to_bytes()))
}

/// Whether this key signed this statement with the given text above it, as `verify` decides it for a whole document. For
/// who has no more of the document than `above`, the running hash of all of it before this line.
pub fn is_signed(key: &[u8; 32], above: &Sha256, statement: &str, signature: &str) -> bool {
    let key = VerifyingKey::from_bytes(key).ok().filter(|key| !key.is_weak());
    key.zip(from_hex(signature)).is_some_and(|(key, signature)| {
        key.verify_strict(&message(above, statement), &Signature::from_bytes(&signature)).is_ok()
    })
}

pub fn key_statement(folder: &Path, about: &str) -> Result<String, String> {
    let (name, given) = about.split_once(' ').map_or((about, None), |(name, key)| (name, Some(key)));
    let failed = |e: std::io::Error| format!("{}: {e}", folder.display());
    check_name(name)?;
    if given.is_none() && read_key(folder, name)?.is_none() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(folder).map_err(failed)?;
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(folder.join(name));
        let secret = to_hex(&random::<32>().map_err(failed)?);
        file.as_mut().map_err(|e| format!("{name}: {e}"))?.write_all(secret.as_bytes()).map_err(failed)?;
    }
    let key = match given {
        Some(key) => key.to_string(),
        None => to_hex(read_key(folder, name)?.ok_or("the key is gone")?.verifying_key().as_bytes()),
    };
    let statement = format!("key {name} {key} {}", to_hex(&random::<8>().map_err(failed)?));
    parse_key(&statement).map(|_| statement)
}

pub(crate) struct Batch<'a> {
    folder: &'a Path,
    last: Option<SigningKey>,
}

impl<'a> Batch<'a> {
    pub fn new(folder: &'a Path) -> Self {
        Self { folder, last: None }
    }

    fn load(&mut self, name: &str) -> Result<&SigningKey, String> {
        let bytes = read_secret(self.folder, name)?
            .ok_or_else(|| format!("{name} has to sign this, and their key isn't here"))?;
        if self.last.as_ref().is_some_and(|key| !bool::from(key.as_bytes().ct_eq(&*bytes))) {
            self.last = None;
        }
        Ok(self.last.get_or_insert_with(|| SigningKey::from_bytes(&bytes)))
    }
}

fn read_key(folder: &Path, name: &str) -> Result<Option<SigningKey>, String> {
    Ok(read_secret(folder, name)?.map(|bytes| SigningKey::from_bytes(&bytes)))
}

fn read_secret(folder: &Path, name: &str) -> Result<Option<Zeroizing<[u8; 32]>>, String> {
    check_name(name)?;
    let path = folder.join(name);
    match fs::read_to_string(&path) {
        Ok(secret) => {
            let secret = Zeroizing::new(secret);
            let mut bytes = Zeroizing::new([0; 32]);
            if decode_hex(secret.trim(), &mut *bytes).is_none() {
                return Err(format!("{} isn't a key", path.display()));
            }
            Ok(Some(bytes))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

fn parse_key(statement: &str) -> Result<(String, VerifyingKey), String> {
    let words: Vec<&str> = statement.split_whitespace().collect();
    let ["key", name, key, _id] = words[..] else { return Err("a key is written `key NAME KEY ID`".into()) };
    check_name(name)?;
    let key = from_hex(key).and_then(|key| VerifyingKey::from_bytes(&key).ok()).filter(|key| !key.is_weak());
    Ok((name.into(), key.ok_or(format!("the key of {name} isn't one"))?))
}

fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.starts_with('.') {
        return Err(format!("{name} isn't a name: it starts with a letter or a digit"));
    }
    events::name(name, events::NAME).map(|_| ())
}

pub fn is_empty(line: &str) -> bool {
    let line = line.trim_start();
    line.is_empty() || line.starts_with('#')
}

fn message(above: &Sha256, statement: &str) -> Vec<u8> {
    [b"kimjooyoon/lines 1\n", above.clone().finalize().as_slice(), statement.as_bytes()].concat()
}

pub fn random<const N: usize>() -> std::io::Result<[u8; N]> {
    let mut bytes = [0; N];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 15) as usize] as char);
    }
    out
}

pub fn from_hex<const N: usize>(hex: &str) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    decode_hex(hex, &mut bytes)?;
    Some(bytes)
}

fn decode_hex(hex: &str, bytes: &mut [u8]) -> Option<()> {
    if hex.len() != bytes.len() * 2 {
        return None;
    }
    for (out, pair) in bytes.iter_mut().zip(hex.as_bytes().as_chunks::<2>().0) {
        *out = ((pair[0] as char).to_digit(16)? * 16 + (pair[1] as char).to_digit(16)?) as u8;
    }
    Some(())
}

#[test]
fn key_and_comment_boundaries_match_unicode_words() {
    for left in ["", " ", "\t", "\u{2003}", "\r\n", "가", "#", "\u{200b}"] {
        for word in ["key", "Key", "keys", "key#", "reuse", "#", ""] {
            for right in ["", "x", " a", "\t나", "\u{a0}김", "\u{200b}", "\n", "가"] {
                let line = format!("{left}{word}{right}");
                let first = line.split_whitespace().next();
                assert_eq!(is_key(&line), first == Some("key"), "{line:?}");
                assert_eq!(is_empty(&line), first.is_none_or(|w| w.starts_with('#')), "{line:?}");
            }
        }
    }
}

#[test]
fn batch_rechecks_key_files_and_registered_keys() {
    let folder = std::env::temp_dir().join(format!("lines-key-recheck-{}", std::process::id()));
    let mut keys = Keys::default();
    let mut batch = Batch::new(&folder);
    let mut above = Sha256::new();
    let mut checks = Vec::new();
    let mut add = |statement: &str, batch: &mut Batch| {
        let signed = keys.sign(batch, statement, |_| Signer::Name("ann"), &above)?;
        let (line, sig) = split(&signed);
        checks.push(keys.add(checks.len() + 1, line, sig, |_| Signer::Name("ann"), &above)?.unwrap());
        above.update(signed.as_bytes());
        above.update(b"\n");
        Ok::<_, String>(())
    };
    add(&key_statement(&folder, "boss").unwrap(), &mut batch).unwrap();
    add(&key_statement(&folder, "ann").unwrap(), &mut batch).unwrap();
    add("one", &mut batch).unwrap();
    add("two", &mut batch).unwrap();
    let path = folder.join("ann");
    let old = folder.join("old");
    fs::rename(&path, &old).unwrap();
    assert!(add("gone", &mut batch).unwrap_err().contains("isn't here"));
    fs::write(&path, "bad").unwrap();
    assert!(add("bad", &mut batch).unwrap_err().contains("isn't a key"));
    fs::remove_file(&path).unwrap();
    let replacement = key_statement(&folder, "ann").unwrap();
    assert!(add("changed", &mut batch).unwrap_err().contains("isn't the one"));
    add(&replacement, &mut batch).unwrap();
    add("new", &mut batch).unwrap();
    fs::rename(old, path).unwrap();
    assert!(add("stale", &mut batch).unwrap_err().contains("isn't the one"));
    verify(&checks).unwrap();
    assert_eq!(checks.len(), 6);
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn one_signature_is_checked_as_in_a_document() {
    let folder = std::env::temp_dir().join(format!("lines-one-signature-{}", std::process::id()));
    let (mut keys, mut batch, mut above) = (Keys::default(), Batch::new(&folder), Sha256::new());
    let names = ["boss", "ann", "bob"].map(|name| key_statement(&folder, name).unwrap());
    let known = names.each_ref().map(|statement| key_of(statement).unwrap());
    let mut lines = names.to_vec();
    lines.extend(["one", "two", "one"].map(String::from));
    let mut earlier: Vec<(Sha256, String, String)> = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let signer = |_| Signer::Name("ann");
        let signed = keys.sign(&mut batch, line, signer, &above).unwrap().into_owned();
        let (statement, signature) = split(&signed);
        let signature = signature.unwrap();
        let by = if at < 3 { 0 } else { 1 };
        // Every other way: another key, text, signature or place. The document says the same of each.
        let mut tries = vec![(statement.to_string(), signature.to_string())];
        tries.push((format!("{statement} "), signature.into()));
        for (at, _) in signature.char_indices().step_by(9) {
            let other = if &signature[at..=at] == "0" { "1" } else { "0" };
            tries.push((statement.into(), format!("{}{other}{}", &signature[..at], &signature[at + 1..])));
        }
        tries.extend(earlier.iter().map(|(_, _, signature)| (statement.into(), signature.clone())));
        tries.extend(["", "zz", &signature[1..]].map(|wrong| (statement.into(), wrong.into())));
        for (nth, (statement, signature)) in tries.iter().enumerate() {
            let document = Keys::open(&keys.save()).unwrap().add(1, statement, Some(signature), signer, &above);
            let is_right = document.is_ok_and(|check| verify(&[check.unwrap()]).is_ok());
            assert_eq!(is_signed(&known[by].1, &above, statement, signature), is_right, "{statement} {signature}");
            assert_eq!(is_right, nth == 0);
        }
        assert!(!is_signed(&known[2].1, &above, statement, signature));
        for (before, _, _) in &earlier {
            assert!(!is_signed(&known[by].1, before, statement, signature));
        }
        keys.add(at + 1, statement, Some(signature), signer, &above).unwrap();
        earlier.push((above.clone(), statement.into(), signature.into()));
        above.update(signed.as_bytes());
        above.update(b"\n");
    }
    // With a key of small order anybody can write a signature that fits.
    let weak: [u8; 32] = std::array::from_fn(|i| u8::from(i == 0));
    assert!(key_of(&format!("key eve {} 00", to_hex(&weak))).is_err());
    assert!(!is_signed(&weak, &above, "one", &(to_hex(&weak) + &"0".repeat(64))));
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn each_key_is_decompressed_once_however_the_signers_alternate() {
    use crate::tests::POINTS;
    let folder = std::env::temp_dir().join(format!("lines-key-points-{}", std::process::id()));
    let mut batch = Batch::new(&folder);
    let mut above = Sha256::new();
    let who = |line: &str| if line.len().is_multiple_of(2) { Signer::Name("ann") } else { Signer::Name("bob") };
    let add = |keys: &mut Keys, line: &str, batch: &mut Batch, above: &mut Sha256| {
        let signed = keys.sign(batch, line, |_| who(line), above).unwrap();
        let (statement, signature) = split(&signed);
        let check = keys.add(1, statement, signature, |_| who(line), above).unwrap().unwrap();
        verify(std::slice::from_ref(&check)).unwrap();
        above.update(signed.as_bytes());
        check
    };
    let mut keys = Keys::default();
    for name in ["boss", "ann", "bob"] {
        add(&mut keys, &key_statement(&folder, name).unwrap(), &mut batch, &mut above);
    }
    let count = |keys: &mut Keys, batch: &mut Batch, above: &mut Sha256| {
        POINTS.set(0);
        (0..100).for_each(|i| _ = add(keys, &"x".repeat(1 + i % 7), batch, above));
        POINTS.get()
    };
    assert_eq!(count(&mut keys, &mut batch, &mut above), 2);
    assert_eq!(count(&mut keys, &mut batch, &mut above), 0);
    let mut opened = Keys::open(&keys.save()).unwrap();
    assert_eq!(count(&mut opened, &mut batch, &mut above), 2);
    // A new key of the same name takes the place of the old one at once.
    let old = add(&mut keys, "xx", &mut batch, &mut above);
    fs::remove_file(folder.join("ann")).unwrap();
    add(&mut keys, &key_statement(&folder, "ann").unwrap(), &mut batch, &mut above);
    let new = add(&mut keys, "xx", &mut batch, &mut above);
    assert_ne!(old.key, new.key);
    assert!(verify(&[Check { key: old.key, ..new }]).is_err());
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn hex_rejects_invalid_bytes_and_lengths() {
    let data = std::array::from_fn::<_, 256, _>(|i| i as u8);
    let text = to_hex(&data);
    assert_eq!(from_hex(&text), Some(data));
    assert_eq!(from_hex(&text.to_ascii_uppercase()), Some(data));
    for invalid in ["", "0", "000", "0g", "xx", "é", "00\n"] {
        assert_eq!(from_hex::<1>(invalid), None);
    }
}
