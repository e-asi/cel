use cel_arb::{Bundle, Entry, Error, sign, verify};
use ed25519_dalek::SigningKey;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;

#[test]
fn compat_golden_arb_cpr() {
    let golden_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/compat/golden/v1");
    let signing_key = SigningKey::from_bytes(&[7u8; 32]);
    let mut trusted = HashMap::new();
    trusted.insert("golden-key-1".to_string(), signing_key.verifying_key());

    if std::env::var("CEL_REGEN_GOLDEN").as_deref() == Ok("1") {
        fs::create_dir_all(&golden_dir).unwrap();
        let mut entries = BTreeMap::new();
        entries.insert(
            "metadata/stackless-source.cer".to_string(),
            Entry { kind: 2, bytes: b"module main.\nmain(): i64 -> 42.\n".to_vec() },
        );
        let bundle = Bundle {
            manifest: b"{\"format\":\"cel-source-v1\"}".to_vec(),
            target: "cel-vm-v1".to_string(),
            abi_major: 1,
            entries,
        };
        let signed = sign(&bundle, &signing_key, "golden-key-1", 1).unwrap();
        fs::write(golden_dir.join("sample.cpr"), &signed).unwrap();

        let mut future = signed;
        future[8..10].copy_from_slice(&999u16.to_le_bytes());
        fs::write(golden_dir.join("future_version.cpr"), &future).unwrap();
    }

    let raw = fs::read(golden_dir.join("sample.cpr"))
        .expect("missing golden sample.cpr; run with CEL_REGEN_GOLDEN=1 to generate");
    let verified = verify(&raw, &trusted, 1).unwrap();
    assert_eq!(verified.bundle().target, "cel-vm-v1");
    assert_eq!(verified.bundle().abi_major, 1);
    assert_eq!(verified.key_id(), "golden-key-1");
    assert_eq!(verified.release_counter(), 1);

    let future = fs::read(golden_dir.join("future_version.cpr")).unwrap();
    assert_eq!(verify(&future, &trusted, 1).unwrap_err(), Error::Unsupported);
}
