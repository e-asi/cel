//! Independent, checksummed request/response transport frame.
//! Deliberately distinct from request CELWIRE1: a reply must NEVER be
//! fed into an Actor handler message decoder as an invocation.
use sha2::{Digest,Sha256};
use cel_schema::{Value,encode as encode_value,decode as decode_value};
use cel_wire::MAX_FRAME;
use crate::wire_frames::PREFIX_LEN;

const MAGIC:&[u8;8]=b"CELRPLY1";
const MAJOR:u16=1;
const HEADER_BODY:usize=8+2+2+16+4+16+4;
const HEADER:usize=HEADER_BODY+32;
pub const MAX_REPLY_BYTES:usize=MAX_FRAME+PREFIX_LEN;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
#[repr(u16)]
pub enum ReplyStatus{
 Ok=0,GuestFailure=1,InvalidRequest=2,Overloaded=3,Unavailable=4,
 /// Handler may have committed; its result cannot be converted to the
 /// caller's schema. Do not blindly retry under a fresh request ID.
 ResponseSchemaMismatch=5,
}
impl ReplyStatus{
 fn parse(value:u16)->Result<Self,Error>{
  match value{
   0=>Ok(Self::Ok),1=>Ok(Self::GuestFailure),
   2=>Ok(Self::InvalidRequest),3=>Ok(Self::Overloaded),
   4=>Ok(Self::Unavailable),5=>Ok(Self::ResponseSchemaMismatch),
   _=>Err(Error::Status)
  }
 }
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct WireReply{
 pub actor_type_id:u128,
 pub schema_version:u32,
 pub request_id:u128,
 pub status:ReplyStatus,
 pub body:Value,
}
#[derive(Debug,Clone,PartialEq,Eq)]
pub enum Error{
 InvalidLength,TooLarge,Truncated,Version,Status,Checksum,
 InvalidSchema(cel_schema::Error),Poisoned,TooManyReplies,
}
pub fn encode(reply:&WireReply)->Result<Vec<u8>,Error>{
 if reply.actor_type_id==0||reply.schema_version==0||reply.request_id==0{
  return Err(Error::Version);
 }
 let body=encode_value(&reply.body).map_err(Error::InvalidSchema)?;
 if body.len()>MAX_FRAME-HEADER{return Err(Error::TooLarge);}
 let mut frame=Vec::with_capacity(PREFIX_LEN+HEADER+body.len());
 let frame_len=u32::try_from(HEADER+body.len()).map_err(|_|Error::TooLarge)?;
 frame.extend_from_slice(&frame_len.to_le_bytes());
 frame.extend_from_slice(MAGIC);
 frame.extend_from_slice(&MAJOR.to_le_bytes());
 frame.extend_from_slice(&(reply.status as u16).to_le_bytes());
 frame.extend_from_slice(&reply.actor_type_id.to_le_bytes());
 frame.extend_from_slice(&reply.schema_version.to_le_bytes());
 frame.extend_from_slice(&reply.request_id.to_le_bytes());
 frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
 debug_assert_eq!(frame.len(),PREFIX_LEN+HEADER_BODY);
 let mut digest=Sha256::new();
 digest.update(&frame[PREFIX_LEN..]);
 digest.update(&body);
 frame.extend_from_slice(&digest.finalize());
 frame.extend_from_slice(&body);
 Ok(frame)
}
/// Decode ONE complete payload excluding the 4-byte TCP length prefix.
pub fn decode(bytes:&[u8])->Result<WireReply,Error>{
 if bytes.len()<HEADER{return Err(Error::Truncated);}
 if bytes.len()>MAX_FRAME{return Err(Error::TooLarge);}
 if &bytes[..8]!=MAGIC{return Err(Error::Version);}
 let major=u16::from_le_bytes(bytes[8..10].try_into().map_err(|_|Error::Truncated)?);
 if major!=MAJOR{return Err(Error::Version);}
 let status=ReplyStatus::parse(
  u16::from_le_bytes(bytes[10..12].try_into().map_err(|_|Error::Truncated)?)
 )?;
 let actor_type_id=u128::from_le_bytes(bytes[12..28].try_into().map_err(|_|Error::Truncated)?);
 let schema_version=u32::from_le_bytes(bytes[28..32].try_into().map_err(|_|Error::Truncated)?);
 let request_id=u128::from_le_bytes(bytes[32..48].try_into().map_err(|_|Error::Truncated)?);
 if actor_type_id==0||schema_version==0||request_id==0{return Err(Error::Version);}
 let length=u32::from_le_bytes(bytes[48..52].try_into().map_err(|_|Error::Truncated)?) as usize;
 if HEADER.checked_add(length)!=Some(bytes.len()){return Err(Error::InvalidLength);}
 let mut digest=Sha256::new();
 digest.update(&bytes[..HEADER_BODY]);
 digest.update(&bytes[HEADER..]);
 if digest.finalize().as_slice()!=&bytes[HEADER_BODY..HEADER]{
  return Err(Error::Checksum);
 }
 let body=decode_value(&bytes[HEADER..]).map_err(Error::InvalidSchema)?;
 Ok(WireReply{actor_type_id,schema_version,request_id,status,body})
}
/// One incremental reply decoder per TCP client connection. Poisoning is
/// terminal: resynchronization to an arbitrary byte offset is unsafe.
#[derive(Default)]
pub struct ReplyDecoder{
 prefix:[u8;PREFIX_LEN],
 prefix_used:usize,
 expected:Option<usize>,
 frame:Vec<u8>,
 poisoned:bool,
}
impl ReplyDecoder{
 pub fn new()->Self{Self::default()}
 pub fn is_idle(&self)->bool{
  self.prefix_used==0&&self.expected.is_none()&&self.frame.is_empty()
 }
 pub fn is_poisoned(&self)->bool{self.poisoned}
 pub fn feed(&mut self,bytes:&[u8])->Result<Vec<WireReply>,Error>{
  if self.poisoned{return Err(Error::Poisoned);}
  match self.consume(bytes){
   Ok(replies)=>Ok(replies),
   Err(e)=>{
    self.poisoned=true;
    self.expected=None;self.prefix_used=0;self.frame.clear();
    Err(e)
   }
  }
 }
 fn consume(&mut self,mut input:&[u8])->Result<Vec<WireReply>,Error>{
  const MAX_FEED_CHUNK:usize=4*1024*1024;
  const MAX_BATCH:usize=4096;
  if input.len()>MAX_FEED_CHUNK{return Err(Error::TooLarge);}
  let mut done=Vec::new();
  while !input.is_empty(){
   if self.expected.is_none(){
    let take=(PREFIX_LEN-self.prefix_used).min(input.len());
    self.prefix[self.prefix_used..self.prefix_used+take].copy_from_slice(&input[..take]);
    self.prefix_used+=take;input=&input[take..];
    if self.prefix_used<PREFIX_LEN{break;}
    let length=u32::from_le_bytes(self.prefix) as usize;
    if length<HEADER{return Err(Error::InvalidLength);}
    if length>MAX_FRAME{return Err(Error::TooLarge);}
    self.expected=Some(length);self.prefix_used=0;
   }
   let expected=self.expected.expect("prefix parsed");
   let take=(expected-self.frame.len()).min(input.len());
   self.frame.extend_from_slice(&input[..take]);input=&input[take..];
   if self.frame.len()==expected{
    if done.len()>=MAX_BATCH{return Err(Error::TooLarge);}
    done.push(decode(&self.frame)?);
    self.frame.clear();self.expected=None;
   }
  }
  Ok(done)
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 use std::collections::BTreeMap;
 fn sample(id:u128)->WireReply{
  WireReply{actor_type_id:99,schema_version:2,request_id:id,
   status:ReplyStatus::Ok,
   body:Value::Record(BTreeMap::from([(1,Value::I64(500))]))}
 }
 #[test]
 fn reply_frames_are_distinct_from_actor_request_frames(){
  let bytes=encode(&sample(55)).unwrap();
  assert!(cel_wire::decode(&bytes[4..]).is_err());
  assert_eq!(decode(&bytes[4..]).unwrap(),sample(55));
 }
 #[test]
 fn reply_stream_decodes_every_split_and_coalesced_frames(){
  let a=encode(&sample(12)).unwrap();
  let b=encode(&sample(13)).unwrap();
  for split in 0..=a.len(){
   let mut decoder=ReplyDecoder::new();
   let mut values=decoder.feed(&a[..split]).unwrap();
   values.extend(decoder.feed(&a[split..]).unwrap());
   assert_eq!(values,vec![sample(12)]);
   assert!(decoder.is_idle());
  }
  let mut together=a;together.extend(b);
  let mut decoder=ReplyDecoder::new();
  assert_eq!(decoder.feed(&together).unwrap(),vec![sample(12),sample(13)]);
 }
 #[test]
 fn corrupted_reply_checksum_poisoning_is_terminal(){
  let mut bytes=encode(&sample(6)).unwrap();
  *bytes.last_mut().unwrap()^=1;
  let mut decoder=ReplyDecoder::new();
  assert_eq!(decoder.feed(&bytes),Err(Error::Checksum));
  assert!(decoder.is_poisoned());
  assert_eq!(decoder.feed(&encode(&sample(7)).unwrap()),Err(Error::Poisoned));
 }
 #[test]
 fn rejects_uncorrelated_request_zero(){
  let mut reply=sample(1);reply.request_id=0;
  assert_eq!(encode(&reply),Err(Error::Version));
 }
}
