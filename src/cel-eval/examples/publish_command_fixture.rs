//! Publicly known disposable signer for the publish command example only.
use std::{path::{Path,PathBuf},fs,io::Write};
use ed25519_dalek::SigningKey;
fn write(path:&Path,bytes:&[u8]){let mut file=fs::OpenOptions::new().write(true).create_new(true).open(path).unwrap();file.write_all(bytes).unwrap();}
fn source(actor:&str,bump:i64,new:bool)->String{
 let extra=if new{" added:String=\"new\""}else{""};
 format!("actor {actor}{{state{{total:i64=0 label:String=\"kept\"{extra}}} on Add(value:i64)->i64{{state.total+=value+{bump};return state.total;}} on Total()->i64{{return state.total;}}}}")
}
fn main(){
 let output=PathBuf::from(std::env::args_os().nth(1).expect("output directory required"));fs::create_dir_all(&output).unwrap();let key=SigningKey::from_bytes(&[93;32]);
 for(version,counter_bump,ledger_bump)in [(1,0,0),(2,100,200),(3,1000,2000)]{
  let counter_src=source("Counter",counter_bump,version>1);
  let ledger_src=source("Ledger",ledger_bump,version>1);
  let entries=cel_eval::spawn::build_bytecode_bundle_entries(&[("src/counter.cer",&counter_src),("src/ledger.cer",&ledger_src)],Some(b"CEL-SOURCE-SPAWN-1\ncounter|src/counter.cer|Counter|4|Add,Total|no-io|-\nledger|src/ledger.cer|Ledger|4|Add,Total|no-io|-\n")).unwrap();
  let bundle=cel_arb::Bundle{manifest:b"publish command fixture".to_vec(),target:cel_eval::spawn::TARGET.into(),abi_major:cel_eval::spawn::ABI_MAJOR,entries};
  write(&output.join(format!("v{version}.arb")),&cel_arb::sign(&bundle,&key,"fixture-only",version as u64).unwrap());
 }
 write(&output.join("fixture.pub"),key.verifying_key().as_bytes());println!("Generated TEST-ONLY v1/v2/v3 source packages.");
}
