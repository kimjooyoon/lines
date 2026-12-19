//! Gives the code a name, `$SOURCE`: the hash of all that is compiled but for the tests. What one program knows of a
//! document is of use to another one if both read documents in the same way, and only then.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::{fs, io};

fn main() -> io::Result<()> {
    println!("cargo::rerun-if-changed=src");
    println!("cargo::rerun-if-changed=Cargo.toml");
    let files = fs::read_dir("src")?.map(|file| Ok(file?.path())).collect::<io::Result<Vec<_>>>()?;
    let mut files: Vec<_> = files.into_iter().filter(|file| !file.ends_with("tests.rs")).collect();
    files.push("Cargo.toml".into());
    files.sort();
    let mut hasher = DefaultHasher::new();
    for file in files {
        // (a folder in there is an error, as it would hide code from this)
        (&file, fs::read(&file)?).hash(&mut hasher);
    }
    println!("cargo::rustc-env=SOURCE={:016x}", hasher.finish());
    Ok(())
}
