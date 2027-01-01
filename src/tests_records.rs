use super::{Numbers, clean, numbers, signed};
use crate::records::{Pins, RecordDocument, Records};
use crate::{Signer, Text};
use aws_lc_rs::signature::{KeyPair, ML_DSA_87_SIGNING, PqdsaKeyPair};
use sha2::{Digest, Sha256};

impl RecordDocument for Numbers {
    const DOMAIN: &'static str = "numbers";
}

fn key(byte: u8) -> PqdsaKeyPair {
    PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &[byte; 32]).unwrap()
}

fn signature(key: &PqdsaKeyPair, message: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; 4627];
    assert_eq!(key.sign(message, &mut bytes).unwrap(), bytes.len());
    bytes
}

fn pins<'a>(keys: &'a [(Signer<'a>, &'a [u8])], archive: &str) -> Pins<'a> {
    Pins { stream: [7; 32], archive: Sha256::digest(archive).into(), keys }
}

#[test]
fn ml_dsa_65_is_explicit_closed_history_only() {
    use aws_lc_rs::signature::ML_DSA_65_SIGNING;
    assert_eq!(Records::<Numbers>::SUITE, "kimjooyoon/lines 2 ML-DSA-87");
    let old = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[8; 32]).unwrap();
    let keys = [(Signer::Admin, old.public_key().as_ref())];
    let root = Sha256::new()
        .chain_update(b"kimjooyoon/lines 2 ML-DSA-65 pins\n")
        .chain_update(Sha256::digest(b"numbers"))
        .chain_update([7; 32])
        .chain_update(Sha256::digest(b""))
        .chain_update(b"\0")
        .chain_update(keys[0].1)
        .finalize();
    let message = [b"kimjooyoon/lines 2 ML-DSA-65 record\n".as_slice(), &root, b"\0", b"2"].concat();
    let mut sig = vec![0; 3309];
    assert_eq!(old.sign(&message, &mut sig).unwrap(), sig.len());
    let tip = Sha256::new().chain_update(&message).chain_update(&sig).finalize().into();
    let replay =
        |line, expected| Records::<Numbers>::replay_ml_dsa_65(pins(&keys, ""), "", [(line, &sig[..])], expected);
    assert_eq!(numbers(&replay("2", tip).unwrap()), [2]);
    assert!(replay("2", [0; 32]).is_err());
    assert!(replay("4", tip).is_err());
    assert!(Records::<Numbers>::new(pins(&keys, ""), "").is_err());
    let admin = key(8);
    let current = [(Signer::Admin, admin.public_key().as_ref())];
    assert!(Records::<Numbers>::new(pins(&current, ""), "").unwrap().verify("2", &sig).is_err());
    assert!(Records::<Numbers>::replay_ml_dsa_65(pins(&current, ""), "", [("2", &sig[..])], tip).is_err());
}

