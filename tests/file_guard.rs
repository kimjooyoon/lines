use lines::{Array, Document, Part, Signer, Store, Text};
use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};

struct Rows {
    text: Text,
    lengths: Array<u64>,
}
impl Document for Rows {
    fn new(text: Text) -> Self {
        Self { text, lengths: Array::default() }
    }
    fn text(&mut self) -> &mut Text {
        &mut self.text
    }
    fn check(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn add(&mut self, at: u64, _: &str) -> Result<(), String> {
        self.lengths.push(at);
        Ok(())
    }
    fn parts(&mut self) -> Vec<&mut dyn Part> {
        vec![&mut self.lengths]
    }
    fn signer<'a>(&self, _: &'a str) -> Signer<'a> {
        Signer::Nobody
    }
}
struct Case(PathBuf);
impl Case {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("lines-guard-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> PathBuf {
        self.0.join("entries")
    }
    fn store(&self) -> Store<Rows> {
        Store::with_keys(self.path().to_str().unwrap(), self.0.join("unused"))
            .with_cache(self.0.join("cache"))
            .with_sync()
    }
}
impl Drop for Case {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn identity(f: &File) -> (u64, u64) {
    let s = f.metadata().unwrap();
    (s.dev(), s.ino())
}
#[test]
fn explicit_folder_does_not_enable_ed25519() {
    let case = Case::new("pq-hold");
    let error = case.store().key("ann").unwrap_err();
    assert_eq!(error, "pqc_activation_required");
    assert_eq!(lines::fault(&error)["error"], error);
    assert!(!case.path().exists());
    assert!(!case.0.join("unused").exists());
}

#[test]
fn missing_stays_absent_and_default_creation_is_unchanged() {
    let c = Case::new("missing");
    let mut s = c.store().with_file_guard(|_| Ok(()));
    assert!(s.read_versioned().err().unwrap().starts_with("log: "));
    assert!(s.add("alpha").unwrap_err().starts_with("log: "));
    assert!(s.add_if("alpha", |_| panic!("no document")).is_err());
    assert!(s.add_at("alpha", "old").is_err());
    s.hold(true);
    assert!(s.add("alpha").is_err());
    s.sync().unwrap();
    assert!(!c.path().exists());
    assert!(c.store().read().err().unwrap().contains(c.path().to_str().unwrap()));
    assert_eq!(c.store().add("alpha").unwrap(), 1);
    assert_eq!(fs::read(c.path()).unwrap(), b"alpha\n");
}
#[test]
fn cached_and_retained_reads_still_require_permission() {
    let c = Case::new("read");
    fs::write(c.path(), "row\n".repeat(1024)).unwrap();
    let expected = File::open(c.path()).unwrap();
    let initial = c.store().read_versioned().unwrap().1;
    assert!(
        fs::read_dir(c.0.join("cache")).unwrap().flatten().any(|p| p.path().extension().is_some_and(|e| e == "lines"))
    );
    let allowed = Arc::new(AtomicBool::new(true));
    let pass = allowed.clone();
    let mut s = c.store().with_file_guard(move |f| {
        assert_eq!(identity(f), identity(&expected));
        if pass.load(SeqCst) { Ok(()) } else { Err("no read".into()) }
    });
    assert_eq!(s.read_versioned().unwrap().1, initial);
    assert_eq!(s.read().unwrap().lengths.len(), 1024);
    allowed.store(false, SeqCst);
    assert!(s.read().is_err());
    assert!(s.retained(&initial).is_err());
    assert!(s.stamp().is_err());
    s.reopen();
    assert!(s.read().is_err());
    allowed.store(true, SeqCst);
    assert_eq!(s.read_versioned().unwrap().1, initial);
    assert_eq!(s.add_at("last", &initial).unwrap(), c.store().read_versioned().unwrap().1);
    assert_eq!(s.read().unwrap().text.line(4096).unwrap(), "last");
}
#[test]
fn guard_checks_the_open_file_before_reading_or_writing() {
    let c = Case::new("actual");
    fs::write(c.path(), "row\n").unwrap();
    let original = File::open(c.path()).unwrap();
    let other = c.0.join("other");
    fs::write(&other, "row\n").unwrap();
    let second = File::open(&other).unwrap();
    assert_ne!(identity(&original), identity(&second));
    let mut s = c.store();
    s.read().unwrap();
    let mut s =
        s.with_file_guard(move |f| if identity(&second) == identity(f) { Ok(()) } else { Err("wrong file".into()) });
    assert!(s.read().is_err());
    assert!(s.add_if("more", |_| panic!("wrong document")).is_err());
    assert_eq!(fs::read(c.path()).unwrap(), b"row\n");
    assert_eq!(fs::read(other).unwrap(), b"row\n");
}
#[test]
fn change_during_check_cannot_append_or_trim_and_retry_replays() {
    let c = Case::new("check");
    fs::write(c.path(), b"one\npartial").unwrap();
    let original = File::open(c.path()).unwrap();
    let allowed = Arc::new(AtomicBool::new(true));
    let pass = allowed.clone();
    let mut s = c.store().with_file_guard(move |f| {
        assert_eq!(identity(f), identity(&original));
        if pass.load(SeqCst) { Ok(()) } else { Err("changed".into()) }
    });
    let err = s
        .add_if("two", |d| {
            assert_eq!(d.lengths.len(), 1);
            allowed.store(false, SeqCst);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(err, "changed");
    assert_eq!(fs::read(c.path()).unwrap(), b"one\npartial");
    allowed.store(true, SeqCst);
    assert_eq!(s.read().unwrap().lengths.len(), 1);
    assert_eq!(s.add("two").unwrap(), 1);
    assert_eq!(fs::read(c.path()).unwrap(), b"one\ntwo\n");
    assert_eq!(s.read_versioned().unwrap().1, c.store().read_versioned().unwrap().1);
}
#[test]
fn held_append_and_sync_preserve_the_accepted_prefix() {
    let c = Case::new("held");
    fs::write(c.path(), b"one\n").unwrap();
    let expected = File::open(c.path()).unwrap();
    let checks = Arc::new(AtomicUsize::new(0));
    let n = checks.clone();
    let blocked = Arc::new(AtomicBool::new(false));
    let b = blocked.clone();
    let mut s = c.store().with_file_guard(move |f| {
        assert_eq!(identity(f), identity(&expected));
        n.fetch_add(1, SeqCst);
        if b.load(SeqCst) { Err("no".into()) } else { Ok(()) }
    });
    s.hold(true);
    assert_eq!(s.add("two").unwrap(), 1);
    let seen = checks.load(SeqCst);
    blocked.store(true, SeqCst);
    assert!(s.add("three").is_err());
    assert!(checks.load(SeqCst) > seen);
    s.sync().unwrap();
    assert_eq!(fs::read(c.path()).unwrap(), b"one\ntwo\n");
    blocked.store(false, SeqCst);
    s.hold(false);
    assert_eq!(s.add("three").unwrap(), 1);
    assert_eq!(s.read_versioned().unwrap().1, c.store().read_versioned().unwrap().1);
}
