//! Bounded canonical Actor response wire format.
//!
//! Distinct from request CELWIRE1: a response never impersonates a
//! client request and must carry the original 128-bit correlation ID.
//! SHA-256 is an integrity checksum, NOT authentication or replay
//! protection. Status codes intentionally reveal no internal errors.
use sha2::{Digest,Sha256};
use cel_schema::{Value,decode as decode_value};
use super::MAX_FRAME;

const MAGIC:&[u8;8]=b"CELRESP1";
const MAJOR:u16=1;
const HEADER_WITHOUT_DIGEST:usize=8+2+2+16+4+4+16+2+4;
const HEADER:usize=HEADER_WITHOUT_DIGEST+32;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
#[repr(u16)]
pub enum ResponseStatus{
 Ok=0,
 Rejected=1,
 Conflict=2,
 Overloaded=3,
 Cancelled=4,
 Internal=5,
}
impl TryFrom<u16> for ResponseStatus{
 type Error=ResponseError;
 fn try_from(code:u16)->Result<Self,Self::Error>{
  match code{
   0=>Ok(Self::Ok),1=>Ok(Self::Rejected),
   2=>Ok(Self::Conflict),3=>Ok(Self::Overloaded),
   4=>Ok(Self::Cancelled),5=>Ok(Self::Internal),
   _=>Err(ResponseError::InvalidStatus),
  }
 }
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct WireResponse{
 pub actor_type_id:u128,
 pub client_schema_version:u32,
 pub handler_id:u32,
 pub request_id:u128,
 pub status:ResponseStatus,
 /// A non-success response MUST be Null: internal errors and private
 /// metadata are not serialized to unauthenticated clients.
 pub value:Value,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum ResponseError{
 TooLarge,Truncated,InvalidMagic,InvalidVersion,Flags,
 InvalidStatus,InvalidMetadata,NonCanonical,Checksum,
 Schema(cel_schema::Error),
}
impl From<cel_schema::Error> for ResponseError{
 fn from(value:cel_schema::Error)->Self{Self::Schema(value)}
}
fn valid(response:&WireResponse)->Result<(),ResponseError>{
 if response.actor_type_id==0||
    response.client_schema_version==0||response.handler_id==0{
  return Err(ResponseError::InvalidMetadata);
 }
 if response.status!=ResponseStatus::Ok&&response.value!=Value::Null{
  return Err(ResponseError::NonCanonical);
 }
 Ok(())
}
/// Largest frame for a fixed-width response value, including error statuses.
pub fn fixed_reply_size(value:&Value)->Option<usize>{
 match value{
  Value::Null|Value::Bool(_)|Value::I64(_)|Value::U64(_)=>cel_schema::encoded_size(value).ok().map(|size|HEADER+size),
  _=>None,
 }
}
pub fn encode(response:&WireResponse)->Result<Vec<u8>,ResponseError>{
 valid(response)?;
 let est_payload=crate::shallow_encoded_lower_bound(&response.value);
 if est_payload>MAX_FRAME.saturating_sub(HEADER){
  return Err(ResponseError::TooLarge);
 }
 let mut out=Vec::with_capacity(HEADER.saturating_add(est_payload));
 let mut hdr=[0u8;HEADER];
 hdr[0..8].copy_from_slice(MAGIC);
 hdr[8..10].copy_from_slice(&MAJOR.to_le_bytes());
 hdr[12..28].copy_from_slice(&response.actor_type_id.to_le_bytes());
 hdr[28..32].copy_from_slice(&response.client_schema_version.to_le_bytes());
 hdr[32..36].copy_from_slice(&response.handler_id.to_le_bytes());
 hdr[36..52].copy_from_slice(&response.request_id.to_le_bytes());
 hdr[52..54].copy_from_slice(&(response.status as u16).to_le_bytes());
 out.extend_from_slice(&hdr);
 cel_schema::append_encoded_bounded(&response.value,&mut out,MAX_FRAME)?;
 let size=out.len()-HEADER;
 if size>MAX_FRAME.saturating_sub(HEADER){
  return Err(ResponseError::TooLarge);
 }
 out[54..58].copy_from_slice(&(size as u32).to_le_bytes());
 let mut digest=Sha256::new();
 digest.update(&out[..HEADER_WITHOUT_DIGEST]);
 digest.update(&out[HEADER..]);
 out[HEADER_WITHOUT_DIGEST..HEADER].copy_from_slice(&digest.finalize());
 Ok(out)
}
pub fn decode(bytes:&[u8])->Result<WireResponse,ResponseError>{
 if bytes.len()<HEADER{return Err(ResponseError::Truncated);}
 if bytes.len()>MAX_FRAME{return Err(ResponseError::TooLarge);}
 if &bytes[..8]!=MAGIC{return Err(ResponseError::InvalidMagic);}
 if u16::from_le_bytes(bytes[8..10].try_into().map_err(|_|ResponseError::Truncated)?)!=MAJOR{
  return Err(ResponseError::InvalidVersion);
 }
 if u16::from_le_bytes(bytes[10..12].try_into().map_err(|_|ResponseError::Truncated)?)!=0{
  return Err(ResponseError::Flags);
 }
 let actor_type_id=u128::from_le_bytes(bytes[12..28].try_into().map_err(|_|ResponseError::Truncated)?);
 let client_schema_version=u32::from_le_bytes(bytes[28..32].try_into().map_err(|_|ResponseError::Truncated)?);
 let handler_id=u32::from_le_bytes(bytes[32..36].try_into().map_err(|_|ResponseError::Truncated)?);
 let request_id=u128::from_le_bytes(bytes[36..52].try_into().map_err(|_|ResponseError::Truncated)?);
 let status=ResponseStatus::try_from(u16::from_le_bytes(
  bytes[52..54].try_into().map_err(|_|ResponseError::Truncated)?
 ))?;
 let payload_size=u32::from_le_bytes(
  bytes[54..58].try_into().map_err(|_|ResponseError::Truncated)?
 ) as usize;
 if payload_size.checked_add(HEADER)!=Some(bytes.len()){
  return Err(ResponseError::Truncated);
 }
 let mut digest=Sha256::new();
 digest.update(&bytes[..HEADER_WITHOUT_DIGEST]);
 digest.update(&bytes[HEADER..]);
 if digest.finalize().as_slice()!=&bytes[HEADER_WITHOUT_DIGEST..HEADER]{
  return Err(ResponseError::Checksum);
 }
 let value=decode_value(&bytes[HEADER..])?;
 let response=WireResponse{
  actor_type_id,client_schema_version,handler_id,request_id,
  status,value
 };
 valid(&response)?;
 // decode_value already checks canonical record order, tags and lengths
 // recursively; metadata and checksum were checked above.
 Ok(response)
}
#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn checksummed_noncanonical_response_is_still_rejected(){
  let payload=[7,2,0,0,0,2,0,0,0,0,1,0,0,0,0];
  let mut data=encode(&WireResponse{actor_type_id:42,client_schema_version:1,handler_id:1,request_id:9,status:ResponseStatus::Ok,value:Value::Null}).unwrap();
  data.truncate(HEADER);data[54..58].copy_from_slice(&(payload.len()as u32).to_le_bytes());data.extend_from_slice(&payload);
  let mut digest=Sha256::new();digest.update(&data[..HEADER_WITHOUT_DIGEST]);digest.update(payload);data[HEADER_WITHOUT_DIGEST..HEADER].copy_from_slice(&digest.finalize());
  assert_eq!(decode(&data),Err(ResponseError::Schema(cel_schema::Error::Invalid)));
 }
 #[test]
 fn successful_wire_response_roundtrips_exact_u128_correlation(){
  let input=WireResponse{
   actor_type_id:0xdead_beef_0123_4567_89ab_cdef_1234_5678,
   client_schema_version:3,handler_id:44,
   request_id:0xfedc_ba98_7654_3210_0123_4567_89ab_cdef,
   status:ResponseStatus::Ok,value:Value::Bool(true)
  };
  let encoded=encode(&input).unwrap();
  assert_eq!(decode(&encoded).unwrap(),input);
  let mut corrupt=encoded.clone();*corrupt.last_mut().unwrap()^=1;
  assert_eq!(decode(&corrupt),Err(ResponseError::Checksum));
  assert_eq!(decode(&encoded[..encoded.len()-1]),Err(ResponseError::Truncated));
 }
 #[test]
 fn public_failure_frames_never_expose_internal_details(){
  let basic=WireResponse{
   actor_type_id:42,client_schema_version:1,handler_id:7,
   request_id:600,status:ResponseStatus::Conflict,
   value:Value::Null
  };
  assert_eq!(decode(&encode(&basic).unwrap()).unwrap(),basic);
  let invalid=WireResponse{
   value:Value::Text("sensitive private stacktrace".into()),..basic
  };
  assert_eq!(encode(&invalid),Err(ResponseError::NonCanonical));
 }
 #[test]
 fn rejects_unknown_status_bad_flags_and_invalid_actor(){
  let response=WireResponse{
   actor_type_id:42,client_schema_version:1,handler_id:7,
   request_id:0,status:ResponseStatus::Ok,value:Value::Null
  };
  let mut data=encode(&response).unwrap();
  data[10]=1;
  assert_eq!(decode(&data),Err(ResponseError::Flags));
  let mut data=encode(&response).unwrap();
  data[52]=250;
  assert_eq!(decode(&data),Err(ResponseError::InvalidStatus));
  let invalid=WireResponse{actor_type_id:0,..response};
  assert_eq!(encode(&invalid),Err(ResponseError::InvalidMetadata));
 }
}
