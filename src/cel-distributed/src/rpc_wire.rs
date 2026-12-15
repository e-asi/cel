//! Native Actor TCP messages, following handshake-only node authentication.
use super::*;
const MAGIC:&[u8;8]=b"CELACT06";
pub(super) const CONTROL_TYPE:u128=u128::MAX;
pub(super) const MAX_BODY:usize=16*1024*1024;
pub(super) const MAX_NAME_BYTES:usize=u16::MAX as usize;
pub(super) const MAX_REJECTION:usize=256;
const HEADER:usize=139;
const STACK_HEADER_CAP:usize=HEADER+256;
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) enum Kind{Lookup=1,Found=2,Call=3,Reply=4,Error=5,Ping=6,Pong=7,Credit=8,Watch=9,Watched=10,Unwatch=11,Down=12,Link=13,Linked=14,Unlink=15,LinkExit=16,Spawn=17,Spawned=18,Stop=19,Stopped=20,GroupJoin=21,GroupLeave=22,GroupQuery=23,GroupChanged=24,GroupMembers=25,Release=26,Released=27,CallContinuation=28}
impl Kind{pub fn monitor(self)->bool{matches!(self,Self::Watch|Self::Watched|Self::Unwatch|Self::Down|Self::Link|Self::Linked|Self::Unlink|Self::LinkExit)}}
#[derive(Clone)]
pub(super) struct Packet{pub kind:Kind,pub reference:Reference,pub actor:u128,pub version:u32,pub directory:[u8;32],pub handler:u32,pub ttl:u32,pub route:RemoteActor,pub name:String,pub body:Vec<u8>}
impl Packet{
 pub fn header(&self)->Self{Self{kind:self.kind,reference:self.reference,actor:self.actor,version:self.version,directory:self.directory,handler:self.handler,ttl:self.ttl,route:self.route,name:String::new(),body:Vec::new()}}
}
pub(super) fn valid(packet:&Packet)->Result<(),Error>{
 if packet.actor==0||packet.version==0||packet.route.generation==0||packet.route.owner_epoch==0||packet.body.len()>MAX_BODY||packet.name.len()>MAX_NAME_BYTES{return Err(Error::Protocol);}
 if matches!(packet.kind,Kind::Ping|Kind::Pong|Kind::Credit){
  let body=if packet.kind==Kind::Credit{packet.body.len()==32}else{packet.body.is_empty()};
  return if packet.actor==CONTROL_TYPE&&packet.version==1&&packet.directory==[0;32]&&packet.handler==0&&packet.ttl==0&&packet.route.slot==0&&packet.route.generation==1&&packet.name.is_empty()&&body{Ok(())}else{Err(Error::Protocol)};
 }
 if packet.actor==CONTROL_TYPE{
  let common=packet.version==1&&packet.directory==[0;32]&&packet.handler==0&&packet.route.slot==0&&packet.route.generation==1;
  let valid=match packet.kind{
   Kind::Release=>valid_name(&packet.name)&&packet.ttl>0&&packet.ttl<=60_000&&crate::release::Command::decode(&packet.body).is_ok(),
   Kind::Released=>packet.name.is_empty()&&packet.ttl==0&&crate::release::Reply::decode(&packet.body).is_ok(),
   Kind::Error=>packet.name.is_empty()&&packet.ttl==0&&packet.body.len()<=MAX_REJECTION&&std::str::from_utf8(&packet.body).is_ok(),_=>false,
  };return if common&&valid{Ok(())}else{Err(Error::Protocol)};
 }
 if packet.kind.monitor(){
  let body=match packet.kind{
   Kind::Down=>packet.body.len()==1&&RemoteExit::from_code(packet.body[0]).is_some(),
   Kind::LinkExit=>packet.body.len()==1&&packet.body[0]<=3,
   Kind::Link=>packet.body.len()==16&&u64::from_le_bytes(packet.body[..8].try_into().unwrap())>0&&u64::from_le_bytes(packet.body[8..].try_into().unwrap())>0,
   _=>packet.body.is_empty(),
  };
  let ttl=if matches!(packet.kind,Kind::Watch|Kind::Link){packet.ttl>0&&packet.ttl<=60_000}else{packet.ttl==0};
  return if packet.route.slot>0&&packet.handler==0&&packet.name.is_empty()&&body&&ttl{Ok(())}else{Err(Error::Protocol)};
 }
 match packet.kind{
  Kind::Lookup if packet.handler==0&&packet.route.slot==0&&valid_name(&packet.name)&&packet.body.is_empty()&&packet.ttl>0&&packet.ttl<=60_000=>{},
  Kind::Found if packet.handler==0&&packet.route.slot>0&&packet.name.is_empty()&&packet.body.is_empty()&&packet.ttl==0=>{},
  Kind::Call|Kind::CallContinuation if packet.handler>0&&packet.route.slot>0&&packet.name.is_empty()&&packet.ttl>0&&packet.ttl<=60_000=>{},
  Kind::Reply if packet.handler>0&&packet.route.slot>0&&packet.name.is_empty()&&packet.ttl==0=>{},
  Kind::Spawn if packet.route.slot==0&&valid_name(&packet.name)&&packet.body.len()>=32&&(if packet.handler==0{packet.body.len()==32}else{packet.body.len()>32})&&packet.body[..32].iter().any(|b|*b!=0)&&packet.ttl>0&&packet.ttl<=60_000=>{},
  Kind::Spawned if packet.route.slot>0&&packet.name.is_empty()&&packet.body.is_empty()&&packet.ttl==0=>{},
  Kind::Stop if packet.handler==0&&packet.route.slot>0&&packet.name.is_empty()&&packet.body.is_empty()&&packet.ttl>0&&packet.ttl<=60_000=>{},
  Kind::Stopped|Kind::GroupChanged if packet.handler==0&&packet.route.slot>0&&packet.body.len()==1&&packet.body[0]<=1&&packet.name.is_empty()&&packet.ttl==0=>{},
  Kind::GroupJoin|Kind::GroupLeave if packet.handler==0&&packet.route.slot>0&&valid_name(&packet.name)&&packet.body.is_empty()&&packet.ttl>0&&packet.ttl<=60_000=>{},
  Kind::GroupQuery if packet.handler==0&&packet.route.slot==0&&valid_name(&packet.name)&&packet.body.is_empty()&&packet.ttl>0&&packet.ttl<=60_000=>{},
  Kind::GroupMembers if packet.handler==0&&packet.route.slot==0&&packet.name.is_empty()&&packet.body.len()<=2050&&packet.ttl==0=>{},
  Kind::Error if packet.name.is_empty()&&packet.ttl==0&&packet.body.len()<=MAX_REJECTION&&std::str::from_utf8(&packet.body).is_ok()=>{},
  _=>return Err(Error::Protocol),
 }Ok(())
}
pub(super) fn encode(packet:&Packet)->Result<Vec<u8>,Error>{
 valid(packet)?;Ok(encode_validated(packet))
}
fn encode_validated(packet:&Packet)->Vec<u8>{
 let mut out=Vec::with_capacity(HEADER+packet.name.len()+packet.body.len());
 header(packet,|part|out.extend_from_slice(part));out.extend_from_slice(&packet.body);out
}
fn header(packet:&Packet,mut write:impl FnMut(&[u8])){
 write(MAGIC);write(&[packet.kind as u8]);
 for part in packet.reference.parts(){write(&part.to_le_bytes());}
 write(&packet.actor.to_le_bytes());write(&packet.version.to_le_bytes());write(&packet.directory);
 write(&packet.handler.to_le_bytes());write(&packet.ttl.to_le_bytes());write(&packet.route.owner.0);
 for part in [packet.route.slot,packet.route.generation,packet.route.owner_epoch]{write(&part.to_le_bytes());}
 write(&(packet.name.len() as u16).to_le_bytes());write(packet.name.as_bytes());write(&(packet.body.len() as u32).to_le_bytes());
}
/// Consumed replies commonly own the original receive frame, including enough
/// capacity for its header. Reuse that allocation; a failed admission restores
/// the exact body before returning it for retry.
pub(super) fn encode_reusing(packet:&mut Packet)->Result<Vec<u8>,Error>{
 valid(packet)?;Ok(encode_reusing_validated(packet))
}
/// Encode a packet already checked by `valid` before staging its admission.
pub(super) fn encode_reusing_validated(packet:&mut Packet)->Vec<u8>{
 // Small newly encoded replies have no header headroom. Keep the ordinary
 // single output allocation instead of reallocating their body only to move it.
 if packet.body.capacity()<HEADER+packet.name.len()+packet.body.len(){return encode_validated(packet);}
 if HEADER+packet.name.len()<=STACK_HEADER_CAP{
  let mut bytes=[0u8;STACK_HEADER_CAP];let mut len=0;
  header(packet,|part|{bytes[len..len+part.len()].copy_from_slice(part);len+=part.len();});
  let mut out=std::mem::take(&mut packet.body);let body=out.len();
  out.resize(body+len,0);out.copy_within(0..body,len);out[..len].copy_from_slice(&bytes[..len]);out
 }else{
  let mut bytes=Vec::with_capacity(HEADER+packet.name.len());
  header(packet,|part|bytes.extend_from_slice(part));
  let len=bytes.len();
  let mut out=std::mem::take(&mut packet.body);let body=out.len();
  out.resize(body+len,0);out.copy_within(0..body,len);out[..len].copy_from_slice(&bytes);out
 }
}
pub(super) fn decode_owned(mut frame:Vec<u8>,offset:usize)->Result<Packet,Error>{
 let data=frame.get(offset..).ok_or(Error::Protocol)?;
 let (mut packet,range)=decode_header(data)?;
 let start=offset+range.start;let len=range.len();
 frame.copy_within(start..start+len,0);frame.truncate(len);
 packet.body=frame;valid(&packet)?;Ok(packet)
}
fn decode_header(data:&[u8])->Result<(Packet,std::ops::Range<usize>),Error>{
 if data.len()>HEADER+MAX_NAME_BYTES+MAX_BODY{return Err(Error::Limit);}let mut pos=0usize;
 let mut take=|len:usize|{let end=pos.checked_add(len).ok_or(Error::Protocol)?;let slice=data.get(pos..end).ok_or(Error::Protocol)?;pos=end;Ok::<_,Error>(slice)};
 if take(8)?!=MAGIC{return Err(Error::Protocol);}
 let kind=match take(1)?[0]{1=>Kind::Lookup,2=>Kind::Found,3=>Kind::Call,4=>Kind::Reply,5=>Kind::Error,6=>Kind::Ping,7=>Kind::Pong,8=>Kind::Credit,9=>Kind::Watch,10=>Kind::Watched,11=>Kind::Unwatch,12=>Kind::Down,13=>Kind::Link,14=>Kind::Linked,15=>Kind::Unlink,16=>Kind::LinkExit,17=>Kind::Spawn,18=>Kind::Spawned,19=>Kind::Stop,20=>Kind::Stopped,21=>Kind::GroupJoin,22=>Kind::GroupLeave,23=>Kind::GroupQuery,24=>Kind::GroupChanged,25=>Kind::GroupMembers,26=>Kind::Release,27=>Kind::Released,28=>Kind::CallContinuation,_=>return Err(Error::Protocol)};
 let mut parts=[0;3];for part in &mut parts{*part=u64::from_le_bytes(take(8)?.try_into().unwrap());}
 let reference=Reference::from_parts(parts).map_err(|_|Error::Protocol)?;
 let actor=u128::from_le_bytes(take(16)?.try_into().unwrap());let version=u32::from_le_bytes(take(4)?.try_into().unwrap());let directory=take(32)?.try_into().unwrap();
 let handler=u32::from_le_bytes(take(4)?.try_into().unwrap());let ttl=u32::from_le_bytes(take(4)?.try_into().unwrap());let owner=crate::NodeId(take(16)?.try_into().unwrap());
 let slot=u64::from_le_bytes(take(8)?.try_into().unwrap());let generation=u64::from_le_bytes(take(8)?.try_into().unwrap());let owner_epoch=u64::from_le_bytes(take(8)?.try_into().unwrap());
 let name_len=u16::from_le_bytes(take(2)?.try_into().unwrap()) as usize;if name_len>MAX_NAME_BYTES{return Err(Error::Protocol);}
 let name=std::str::from_utf8(take(name_len)?).map_err(|_|Error::Protocol)?.to_owned();let len=u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
 if len>MAX_BODY{return Err(Error::Limit);}take(len)?;if pos!=data.len(){return Err(Error::Protocol);}
 let packet=Packet{kind,reference,actor,version,directory,handler,ttl,route:RemoteActor{slot,generation,owner,owner_epoch},name,body:Vec::new()};Ok((packet,pos-len..pos))
}

