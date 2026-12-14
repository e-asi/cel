//! Experimental signed ARB profile, not the final canonical-CBOR RFC.
//! All executable and resource bytes are covered by SHA256 and Ed25519.
//! Native loading is separate and must consume only VerifiedBundle output.
use std::collections::{BTreeMap,HashMap,HashSet};
use ed25519_dalek::{Signature,Signer,SigningKey,Verifier,VerifyingKey};
use sha2::{Digest,Sha256};

const MAGIC: &[u8;8]=b"ARBBNDL1";
const HEADER:usize=8+2+4+4+4+8+2+2+32+64;
const DOMAIN_CONTENT:&[u8]=b"ARB-v1-CONTENT\0";
const DOMAIN_RELEASE:&[u8]=b"ARB-v1-RELEASE\0";
pub const STACKLESS_SOURCE:&str="metadata/stackless-source.cer";
pub const STACKLESS_SOURCE_NAME:&str="metadata/stackless-source-name.txt";
pub const GUEST_ACTOR_SOURCE:&str="metadata/guest-actor-source.cer";
pub const GUEST_ACTOR_SOURCE_NAME:&str="metadata/guest-actor-source-name.txt";

#[derive(Debug,Clone,PartialEq,Eq)]
pub enum Error{Invalid,Truncated,Limit,Path,Duplicate,Unsigned,Signature,Hash,Rollback,Unsupported}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Entry{pub kind:u8,pub bytes:Vec<u8>}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Bundle{
 pub manifest:Vec<u8>,pub target:String,pub abi_major:u32,
 pub entries:BTreeMap<String,Entry>,
}
#[derive(Debug)]
pub struct VerifiedBundle{
 bundle:Bundle,release_id:[u8;32],
 key_id:String,release_counter:u64,
}
impl VerifiedBundle {
 pub fn bundle(&self)->&Bundle{&self.bundle}
 pub fn release_id(&self)->[u8;32]{self.release_id}
 pub fn key_id(&self)->&str{&self.key_id}
 pub fn release_counter(&self)->u64{self.release_counter}
}
fn hash(data:&[u8])->[u8;32]{Sha256::digest(data).into()}
fn path_ok(path:&str)->bool{
 !path.is_empty()&&path.len()<=240&&path.is_ascii()&&
 path.split('/').all(|p|!p.is_empty()&&p!="."&&p!=".."&&
 !p.ends_with('.')&&!p.ends_with(' ')&&
 p.bytes().all(|b|b.is_ascii_alphanumeric()||b"._-".contains(&b)))
}
fn validate(b:&Bundle)->Result<(),Error>{
 if b.target.is_empty()||!b.target.is_ascii(){return Err(Error::Limit);}
 let mut len=b.manifest.len();
 let mut unique=HashSet::new();
 for (name,entry) in &b.entries{
  if !path_ok(name){return Err(Error::Path);}
  if !unique.insert(name.to_ascii_lowercase()){return Err(Error::Duplicate);}
  if !(1..=3).contains(&entry.kind){return Err(Error::Limit);}
  len=len.checked_add(entry.bytes.len()).ok_or(Error::Limit)?;
 }
 let _ = len;
 Ok(())
}
fn u16vec(out:&mut Vec<u8>,n:usize)->Result<(),Error>{
 out.extend_from_slice(&u16::try_from(n).map_err(|_|Error::Limit)?.to_le_bytes());Ok(())
}
fn u32vec(out:&mut Vec<u8>,n:usize)->Result<(),Error>{
 out.extend_from_slice(&u32::try_from(n).map_err(|_|Error::Limit)?.to_le_bytes());Ok(())
}
fn descriptors(b:&Bundle)->Result<Vec<u8>,Error>{
 let mut out=Vec::new();
 for (path,entry) in &b.entries{
  u16vec(&mut out,path.len())?;
  out.extend_from_slice(path.as_bytes());out.push(entry.kind);
  u32vec(&mut out,entry.bytes.len())?;
  let digest=hash(&entry.bytes);
  out.extend_from_slice(&digest);out.extend_from_slice(&digest);
 }
 Ok(out)
}
fn root(manifest:&[u8],index:&[u8])->Result<[u8;32],Error>{
 let manifest_len=u32::try_from(manifest.len()).map_err(|_|Error::Limit)?;
 let index_len=u32::try_from(index.len()).map_err(|_|Error::Limit)?;
 let mut h=Sha256::new();
 h.update(DOMAIN_CONTENT);h.update(manifest_len.to_le_bytes());
 h.update(manifest);h.update(index_len.to_le_bytes());h.update(index);
 Ok(h.finalize().into())
}
fn signing_bytes(root:&[u8;32],target:&str,abi:u32,key_id:&str,counter:u64)->Vec<u8>{
 let mut data=Vec::new();data.extend_from_slice(DOMAIN_RELEASE);
 data.extend_from_slice(root);data.extend_from_slice(&1u16.to_le_bytes());
 data.extend_from_slice(&(target.len() as u16).to_le_bytes());data.extend_from_slice(target.as_bytes());
 data.extend_from_slice(&abi.to_le_bytes());
 data.extend_from_slice(&(key_id.len() as u16).to_le_bytes());data.extend_from_slice(key_id.as_bytes());
 data.extend_from_slice(&counter.to_le_bytes());data
}
pub fn sign(b:&Bundle,key:&SigningKey,key_id:&str,counter:u64)->Result<Vec<u8>,Error>{
 validate(b)?;
 if key_id.is_empty()||!key_id.is_ascii(){return Err(Error::Limit);}
 let idx=descriptors(b)?;
 let content_root=root(&b.manifest,&idx)?;
 let signature=key.sign(&signing_bytes(&content_root,&b.target,b.abi_major,key_id,counter));
 let mut out=Vec::new();out.extend_from_slice(MAGIC);out.extend_from_slice(&1u16.to_le_bytes());
 out.extend_from_slice(&b.abi_major.to_le_bytes());u32vec(&mut out,b.manifest.len())?;
 u32vec(&mut out,b.entries.len())?;out.extend_from_slice(&counter.to_le_bytes());
 u16vec(&mut out,b.target.len())?;u16vec(&mut out,key_id.len())?;
 out.extend_from_slice(&content_root);out.extend_from_slice(&signature.to_bytes());
 debug_assert_eq!(out.len(),HEADER);
 out.extend_from_slice(b.target.as_bytes());out.extend_from_slice(key_id.as_bytes());
 out.extend_from_slice(&b.manifest);out.extend_from_slice(&idx);
 for entry in b.entries.values(){out.extend_from_slice(&entry.bytes);}
 Ok(out)
}
struct Reader<'a>{b:&'a [u8],p:usize}
impl<'a> Reader<'a>{
 fn take(&mut self,n:usize)->Result<&'a [u8],Error>{
  let end=self.p.checked_add(n).ok_or(Error::Limit)?;
  let out=self.b.get(self.p..end).ok_or(Error::Truncated)?;
  self.p=end;Ok(out)
 }
 fn u16(&mut self)->Result<usize,Error>{
  Ok(u16::from_le_bytes(self.take(2)?.try_into().map_err(|_|Error::Truncated)?) as usize)
 }
 fn u32(&mut self)->Result<usize,Error>{
  Ok(u32::from_le_bytes(self.take(4)?.try_into().map_err(|_|Error::Truncated)?) as usize)
 }
 fn u64(&mut self)->Result<u64,Error>{
  Ok(u64::from_le_bytes(self.take(8)?.try_into().map_err(|_|Error::Truncated)?))
 }
 fn string(&mut self,n:usize)->Result<String,Error>{
  Ok(std::str::from_utf8(self.take(n)?).map_err(|_|Error::Invalid)?.to_owned())
 }
}
pub fn verify(bytes:&[u8],trusted:&HashMap<String,VerifyingKey>,minimum_counter:u64)
 ->Result<VerifiedBundle,Error>{
 if bytes.len()<HEADER{return Err(Error::Truncated);}
 let mut r=Reader{b:bytes,p:0};
 if r.take(8)?!=MAGIC{return Err(Error::Invalid);}
 if r.u16()?!=1{return Err(Error::Unsupported);}
 let abi=r.u32()? as u32;let manifest_len=r.u32()?;let count=r.u32()?;
 let counter=r.u64()?;let target_len=r.u16()?;let key_len=r.u16()?;
 let signed_root:[u8;32]=r.take(32)?.try_into().map_err(|_|Error::Truncated)?;
 let signature=Signature::from_bytes(r.take(64)?.try_into().map_err(|_|Error::Truncated)?);
 if target_len==0||key_len==0{return Err(Error::Limit);}
 if counter<minimum_counter{return Err(Error::Rollback);}
 let target=r.string(target_len)?;
 let key_id=r.string(key_len)?;
 // Authenticate signer and Ed25519 signature BEFORE allocating/copying
 // manifest, iterating untrusted entry counts, or hashing payload bytes.
 trusted.get(&key_id).ok_or(Error::Unsigned)?
 .verify(&signing_bytes(&signed_root,&target,abi,&key_id,counter),&signature)
 .map_err(|_|Error::Signature)?;
 let manifest=r.take(manifest_len)?.to_vec();
 let index_start=r.p;
 let mut paths=HashSet::new();
 let mut previous:Option<String>=None;
 let mut pending=Vec::new();
 let mut cumulative=manifest_len;
 for _ in 0..count{
  let size=r.u16()?;
  let name=r.string(size)?;
  if !path_ok(&name){return Err(Error::Path);}
  if previous.as_deref().is_some_and(|s|s>=name.as_str()){return Err(Error::Invalid);}
  previous=Some(name.clone());
  if !paths.insert(name.to_ascii_lowercase()){return Err(Error::Duplicate);}
  let kind=r.take(1)?[0];if !(1..=3).contains(&kind){return Err(Error::Unsupported);}
  let len=r.u32()?;
  cumulative=cumulative.checked_add(len).ok_or(Error::Limit)?;
  let logical:[u8;32]=r.take(32)?.try_into().map_err(|_|Error::Truncated)?;
  let stored:[u8;32]=r.take(32)?.try_into().map_err(|_|Error::Truncated)?;
  if logical!=stored{return Err(Error::Unsupported);}
  pending.push((name,kind,len,logical));
 }
 let calculated=root(&manifest,&bytes[index_start..r.p])?;
 if calculated!=signed_root{return Err(Error::Hash);}
 let mut entries=BTreeMap::new();
 for (name,kind,len,digest) in pending{
  let chunk=r.take(len)?;
  if hash(chunk)!=digest{return Err(Error::Hash);}
  entries.insert(name,Entry{kind,bytes:chunk.to_vec()});
 }
 if r.p!=bytes.len(){return Err(Error::Invalid);}
 let bundle=Bundle{manifest,target,abi_major:abi,entries};validate(&bundle)?;
 Ok(VerifiedBundle{bundle,release_id:signed_root,key_id,release_counter:counter})
}
#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn signed_roundtrip_and_tamper(){
  let signing=SigningKey::from_bytes(&[7;32]);
  let keys=HashMap::from([("local".into(),signing.verifying_key())]);
  let b=Bundle{manifest:b"app=demo".to_vec(),target:"x86_64-unknown-linux-gnu".into(),abi_major:1,
    entries:BTreeMap::from([("resource/a.txt".into(),Entry{kind:2,bytes:b"hello".to_vec()})])};
  let bytes=sign(&b,&signing,"local",5).unwrap();
  assert_eq!(verify(&bytes,&keys,5).unwrap().bundle,b);
  assert!(matches!(verify(&bytes,&keys,6),Err(Error::Rollback)));
  let mut broken=bytes.clone();*broken.last_mut().unwrap()^=1;
  assert!(matches!(verify(&broken,&keys,0),Err(Error::Hash)));
  let mut extra=bytes;extra.push(0);
  assert!(matches!(verify(&extra,&keys,0),Err(Error::Invalid)));
 }

 #[test]
 fn unsigned_or_bad_signature_rejected_before_manifest_or_entry_parsing(){
  let signing=SigningKey::from_bytes(&[7;32]);
  let keys=HashMap::from([("local".into(),signing.verifying_key())]);
  // Craft a minimal header with huge manifest_len & entry count and invalid signature.
  let mut crafted=Vec::new();
  crafted.extend_from_slice(MAGIC);
  crafted.extend_from_slice(&1u16.to_le_bytes());
  crafted.extend_from_slice(&1u32.to_le_bytes());
  crafted.extend_from_slice(&u32::MAX.to_le_bytes()); // manifest_len
  crafted.extend_from_slice(&u32::MAX.to_le_bytes()); // count
  crafted.extend_from_slice(&5u64.to_le_bytes());
  crafted.extend_from_slice(&1u16.to_le_bytes());
  crafted.extend_from_slice(&5u16.to_le_bytes());
  crafted.extend_from_slice(&[0u8;32]);
  crafted.extend_from_slice(&[0u8;64]);
  crafted.extend_from_slice(b"x");
  crafted.extend_from_slice(b"local");
  assert_eq!(verify(&crafted,&keys,5).unwrap_err(),Error::Signature);
 }
}
