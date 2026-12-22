//! Disposable PUBLICLY KNOWN fixture signer; do not trust this key in service.
use std::{fs,path::{Path,PathBuf},io::Write};
use ed25519_dalek::SigningKey;
fn write(path:&Path,bytes:&[u8]){let mut file=fs::OpenOptions::new().write(true).create_new(true).open(path).unwrap();file.write_all(bytes).unwrap();}
fn main(){
 let output=PathBuf::from(std::env::args_os().nth(1).expect("output directory required"));fs::create_dir_all(&output).unwrap();
 let key=SigningKey::from_bytes(&[85;32]);
 for(name,counter,source)in [("manager-3.arb",3,include_str!("../../../examples/group-hot-update/v1.cer")),("manager-7.arb",7,include_str!("../../../examples/group-hot-update/package/src/main.cer"))]{
  let entries=cel_eval::spawn::build_bytecode_bundle_entries(&[("src/main.cer",source)],Some(include_bytes!("../../../examples/group-hot-update/package/metadata/spawn-entries.txt"))).unwrap();
  let bundle=cel_arb::Bundle{manifest:include_bytes!("../../../examples/group-hot-update/package/cel.toml").to_vec(),target:cel_eval::spawn::TARGET.into(),abi_major:cel_eval::spawn::ABI_MAJOR,entries};
  write(&output.join(name),&cel_arb::sign(&bundle,&key,"fixture-only",counter).unwrap());
 }
 write(&output.join("fixture.pub"),key.verifying_key().as_bytes());println!("Generated test-only old/new group releases.");
}