#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn reply_encoding_reuses_capacity_and_preserves_wire_bytes(){
  let mut packet=Packet{kind:Kind::Reply,reference:Reference::from_parts([1,2,3]).unwrap(),actor:7,version:1,directory:[5;32],handler:1,ttl:0,route:RemoteActor{owner:crate::NodeId([8;16]),owner_epoch:2,slot:3,generation:1},name:String::new(),body:Vec::with_capacity(2048)};
  packet.body.extend((0..1024).map(|n|n as u8));let expected=encode(&packet).unwrap();let allocation=packet.body.as_ptr();
  let encoded=encode_reusing(&mut packet).unwrap();assert_eq!(encoded,expected);assert_eq!(encoded.as_ptr(),allocation);assert!(packet.body.is_empty());
  let decoded=decode_owned(encoded,0).unwrap();assert_eq!(decoded.body,(0..1024).map(|n|n as u8).collect::<Vec<_>>());
  packet.body=vec![1,2,3];packet.actor=0;
  assert!(matches!(encode_reusing(&mut packet),Err(Error::Protocol)));assert_eq!(packet.body,vec![1,2,3]);
 }
 #[test]
 fn native_frame_reuses_payload_allocation_and_rejects_trailing_data(){
  let packet=Packet{kind:Kind::Call,reference:Reference::from_parts([1,2,3]).unwrap(),actor:7,version:1,directory:[5;32],handler:1,ttl:1000,route:RemoteActor{owner:crate::NodeId([8;16]),owner_epoch:2,slot:3,generation:1},name:String::new(),body:vec![0x5a;1024]};
  let encoded=encode(&packet).unwrap();assert_eq!(&encoded[..8],b"CELACT06");
  let mut frame=vec![0;44];frame.extend_from_slice(&encoded);let allocation=frame.as_ptr();
  let decoded=decode_owned(frame,44).unwrap();assert_eq!(decoded.body,packet.body);assert_eq!(decoded.body.as_ptr(),allocation);
  let mut corrupt=encoded;corrupt.push(0);assert!(matches!(decode_owned(corrupt,0),Err(Error::Protocol)));
 }
 #[test]
 fn long_name_roundtrips_through_reusing_encode_and_decode_and_rejects_oversized(){
  let long_name="a".repeat(300);
  let mut packet=Packet{kind:Kind::Lookup,reference:Reference::from_parts([1,2,3]).unwrap(),actor:7,version:1,directory:[5;32],handler:0,ttl:1000,route:RemoteActor{owner:crate::NodeId([8;16]),owner_epoch:2,slot:0,generation:1},name:long_name.clone(),body:Vec::with_capacity(2048)};
  let encoded=encode_reusing(&mut packet).unwrap();
  let decoded=decode_owned(encoded,0).unwrap();
  assert_eq!(decoded.name,long_name);
  let mut oversized=Packet{kind:Kind::Lookup,reference:Reference::from_parts([1,2,3]).unwrap(),actor:7,version:1,directory:[5;32],handler:0,ttl:1000,route:RemoteActor{owner:crate::NodeId([8;16]),owner_epoch:2,slot:0,generation:1},name:"b".repeat(MAX_NAME_BYTES+1),body:Vec::new()};
  assert!(matches!(encode_reusing(&mut oversized),Err(Error::Protocol)));
 }
 #[test]
 fn compat_golden_celact06(){
  let golden_dir=std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
   .join("../../tests/compat/golden/v1");
  if std::env::var("CEL_REGEN_GOLDEN").as_deref()==Ok("1"){
   std::fs::create_dir_all(&golden_dir).unwrap();
   let packet=Packet{
    kind:Kind::Ping,
    reference:Reference::from_parts([11,22,33]).unwrap(),
    actor:CONTROL_TYPE,
    version:1,
    directory:[0;32],
    handler:0,
    ttl:0,
    route:RemoteActor{owner:crate::NodeId([9;16]),owner_epoch:1,slot:0,generation:1},
    name:String::new(),
    body:Vec::new(),
   };
   let encoded=encode(&packet).unwrap();
   std::fs::write(golden_dir.join("celact06_ping.bin"),&encoded).unwrap();
   let mut future=encoded;
   // version sits at offset: 8 (MAGIC) + 1 (kind) + 24 (reference) + 16 (actor) = 49..53
   future[49..53].copy_from_slice(&999u32.to_le_bytes());
   std::fs::write(golden_dir.join("celact06_future_version.bin"),&future).unwrap();
  }
  let raw=std::fs::read(golden_dir.join("celact06_ping.bin"))
   .expect("missing golden celact06_ping.bin; run with CEL_REGEN_GOLDEN=1 to generate");
  let decoded=decode_owned(raw,0).unwrap();
  assert_eq!(decoded.kind,Kind::Ping);
  assert_eq!(decoded.version,1);
  let future=std::fs::read(golden_dir.join("celact06_future_version.bin")).unwrap();
  assert!(matches!(decode_owned(future,0),Err(Error::Protocol)));
 }
}
