//! Canonical immutable Actor snapshot primitive; NOT exactly-once storage,
//! not a write-ahead log, and not a distributed consistency protocol.
use std::fs::{self,OpenOptions};
use std::io::{self,Write};
use std::path::{Path,PathBuf};
use std::sync::atomic::{AtomicU64,Ordering};
use sha2::{Digest,Sha256};
use cel_schema::{decode,encode,Value};

const MAGIC:&[u8;8]=b"CELSNAP1";
const HEADER:usize=8+16+4+32+4+32;
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct Snapshot{
 pub actor_slot:u64,pub actor_generation:u64,
 pub state_type_id:u128,pub state_schema:u32,
 pub release_id:[u8;32],pub state:Value,
}
#[derive(Debug)]
pub enum Error{Io(io::Error),Format,TooLarge,Checksum,Schema(cel_schema::Error)}
impl From<io::Error> for Error{fn from(e:io::Error)->Self{Self::Io(e)}}
impl From<cel_schema::Error> for Error{fn from(e:cel_schema::Error)->Self{Self::Schema(e)}}
fn hash(input:&[u8])->[u8;32]{Sha256::digest(input).into()}
pub fn encode_snapshot(s:&Snapshot)->Result<Vec<u8>,Error>{
 let payload=encode(&s.state)?;
 let payload_len=u32::try_from(payload.len()).map_err(|_|Error::TooLarge)?;
 let mut output=Vec::with_capacity(HEADER+payload.len());
 output.extend_from_slice(MAGIC);
 output.extend_from_slice(&s.state_type_id.to_le_bytes());
 output.extend_from_slice(&s.state_schema.to_le_bytes());
 output.extend_from_slice(&s.release_id);
 output.extend_from_slice(&payload_len.to_le_bytes());
 output.extend_from_slice(&hash(&payload));
 output.extend_from_slice(&payload);
 Ok(output)
}
pub fn decode_snapshot(
 input:&[u8],actor_slot:u64,actor_generation:u64
)->Result<Snapshot,Error>{
 if input.len()<HEADER{return Err(Error::Format);}
 if &input[0..8]!=MAGIC{return Err(Error::Format);}
 let type_id=u128::from_le_bytes(input[8..24].try_into().map_err(|_|Error::Format)?);
 let version=u32::from_le_bytes(input[24..28].try_into().map_err(|_|Error::Format)?);
 let release_id=input[28..60].try_into().map_err(|_|Error::Format)?;
 let size=u32::from_le_bytes(input[60..64].try_into().map_err(|_|Error::Format)?) as usize;
 if size.checked_add(HEADER)!=Some(input.len()){return Err(Error::Format);}
 if hash(&input[HEADER..]).as_slice()!=&input[64..96]{return Err(Error::Checksum);}
 let state=decode(&input[HEADER..])?;
 Ok(Snapshot{actor_slot,actor_generation,state_type_id:type_id,
  state_schema:version,release_id,state})
}
pub struct SnapshotStore{root:PathBuf,nonce:AtomicU64}
impl SnapshotStore{
 /// Root must be private to the host; untrusted filesystems are out of scope.
 pub fn open(path:&Path)->Result<Self,Error>{
  fs::create_dir_all(path)?;
  let root=path.canonicalize()?;
  if !root.is_dir(){return Err(Error::Format);}
  #[cfg(unix)]{
   use std::os::unix::fs::PermissionsExt;
   fs::set_permissions(&root,fs::Permissions::from_mode(0o700))?;
  }
  Ok(Self{root,nonce:AtomicU64::new(1)})
 }
 /// Store an immutable snapshot file; no in-place overwrite occurs.
 /// The returned snapshot key must be persisted by a separate transaction
 /// if the application needs durable linkage to business operations.
 pub fn save(&self,snapshot:&Snapshot)->Result<PathBuf,Error>{
  let payload=encode_snapshot(snapshot)?;
  let digest=hash(&payload);
  let hex=digest.iter().map(|b|format!("{b:02x}")).collect::<String>();
  let final_path=self.root.join(format!(
   "actor-{}-{}-{hex}.snapshot",snapshot.actor_slot,snapshot.actor_generation));
  if final_path.exists(){
   if fs::read(&final_path)?!=payload{return Err(Error::Checksum);}
   return Ok(final_path);
  }
  let nonce=self.nonce.fetch_add(1,Ordering::Relaxed);
  let temp=self.root.join(format!(".snapshot-{}-{nonce}.tmp",std::process::id()));
  let result=(||->Result<(),Error>{
   let mut f=OpenOptions::new().create_new(true).write(true).open(&temp)?;
   f.write_all(&payload)?;f.sync_all()?;
   fs::rename(&temp,&final_path)?;
   #[cfg(unix)]
   if let Ok(dir)=fs::File::open(&self.root){
    let _=dir.sync_all();
   }
   Ok(())
  })();
  if result.is_err(){let _=fs::remove_file(temp);}
  result?;
  Ok(final_path)
 }
 pub fn read(
  &self,path:&Path,actor_slot:u64,actor_generation:u64
 )->Result<Snapshot,Error>{
  if path.parent()!=Some(self.root.as_path()){return Err(Error::Format);}
  const MAX_SNAPSHOT_BYTES:u64=64*1024*1024;
  let meta=fs::symlink_metadata(path)?;
  if !meta.file_type().is_file()||meta.len()>MAX_SNAPSHOT_BYTES{return Err(Error::Format);}
  decode_snapshot(&fs::read(path)?,actor_slot,actor_generation)
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 use std::collections::BTreeMap;
 #[test]
 fn portable_roundtrip(){
  let snapshot=Snapshot{actor_slot:1,actor_generation:2,
   state_type_id:3,state_schema:1,release_id:[9;32],
   state:Value::Record(BTreeMap::from([(1,Value::I64(100))]))};
  let encoded=encode_snapshot(&snapshot).unwrap();
  assert_eq!(decode_snapshot(&encoded,1,2).unwrap(),snapshot);
  let mut broken=encoded;*broken.last_mut().unwrap()^=1;
  assert!(matches!(decode_snapshot(&broken,1,2),Err(Error::Checksum)));
 }
}
