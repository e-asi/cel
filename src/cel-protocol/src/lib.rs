//! Bounded HTTP/1.1 and WebSocket frame parsing primitives.
//! Not a complete HTTP/2, TLS, streaming or WebSocket message stack.
use std::collections::BTreeMap;
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct Limits{pub max_headers:usize,pub max_header_bytes:usize,pub max_body:usize}
impl Default for Limits{
 fn default()->Self{Self{max_headers:1024,max_header_bytes:256*1024,max_body:64*1024*1024}}
}
#[derive(Debug,Clone,PartialEq,Eq)]
pub enum Error{Invalid,TooLarge,Unsupported,Smuggling}
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct Request{
 pub method:String,pub target:String,pub version:String,
 pub headers:BTreeMap<String,String>,pub body:Vec<u8>,
}
fn token(b:u8)->bool{
 b.is_ascii_alphanumeric()||b"!#$%&'*+-.^_|~".contains(&b)||b==0x60
}
fn find(haystack:&[u8],needle:&[u8])->Option<usize>{
 haystack.windows(needle.len()).position(|slice|slice==needle)
}
pub fn parse_http1(input:&[u8],limits:&Limits)->Result<Option<(Request,usize)>,Error>{
 let end=match find(input,b"\r\n\r\n"){
  Some(offset)=>offset+4,
  None=>{
   if input.len()>limits.max_header_bytes{return Err(Error::TooLarge);}
   return Ok(None);
  }
 };
 if end>limits.max_header_bytes{return Err(Error::TooLarge);}
 let text=std::str::from_utf8(&input[..end-4]).map_err(|_|Error::Invalid)?;
 if text.contains('\0'){return Err(Error::Invalid);}
 let mut lines=text.split("\r\n");
 let first=lines.next().ok_or(Error::Invalid)?;
 let items:Vec<_>=first.split(' ').collect();
 if items.len()!=3{return Err(Error::Invalid);}
 let method=items[0];let target=items[1];let version=items[2];
 if method.is_empty()||!method.bytes().all(token)||target.is_empty()||
  target.bytes().any(|b|b<=32||b==127)||
  !matches!(version,"HTTP/1.0"|"HTTP/1.1"){return Err(Error::Invalid);}
 let mut headers=BTreeMap::new();let mut count=0usize;
 for line in lines{
  count+=1;if count>limits.max_headers{return Err(Error::TooLarge);}
  if line.starts_with(' ')||line.starts_with('\t'){return Err(Error::Smuggling);}
  let (name,value)=line.split_once(':').ok_or(Error::Invalid)?;
  if name.is_empty()||!name.bytes().all(token){return Err(Error::Invalid);}
  let value=value.trim_matches(|c|c==' '||c=='\t');
  if value.bytes().any(|b|b==0||b==13||b==10||b==127){return Err(Error::Invalid);}
  if headers.insert(name.to_ascii_lowercase(),value.to_string()).is_some(){
   return Err(Error::Smuggling);
  }
 }
 if version=="HTTP/1.1"&&!headers.contains_key("host"){return Err(Error::Invalid);}
 let length=headers.get("content-length");
 let encoding=headers.get("transfer-encoding");
 if length.is_some()&&encoding.is_some(){return Err(Error::Smuggling);}
 let (body,consumed)=if let Some(encoding)=encoding{
  if !encoding.eq_ignore_ascii_case("chunked"){return Err(Error::Unsupported);}
  match chunks(&input[end..],limits.max_body)?{
   Some((data,count))=>(data,end+count),
   None=>return Ok(None),
  }
 }else if let Some(length)=length{
  if length.is_empty()||!length.bytes().all(|b|b.is_ascii_digit()){
   return Err(Error::Smuggling);
  }
  let n=length.parse::<usize>().map_err(|_|Error::TooLarge)?;
  if n>limits.max_body{return Err(Error::TooLarge);}
  let finish=end.checked_add(n).ok_or(Error::TooLarge)?;
  if input.len()<finish{return Ok(None);}
  (input[end..finish].to_vec(),finish)
 }else{(Vec::new(),end)};
 Ok(Some((Request{method:method.into(),target:target.into(),
  version:version.into(),headers,body},consumed)))
}
fn chunks(input:&[u8],limit:usize)->Result<Option<(Vec<u8>,usize)>,Error>{
 let mut pos=0;let mut body=Vec::new();
 loop{
  let Some(line_end)=find(&input[pos..],b"\r\n") else{return Ok(None);};
  if line_end>64{return Err(Error::TooLarge);}
  let raw=&input[pos..pos+line_end];
  if raw.is_empty()||raw.iter().any(|b|!b.is_ascii_hexdigit()){
   return Err(Error::Unsupported);
  }
  let count=usize::from_str_radix(std::str::from_utf8(raw).map_err(|_|Error::Invalid)?,16)
   .map_err(|_|Error::TooLarge)?;
  pos=pos.checked_add(line_end+2).ok_or(Error::TooLarge)?;
  if count==0{
   if input.len()<pos+2{return Ok(None);}
   if &input[pos..pos+2]!=b"\r\n"{return Err(Error::Unsupported);}
   return Ok(Some((body,pos+2)));
  }
  if body.len().checked_add(count).is_none_or(|n|n>limit){return Err(Error::TooLarge);}
  let end=pos.checked_add(count+2).ok_or(Error::TooLarge)?;
  if input.len()<end{return Ok(None);}
  if &input[pos+count..end]!=b"\r\n"{return Err(Error::Invalid);}
  body.extend_from_slice(&input[pos..pos+count]);pos=end;
 }
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum WsOpcode{Continuation,Text,Binary,Close,Ping,Pong}
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct WsFrame{pub fin:bool,pub opcode:WsOpcode,pub payload:Vec<u8>}
pub fn parse_ws_frame(
 input:&[u8],expect_mask:bool,max_payload:usize
)->Result<Option<(WsFrame,usize)>,Error>{
 if input.len()<2{return Ok(None);}
 let fin=input[0]&0x80!=0;
 if input[0]&0x70!=0{return Err(Error::Unsupported);}
 let opcode=match input[0]&0x0f{
  0=>WsOpcode::Continuation,1=>WsOpcode::Text,2=>WsOpcode::Binary,
  8=>WsOpcode::Close,9=>WsOpcode::Ping,10=>WsOpcode::Pong,
  _=>return Err(Error::Unsupported),
 };
 let masked=input[1]&0x80!=0;
 if masked!=expect_mask{return Err(Error::Invalid);}
 let mut pos=2;let mut len=(input[1]&0x7f) as u64;
 if len==126{
  if input.len()<4{return Ok(None);}
  len=u16::from_be_bytes([input[2],input[3]]) as u64;pos=4;
  if len<126{return Err(Error::Invalid);}
 }else if len==127{
  if input.len()<10{return Ok(None);}
  len=u64::from_be_bytes(input[2..10].try_into().map_err(|_|Error::Invalid)?);
  pos=10;if len<65536||len&(1<<63)!=0{return Err(Error::Invalid);}
 }
 if matches!(opcode,WsOpcode::Close|WsOpcode::Ping|WsOpcode::Pong)&&(!fin||len>125){
  return Err(Error::Invalid);
 }
 if len>max_payload as u64{return Err(Error::TooLarge);}
 let mask=if masked{
  if input.len()<pos+4{return Ok(None);}
  let bytes: [u8;4]=input[pos..pos+4].try_into().map_err(|_|Error::Invalid)?;
  pos+=4;bytes
 }else{[0;4]};
 let len=usize::try_from(len).map_err(|_|Error::TooLarge)?;
 let end=pos.checked_add(len).ok_or(Error::TooLarge)?;
 if input.len()<end{return Ok(None);}
 let mut payload=input[pos..end].to_vec();
 if masked{for (i,b) in payload.iter_mut().enumerate(){*b^=mask[i%4];}}
 if opcode==WsOpcode::Text&&fin&&std::str::from_utf8(&payload).is_err(){
  return Err(Error::Invalid);
 }
 if opcode==WsOpcode::Close&&payload.len()==1{return Err(Error::Invalid);}
 Ok(Some((WsFrame{fin,opcode,payload},end)))
}
#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn http_header_smuggling_rejected(){
  let valid=b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
  assert_eq!(parse_http1(valid,&Limits::default()).unwrap().unwrap().0.method,"GET");
  let invalid=b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n";
  assert_eq!(parse_http1(invalid,&Limits::default()),Err(Error::Smuggling));
 }
 #[test]
 fn ws_masked_text(){
  let bytes=[0x81,0x82,1,2,3,4,0x48^1,0x69^2];
  let (frame,read)=parse_ws_frame(&bytes,true,128).unwrap().unwrap();
  assert_eq!(frame.payload,b"Hi");assert_eq!(read,bytes.len());
 }
}