#[test]
fn detached_records_bind_exact_bytes_roles_pins_and_order() {
    let (admin, ann) = (key(1), key(2));
    let a = (Signer::Admin, admin.public_key().as_ref());
    let b = (Signer::Name("ann"), ann.public_key().as_ref());
    let start = || Records::<Numbers>::new(Pins::fresh([7; 32], &[b, a]), "").unwrap();
    let root = Sha256::new()
        .chain_update(b"kimjooyoon/lines 2 ML-DSA-87 pins\n")
        .chain_update(Sha256::digest(b"numbers"))
        .chain_update([7; 32])
        .chain_update(Sha256::digest(b""))
        .chain_update(b"\0")
        .chain_update(a.1)
        .chain_update(b"\x03ann")
        .chain_update(b.1)
        .finalize();
    let first = [b"kimjooyoon/lines 2 ML-DSA-87 record\n".as_slice(), &root, b"\0", b"2"].concat();
    assert_eq!(start().message("2").unwrap(), first);
    let signed = signature(&admin, &first);
    let next = || start().verify("2", &signed).unwrap();
    let second = next().message("3").unwrap();
    let other = signature(&ann, &second);
    let end = next().verify("3", &other).unwrap();
    let tip = end.tip();
    assert_eq!(numbers(&end.finish(tip).unwrap()), [2, 3]);
    assert!(start().finish(start().tip()).is_err());
    assert!(next().finish(tip).is_err());
    assert!(start().verify("3", &other).is_err());
    assert!(start().verify("02", &signed).is_err());
    assert!(next().verify("2", &signed).is_err());
    let repeated = [b"kimjooyoon/lines 2 ML-DSA-87 record\n".as_slice(), &next().tip(), b"\0", b"2"].concat();
    assert_eq!(next().verify("2", &signature(&admin, &repeated)).err().as_deref(), Some("too small"));
    assert!(next().verify("3", &signature(&admin, &second)).is_err());
    assert!(start().verify("2", &signed[..4626]).is_err());
    assert!(start().verify("2", &[0; 64]).is_err());
    assert!(start().verify("2", &[0; 4628]).is_err());
    let mut damaged = signed.clone();
    damaged[0] ^= 1;
    assert!(start().verify("2", &damaged).is_err());
    for keys in [vec![a], vec![a, (Signer::Name("eve"), b.1)]] {
        assert!(Records::<Numbers>::new(pins(&keys, ""), "").unwrap().verify("2", &signed).is_err());
    }
    let reversed = Records::<Numbers>::new(pins(&[a, b], ""), "").unwrap();
    assert!(reversed.verify("2", &signed).is_ok());
    let keys = [a, b];
    let other_stream = Pins { stream: [8; 32], ..pins(&keys, "") };
    assert!(Records::<Numbers>::new(other_stream, "").unwrap().verify("2", &signed).is_err());
}

#[test]
fn no_empty_aliased_or_self_enrolled_authority() {
    let (admin, ann) = (key(1), key(2));
    let a = (Signer::Admin, admin.public_key().as_ref());
    let b = ann.public_key().as_ref();
    for keys in [
        vec![],
        vec![a, (Signer::Admin, b)],
        vec![a, (Signer::Name("ann"), a.1)],
        vec![(Signer::Nobody, b)],
        vec![(Signer::Name(""), b)],
        vec![(Signer::Name(".bad"), b)],
        vec![(Signer::Name("a b"), b)],
        vec![(Signer::Admin, &b[..32])],
        vec![(Signer::Admin, &[0; 2592])],
    ] {
        assert!(Records::<Numbers>::new(pins(&keys, ""), "").is_err());
    }
    let keys = [a];
    let missing = Pins { stream: [0; 32], ..pins(&keys, "") };
    assert!(Records::<Numbers>::new(missing, "").is_err());
    let records = Records::<Numbers>::new(pins(&[a], ""), "").unwrap();
    for line in ["", "13", "#", "1", "2\n", "2\r", "2\0", "key ann", &format!("2 ~{}", "a".repeat(128))] {
        assert!(records.message(line).is_err());
        assert!(Records::<Numbers>::new(pins(&[a], ""), "").unwrap().verify(line, &[0; 4627]).is_err());
    }
}

#[test]
fn the_cutover_checks_the_complete_unchanged_signed_archive() {
    let (file, folder, mut fixture) = signed("cutover");
    fixture.add("2\n3").unwrap();
    let archive = std::fs::read_to_string(&file).unwrap();
    let admin = key(3);
    let keys = [(Signer::Admin, admin.public_key().as_ref())];
    let start = |pin: &str, data: &str| Records::<Numbers>::new(pins(&keys, pin), data);
    let records = start(&archive, &archive).unwrap();
    let sig = signature(&admin, &records.message("4").unwrap());
    let end = records.verify("4", &sig).unwrap();
    let tip = end.tip();
    let doc = end.finish(tip).unwrap();
    assert_eq!(numbers(&doc), [2, 3, 4]);
    let Text::Memory(text) = doc.text else { panic!() };
    assert_eq!(text, format!("{archive}4\n"));
    assert!(start(&archive, "").is_err());
    assert!(start("", "").unwrap().verify("4", &sig).is_err());
    let changed = archive.replace("\n3 ~", "\n5 ~");
    assert_ne!(archive, changed);
    for invalid in [archive.trim_end(), &changed, "1\n", "# only\n"] {
        assert!(start(invalid, invalid).is_err());
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), archive);
    clean(&file, &folder);
}
