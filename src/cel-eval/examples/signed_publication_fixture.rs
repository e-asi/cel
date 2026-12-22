//! Generate a disposable, PUBLICLY KNOWN test-signed release, never a real key.
use std::{fs,path::PathBuf,io::Write};
use ed25519_dalek::SigningKey;
fn write(path:PathBuf,bytes:&[u8]){
 let mut file=fs::OpenOptions::new().write(true).create_new(true).open(path).unwrap();file.write_all(bytes).unwrap();
}
fn main(){
 let output=PathBuf::from(std::env::args_os().nth(1).expect("output directory required"));
 fs::create_dir_all(&output).unwrap();
 let key=SigningKey::from_bytes(&[83;32]);
 let entries=cel_eval::spawn::build_bytecode_bundle_entries(&[("src/counter.cer",include_str!("../../../examples/signed-hot-update/package/src/counter.cer"))],Some(include_bytes!("../../../examples/signed-hot-update/package/metadata/spawn-entries.txt"))).unwrap();
 let bundle=cel_arb::Bundle{manifest:include_bytes!("../../../examples/signed-hot-update/package/cel.toml").to_vec(),target:cel_eval::spawn::TARGET.into(),abi_major:cel_eval::spawn::ABI_MAJOR,entries};
 write(output.join("counter-7.arb"),&cel_arb::sign(&bundle,&key,"fixture-only",7).unwrap());
 write(output.join("fixture.pub"),key.verifying_key().as_bytes());
 println!("Generated test-only signed package and public key.");
}
