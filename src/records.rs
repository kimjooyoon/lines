//! Detached ML-DSA records. No key enrollment, signing, file writes or changes to the v1 parser.

use crate::store::{CHECKS, Read};
use crate::{Document, Signer, Text, events, sign};
use aws_lc_rs::signature::{ML_DSA_65, ML_DSA_87, ParsedPublicKey, PqdsaVerificationAlgorithm};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

struct Suite {
    id: &'static str,
    algorithm: &'static PqdsaVerificationAlgorithm,
    key_bytes: usize,
    signature_bytes: usize,
}

const CURRENT: Suite =
    Suite { id: "kimjooyoon/lines 2 ML-DSA-87", algorithm: &ML_DSA_87, key_bytes: 2592, signature_bytes: 4627 };
const ARCHIVE: Suite =
    Suite { id: "kimjooyoon/lines 2 ML-DSA-65", algorithm: &ML_DSA_65, key_bytes: 1952, signature_bytes: 3309 };

pub trait RecordDocument: Document {
    const DOMAIN: &'static str;

    fn record_signer<'a>(&self, statement: &'a str) -> Signer<'a> {
        self.signer(statement)
    }
}

/// Supply these independently of the records. The archive pin is SHA-256 of the exact v1
/// bytes, including line endings. A fresh stream pins SHA-256 of the empty string.
pub struct Pins<'a> {
    pub stream: [u8; 32],
    pub archive: [u8; 32],
    pub keys: &'a [(Signer<'a>, &'a [u8])],
}

impl<'a> Pins<'a> {
    pub fn fresh(stream: [u8; 32], keys: &'a [(Signer<'a>, &'a [u8])]) -> Self {
        Self { stream, archive: Sha256::digest([]).into(), keys }
    }
}

/// Replay in memory. A failed verification consumes the candidate state. Only a complete
/// replay at an independently expected tip can yield the document.
pub struct Records<D> {
    suite: &'static Suite,
    document: D,
    keys: BTreeMap<String, ParsedPublicKey>,
    head: [u8; 32],
    advanced: bool,
}

fn role(signer: Signer<'_>) -> Result<&str, String> {
    match signer {
        Signer::Admin => Ok(""),
        Signer::Name(name) if events::new_name(name, events::NAME) && !name.starts_with('.') => Ok(name),
        _ => Err("record_role".into()),
    }
}

impl<D: RecordDocument> Records<D> {
    pub const SUITE: &'static str = CURRENT.id;

    pub fn new(pins: Pins<'_>, archive: &str) -> Result<Self, String> {
        Self::open(&CURRENT, pins, archive)
    }

    /// Verify a closed v2 ML-DSA-65 overlay only. No state for further appends is returned.
    pub fn replay_ml_dsa_65<'a>(
        pins: Pins<'_>,
        archive: &str,
        records: impl IntoIterator<Item = (&'a str, &'a [u8])>,
        expected: [u8; 32],
    ) -> Result<D, String> {
        let start = Self::open(&ARCHIVE, pins, archive)?;
        records.into_iter().try_fold(start, |state, (line, sig)| state.verify(line, sig))?.finish(expected)
    }

    fn open(suite: &'static Suite, pins: Pins<'_>, archive: &str) -> Result<Self, String> {
        if D::DOMAIN.is_empty() || pins.stream == [0; 32] || pins.keys.is_empty() {
            return Err("record_scope".into());
        }
        if (!archive.is_empty() && !archive.ends_with('\n'))
            || pins.archive != <[u8; 32]>::from(Sha256::digest(archive))
        {
            return Err("record_archive".into());
        }
        let mut raw = BTreeMap::new();
        let mut unique = BTreeSet::new();
        for &(signer, key) in pins.keys {
            if key.len() != suite.key_bytes
                || key.iter().all(|&b| b == 0)
                || !unique.insert(key)
                || raw.insert(role(signer)?, key).is_some()
            {
                return Err("record_pin".into());
            }
        }
        let mut root = Sha256::new();
        root.update(suite.id);
        root.update(b" pins\n");
        root.update(Sha256::digest(D::DOMAIN));
        root.update(pins.stream);
        root.update(pins.archive);
        let mut keys = BTreeMap::new();
        for (name, key) in raw {
            root.update([name.len() as u8]);
            root.update(name);
            root.update(key);
            keys.insert(name.to_owned(), ParsedPublicKey::new(suite.algorithm, key).map_err(|_| "record_pin")?);
        }
        let mut document = D::new(Text::Memory(archive.to_owned()));
        let mut read = Read::default();
        let mut checks = Vec::new();
        for line in archive.split_inclusive('\n') {
            checks.extend(read.add(&mut document, read.length, line)?);
            if checks.len() == CHECKS {
                sign::verify(&checks)?;
                checks.clear();
            }
        }
        sign::verify(&checks)?;
        if !archive.is_empty() && !read.keys.has_admin() {
            return Err("record_unsigned_archive".into());
        }
        document.settle();
        Ok(Self { suite, document, keys, head: root.finalize().into(), advanced: false })
    }

    fn request(&self, statement: &str) -> Result<(&ParsedPublicKey, Vec<u8>), String> {
        if statement.len() > D::LONGEST_LINE
            || statement.contains(['\r', '\n', '\0'])
            || sign::is_empty(statement)
            || sign::is_key(statement)
            || sign::split(statement).1.is_some()
        {
            return Err("record_statement".into());
        }
        let name = role(self.document.record_signer(statement))?;
        let key = self.keys.get(name).ok_or("record_unpinned")?;
        let message = [
            self.suite.id.as_bytes(),
            b" record\n",
            &self.head,
            &[name.len() as u8],
            name.as_bytes(),
            statement.as_bytes(),
        ]
        .concat();
        Ok((key, message))
    }

    /// The exact message for an external signer, with the default empty ML-DSA context.
    pub fn message(&self, statement: &str) -> Result<Vec<u8>, String> {
        let (_, message) = self.request(statement)?;
        self.document.check(statement)?;
        Ok(message)
    }

    pub fn verify(mut self, statement: &str, signature: &[u8]) -> Result<Self, String> {
        if signature.len() != self.suite.signature_bytes {
            return Err("record_signature".into());
        }
        let (key, message) = self.request(statement)?;
        key.verify_sig(&message, signature).map_err(|_| "record_signature")?;
        if !D::VALIDATES_ON_ADD {
            self.document.check(statement)?;
        }
        let Text::Memory(text) = self.document.text() else { return Err("record_text".into()) };
        let at = text.len() as u64;
        text.push_str(statement);
        text.push('\n');
        self.document.add(at, statement)?;
        self.head = Sha256::new().chain_update(message).chain_update(signature).finalize().into();
        self.advanced = true;
        Ok(self)
    }

    pub fn tip(&self) -> [u8; 32] {
        self.head
    }

    pub fn finish(mut self, expected: [u8; 32]) -> Result<D, String> {
        if !self.advanced || expected != self.head {
            return Err("record_tip".into());
        }
        self.document.settle();
        Ok(self.document)
    }
}
