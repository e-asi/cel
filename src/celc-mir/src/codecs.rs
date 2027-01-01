//! Bounded pure UTF-8, hex and JSON intrinsics. No I/O or host handles.
use crate::sum_layout::{FloatValue, Value};
use base64ct::{Base64, Base64UrlUnpadded, Encoding};
use serde_json::Value as Json;
use std::io::{self,Write};
use celc_parser::value_builtins::ValueBuiltin;
pub mod bin_fast;
pub mod bin_pattern;
pub mod crypto;
mod re;
pub(crate) mod term_wire;
mod text_ops;
mod zip;
pub mod zlib;
pub const MAX_BYTES:usize=512*1024;
#[inline]
pub fn max_codec_bytes()->usize{celc_parser::value_limits::max_codec_bytes().unwrap_or(celc_parser::value_limits::DEFAULT_MAX_CODEC_BYTES)}
#[inline]
fn max_codec_depth()->usize{crate::sum_layout::max_type_depth()}
#[inline]
fn max_codec_nodes()->usize{crate::value_wire::max_wire_nodes()}
/// A sequence of one-byte Nil nodes can expand to a vector of typed records.
/// Reserve the records, their fields, and native/arena copies before decoding.
pub fn expanded_token_scratch(input_bytes: usize) -> usize {
 input_bytes.min(max_codec_bytes()).saturating_mul(32 * std::mem::size_of::<Value>())
}
pub fn is_builtin(name:&str)->bool{
 ValueBuiltin::from_name(name).is_some()||crate::heap_codec::is_builtin(name)
}
type Result<T>=std::result::Result<T,String>;
struct Guard<'a>{bytes:&'a[u8],at:usize,nodes:usize,max_depth:usize,max_nodes:usize}
impl Guard<'_>{
 #[inline]
 fn space(&mut self){while self.at<self.bytes.len()&&matches!(self.bytes[self.at],b' '|b'\n'|b'\r'|b'\t'){self.at+=1;}}
 #[inline]
 fn decode_string(&mut self)->Result<String>{
  let start=self.at;
  if self.bytes.get(self.at)!=Some(&b'"'){return Err("JSON object key must be a string".into());}
  self.at+=1;
  let mut has_escape=false;
  while self.at<self.bytes.len(){
   let b=self.bytes[self.at];
   if b==b'"'{
    self.at+=1;
    // Input `&str` is already valid UTF-8, and boundaries are ASCII `"` bytes.
    let raw=unsafe{std::str::from_utf8_unchecked(&self.bytes[start..self.at])};
    if !has_escape{
     return Ok(raw[1..raw.len()-1].to_owned());
    }
    return serde_json::from_str(raw).map_err(|error|error.to_string());
   }
   if b==b'\\'{has_escape=true;self.at+=2;continue;}
   if b<0x20{return Err("control character in JSON string".into());}
   self.at+=1;
  }
  Err("unterminated JSON string".into())
 }
 fn value(&mut self,depth:usize)->Result<Json>{
  self.space();self.nodes+=1;if depth>self.max_depth||self.nodes>self.max_nodes{return Err("JSON exceeds configured depth or node limit".into());}
  let value=match self.bytes.get(self.at){
   Some(b'{')=>{self.at+=1;self.space();let mut values=serde_json::Map::new();if self.bytes.get(self.at)==Some(&b'}'){self.at+=1;return Ok(Json::Object(values));}
    loop{self.space();let key=self.decode_string()?;if values.contains_key(&key){return Err("duplicate JSON object key".into());}self.space();if self.bytes.get(self.at)!=Some(&b':'){return Err("JSON object needs ':'".into());}self.at+=1;let value=self.value(depth+1)?;values.insert(key,value);self.space();match self.bytes.get(self.at){Some(b'}')=>{self.at+=1;break;},Some(b',')=>self.at+=1,_=>return Err("JSON object needs ',' or '}'".into())}}Json::Object(values)
   },
   Some(b'[')=>{self.at+=1;self.space();let mut values=vec![];if self.bytes.get(self.at)==Some(&b']'){self.at+=1;return Ok(Json::Array(values));}loop{values.push(self.value(depth+1)?);self.space();match self.bytes.get(self.at){Some(b']')=>{self.at+=1;break;},Some(b',')=>self.at+=1,_=>return Err("JSON array needs ',' or ']'".into())}}Json::Array(values)},
   Some(b'"')=>Json::String(self.decode_string()?),
   Some(_)=>{let start=self.at;while self.at<self.bytes.len()&&!matches!(self.bytes[self.at],b' '|b'\n'|b'\r'|b'\t'|b','|b']'|b'}'){self.at+=1;}if self.at==start{return Err("invalid JSON value".into());}let token=std::str::from_utf8(&self.bytes[start..self.at]).map_err(|_|"invalid JSON UTF-8")?;match token{"null"=>Json::Null,"true"=>Json::Bool(true),"false"=>Json::Bool(false),_=>Json::Number(token.parse::<serde_json::Number>().map_err(|error|error.to_string())?)}},
   None=>return Err("missing JSON value".into()),
  };Ok(value)
 }
}
pub fn parse(text:&str)->Result<Json>{
 if text.len()>max_codec_bytes(){return Err("JSON exceeds codec byte limit".into());}let mut guard=Guard{bytes:text.as_bytes(),at:0,nodes:0,max_depth:max_codec_depth(),max_nodes:max_codec_nodes()};let value=guard.value(0)?;guard.space();if guard.at!=text.len(){return Err("trailing JSON data".into());}Ok(value)
}
struct Bounded(Vec<u8>,usize);
impl Write for Bounded{fn write(&mut self,bytes:&[u8])->io::Result<usize>{if self.0.len().checked_add(bytes.len()).is_none_or(|size|size>self.1){return Err(io::Error::other("encoded value exceeds codec byte limit"));}self.0.extend_from_slice(bytes);Ok(bytes.len())}fn flush(&mut self)->io::Result<()>{Ok(())}}
fn check_json_limits(value:&Json,depth:usize,nodes:&mut usize)->Result<()>{
 *nodes+=1;
 if depth>max_codec_depth()||*nodes>max_codec_nodes(){return Err("JSON exceeds configured depth or node limit".into());}
 match value{
  Json::Array(items)=>{for item in items{check_json_limits(item,depth+1,nodes)?;}}
  Json::Object(map)=>{for v in map.values(){check_json_limits(v,depth+1,nodes)?;}}
  _=>{}
 }
 Ok(())
}
fn encode(value:&Json)->Result<String>{
 let mut nodes=0usize;
 check_json_limits(value,0,&mut nodes)?;
 let mut bytes=Bounded(Vec::with_capacity(64),max_codec_bytes());
 serde_json::to_writer(&mut bytes,value).map_err(|error|error.to_string())?;
 String::from_utf8(bytes.0).map_err(|_|"invalid encoded UTF-8".into())
}
fn raw_json(value:&Value)->Result<&str>{
 let Value::Record(fields)=value else{return Err("invalid Json representation".into())};
 let [Value::Text(text)]=fields.as_slice() else{return Err("invalid Json representation".into())};
 if text.len()>max_codec_bytes(){return Err("JSON exceeds codec byte limit".into());}
 Ok(text)
}
fn json(value:Json)->Result<Value>{encode(&value).map(|text|Value::Record(vec![Value::Text(text)]))}
fn document(value:&Value)->Result<Json>{parse(raw_json(value)?)}
pub fn json_text(value:&Value)->Result<String>{Ok(raw_json(value)?.to_owned())}

fn validate_json_number(bytes:&[u8])->bool{
 if bytes.is_empty(){return false;}
 let mut i=0usize;
 if bytes[i]==b'-'{i+=1;if i==bytes.len(){return false;}}
 if bytes[i]==b'0'{
  i+=1;
 }else if bytes[i].is_ascii_digit(){
  while i<bytes.len()&&bytes[i].is_ascii_digit(){i+=1;}
 }else{
  return false;
 }
 if i<bytes.len()&&bytes[i]==b'.'{
  i+=1;
  let frac_start=i;
  while i<bytes.len()&&bytes[i].is_ascii_digit(){i+=1;}
  if i==frac_start{return false;}
 }
 if i<bytes.len()&&(bytes[i]==b'e'||bytes[i]==b'E'){
  i+=1;
  if i<bytes.len()&&(bytes[i]==b'+'||bytes[i]==b'-'){i+=1;}
  let exp_start=i;
  while i<bytes.len()&&bytes[i].is_ascii_digit(){i+=1;}
  if i==exp_start{return false;}
 }
 i==bytes.len()
}

struct CanonicalParser<'a>{bytes:&'a[u8],at:usize,nodes:usize,max_bytes:usize,max_depth:usize,max_nodes:usize,out:Vec<u8>}
impl<'a> CanonicalParser<'a>{
 #[inline]
 fn space(&mut self){while self.at<self.bytes.len()&&matches!(self.bytes[self.at],b' '|b'\n'|b'\r'|b'\t'){self.at+=1;}}
 #[inline]
 fn push_bytes(&mut self,s:&[u8])->Result<()>{
  if self.out.len()+s.len()>self.max_bytes{return Err("encoded value exceeds codec byte limit".into());}
  self.out.extend_from_slice(s);
  Ok(())
 }
 fn scan_string(&mut self)->Result<(&'a str,bool)>{
  let start=self.at;
  if self.bytes.get(self.at)!=Some(&b'"'){return Err("JSON object key must be a string".into());}
  self.at+=1;
  let mut has_escape=false;
  while self.at<self.bytes.len(){
   let b=self.bytes[self.at];
   if b==b'"'{
    self.at+=1;
    let raw=unsafe{std::str::from_utf8_unchecked(&self.bytes[start..self.at])};
    return Ok((raw,has_escape));
   }
   if b==b'\\'{
    has_escape=true;
    self.at+=2;
    continue;
   }
   if b<0x20{return Err("control character in JSON string".into());}
   self.at+=1;
  }
  Err("unterminated JSON string".into())
 }
 fn emit_string(&mut self,raw:&'a str,has_escape:bool)->Result<std::borrow::Cow<'a,str>>{
  if !has_escape{
   self.push_bytes(raw.as_bytes())?;
   return Ok(std::borrow::Cow::Borrowed(&raw[1..raw.len()-1]));
  }
  let decoded:String=serde_json::from_str(raw).map_err(|e|e.to_string())?;
  let mut buf=Bounded(Vec::with_capacity(raw.len()),self.max_bytes);
  serde_json::to_writer(&mut buf,&decoded).map_err(|e|e.to_string())?;
  self.push_bytes(&buf.0)?;
  Ok(std::borrow::Cow::Owned(decoded))
 }
 fn value(&mut self,depth:usize)->Result<()>{
  self.space();
  self.nodes+=1;
  if depth>self.max_depth||self.nodes>self.max_nodes{return Err("JSON exceeds configured depth or node limit".into());}
  match self.bytes.get(self.at){
   Some(b'{')=>{
    self.at+=1;
    self.push_bytes(b"{")?;
    self.space();
    if self.bytes.get(self.at)==Some(&b'}'){self.at+=1;self.push_bytes(b"}")?;return Ok(());}
    let mut keys:Vec<std::borrow::Cow<'a,str>>=Vec::with_capacity(8);
    let mut key_set:Option<std::collections::HashSet<std::borrow::Cow<'a,str>>>=None;
    let mut first=true;
    loop{
     if !first{self.push_bytes(b",")?;}
     first=false;
     self.space();
     let (raw_k,has_esc)=self.scan_string()?;
     let key=self.emit_string(raw_k,has_esc)?;
     if let Some(ref mut set)=key_set{
      if !set.insert(key){return Err("duplicate JSON object key".into());}
     }else{
      if keys.iter().any(|k|k==&key){return Err("duplicate JSON object key".into());}
      if keys.len()>=8{
       let mut set:std::collections::HashSet<std::borrow::Cow<'a,str>>=keys.drain(..).collect();
       set.insert(key);
       key_set=Some(set);
      }else{
       keys.push(key);
      }
     }
     self.space();
     if self.bytes.get(self.at)!=Some(&b':'){return Err("JSON object needs ':'".into());}
     self.at+=1;
     self.push_bytes(b":")?;
     self.value(depth+1)?;
     self.space();
     match self.bytes.get(self.at){
      Some(b'}')=>{self.at+=1;self.push_bytes(b"}")?;break;}
      Some(b',')=>{self.at+=1;}
      _=>return Err("JSON object needs ',' or '}'".into()),
     }
    }
    Ok(())
   }
   Some(b'[')=>{
    self.at+=1;
    self.push_bytes(b"[")?;
    self.space();
    if self.bytes.get(self.at)==Some(&b']'){self.at+=1;self.push_bytes(b"]")?;return Ok(());}
    let mut first=true;
    loop{
     if !first{self.push_bytes(b",")?;}
     first=false;
     self.value(depth+1)?;
     self.space();
     match self.bytes.get(self.at){
      Some(b']')=>{self.at+=1;self.push_bytes(b"]")?;break;}
      Some(b',')=>{self.at+=1;}
      _=>return Err("JSON array needs ',' or ']'".into()),
     }
    }
    Ok(())
   }
   Some(b'"')=>{
    let (raw,has_esc)=self.scan_string()?;
    let _=self.emit_string(raw,has_esc)?;
    Ok(())
   }
   Some(_)=>{
    let start=self.at;
    while self.at<self.bytes.len()&&!matches!(self.bytes[self.at],b' '|b'\n'|b'\r'|b'\t'|b','|b']'|b'}'){self.at+=1;}
    if self.at==start{return Err("invalid JSON value".into());}
    let tok=&self.bytes[start..self.at];
    match tok{
     b"null"|b"true"|b"false"=>self.push_bytes(tok),
     _=>{
      if !validate_json_number(tok){return Err("invalid JSON number".into());}
      self.push_bytes(tok)
     }
    }
   }
   None=>Err("missing JSON value".into()),
  }
 }
}

pub fn parse_canonical(input:&str)->Result<String>{
 let max_bytes=max_codec_bytes();
 if input.len()>max_bytes{return Err("JSON exceeds codec byte limit".into());}
 let mut p=CanonicalParser{
  bytes:input.as_bytes(),at:0,nodes:0,
  max_bytes,max_depth:max_codec_depth(),max_nodes:max_codec_nodes(),
  out:Vec::with_capacity(input.len()),
 };
 p.value(0)?;
 p.space();
 if p.at!=input.len(){return Err("trailing JSON data".into());}
 Ok(unsafe{String::from_utf8_unchecked(p.out)})
}

fn skip_json_string(bytes:&[u8],mut i:usize)->Option<(usize,bool)>{
 if bytes.get(i)!=Some(&b'"'){return None;}
 i+=1;
 let mut has_esc=false;
 while i<bytes.len(){
  let b=bytes[i];
  if b==b'"'{return Some((i+1,has_esc));}
  if b==b'\\'{has_esc=true;i+=2;continue;}
  i+=1;
 }
 None
}

fn skip_json_value(bytes:&[u8],mut i:usize)->Option<usize>{
 while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
 match *bytes.get(i)?{
  b'"'=>skip_json_string(bytes,i).map(|(end,_)|end),
  b'{'|b'['=>{
   let mut depth=0usize;
   while i<bytes.len(){
    match bytes[i]{
     b'"'=>{i=skip_json_string(bytes,i)?.0;}
     b'{'|b'['=>{depth+=1;i+=1;}
     b'}'|b']'=>{depth-=1;i+=1;if depth==0{return Some(i);}}
     _=>{i+=1;}
    }
   }
   None
  }
  _=>{
   let start=i;
   while i<bytes.len()&&!matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'|b','|b']'|b'}'){i+=1;}
   (i>start).then_some(i)
  }
 }
}

pub fn json_at_raw(raw:&str,target:usize)->Option<&str>{
 let bytes=raw.as_bytes();
 let mut i=0usize;
 while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
 if bytes.get(i)!=Some(&b'['){return None;}
 i+=1;
 let mut idx=0usize;
 loop{
  while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
  if bytes.get(i)==Some(&b']'){return None;}
  let v_start=i;
  let v_end=skip_json_value(bytes,i)?;
  if idx==target{return Some(&raw[v_start..v_end]);}
  idx+=1;
  i=v_end;
  while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
  match bytes.get(i){
   Some(b',')=>{i+=1;}
   _=>return None,
  }
 }
}

pub fn json_get_raw<'a>(raw:&'a str,key:&str)->Option<&'a str>{
 let bytes=raw.as_bytes();
 let mut i=0usize;
 while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
 if bytes.get(i)!=Some(&b'{'){return None;}
 i+=1;
 loop{
  while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
  if bytes.get(i)==Some(&b'}'){return None;}
  let k_start=i;
  let (k_end,has_esc)=skip_json_string(bytes,i)?;
  i=k_end;
  while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
  if bytes.get(i)!=Some(&b':'){return None;}
  i+=1;
  while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
  let v_start=i;
  let v_end=skip_json_value(bytes,i)?;
  let matched=if !has_esc{
   &raw[k_start+1..k_end-1]==key
  }else{
   serde_json::from_str::<String>(&raw[k_start..k_end]).ok().as_deref()==Some(key)
  };
  if matched{return Some(&raw[v_start..v_end]);}
  i=v_end;
  while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
  match bytes.get(i){
   Some(b',')=>{i+=1;}
   _=>return None,
  }
 }
}

#[inline]
pub fn json_as_u64_raw(raw:&str)->Option<u64>{
 let b=raw.as_bytes();
 if !b.is_empty()&&b.iter().all(|c|c.is_ascii_digit()){raw.parse::<u64>().ok()}else{None}
}
#[inline]
pub fn json_as_i64_raw(raw:&str)->Option<i64>{
 let b=raw.as_bytes();
 if b.is_empty(){return None;}
 let digits=if b[0]==b'-'{&b[1..]}else{b};
 if !digits.is_empty()&&digits.iter().all(|c|c.is_ascii_digit()){raw.parse::<i64>().ok()}else{None}
}
#[inline]
pub fn json_as_bool_raw(raw:&str)->Option<bool>{
 match raw{"true"=>Some(true),"false"=>Some(false),_=>None}
}
#[inline]
pub fn json_is_null_raw(raw:&str)->bool{raw=="null"}
#[inline]
pub fn json_escape_str(s:&str)->Result<String>{
 serde_json::to_string(s).map_err(|e|e.to_string())
}
#[inline]
pub fn json_unescape_str(raw:&str)->Result<String>{
 serde_json::from_str::<String>(raw).map_err(|e|e.to_string())
}
#[inline]
pub fn json_format_f64(bits:u64)->Result<String>{
 let num=serde_json::Number::from_f64(f64::from_bits(bits)).ok_or_else(||"JSON needs a finite number".to_string())?;
 Ok(num.to_string())
}
#[inline]
pub fn json_as_f64_raw(raw:&str)->Option<f64>{
 serde_json::from_str::<Json>(raw).ok().and_then(|v|v.as_f64()).filter(|x|x.is_finite())
}
#[inline]
pub fn json_as_str_raw(raw:&str)->Option<std::borrow::Cow<'_,str>>{
 let b=raw.as_bytes();
 if b.len()>=2&&b[0]==b'"'&&b[b.len()-1]==b'"'{
  let inner=&raw[1..raw.len()-1];
  if !inner.as_bytes().contains(&b'\\'){
   Some(std::borrow::Cow::Borrowed(inner))
  }else{
   serde_json::from_str::<String>(raw).ok().map(std::borrow::Cow::Owned)
  }
 }else{
  None
 }
}
pub fn json_keys_raw(raw:&str)->Option<Vec<String>>{
 let bytes=raw.as_bytes();
 let mut i=0usize;
 while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
 if bytes.get(i)!=Some(&b'{'){return None;}
 i+=1;
 while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
 if bytes.get(i)==Some(&b'}'){return Some(Vec::new());}
 let mut keys=Vec::with_capacity(8);
 loop{
  while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
  let k_start=i;
  let (k_end,has_esc)=skip_json_string(bytes,i)?;
  i=k_end;
  while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
  if bytes.get(i)!=Some(&b':'){return None;}
  i+=1;
  i=skip_json_value(bytes,i)?;
  if !has_esc{
   keys.push(raw[k_start+1..k_end-1].to_owned());
  }else{
   keys.push(serde_json::from_str::<String>(&raw[k_start..k_end]).ok()?);
  }
  while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
  match bytes.get(i){
   Some(b',')=>{i+=1;}
   Some(b'}')=>{break;}
   _=>return None,
  }
 }
 keys.sort_unstable();
 Some(keys)
}
pub fn json_len_raw(raw:&str)->Option<u64>{
 let bytes=raw.as_bytes();
 let mut i=0usize;
 while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
 match bytes.get(i){
  Some(b'{')=>{
   i+=1;
   while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
   if bytes.get(i)==Some(&b'}'){return Some(0);}
   let mut count=0u64;
   loop{
    while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
    let (k_end,_)=skip_json_string(bytes,i)?;
    i=k_end;
    while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
    if bytes.get(i)!=Some(&b':'){return None;}
    i+=1;
    i=skip_json_value(bytes,i)?;
    count+=1;
    while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
    match bytes.get(i){
     Some(b',')=>{i+=1;}
     Some(b'}')=>{return Some(count);}
     _=>return None,
    }
   }
  }
  Some(b'[')=>{
   i+=1;
   while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
   if bytes.get(i)==Some(&b']'){return Some(0);}
   let mut count=0u64;
   loop{
    i=skip_json_value(bytes,i)?;
    count+=1;
    while i<bytes.len()&&matches!(bytes[i],b' '|b'\n'|b'\r'|b'\t'){i+=1;}
    match bytes.get(i){
     Some(b',')=>{i+=1;}
     Some(b']')=>{return Some(count);}
     _=>return None,
    }
   }
  }
  _=>None,
 }
}
fn text(value:&Value)->Result<&str>{if let Value::Text(text)=value{if text.len()>max_codec_bytes(){return Err("text exceeds codec byte limit".into());}Ok(text)}else{Err("expected String".into())}}
fn bytes(value:&Value)->Result<&[u8]>{if let Value::Bytes(bytes)=value{if bytes.len()>max_codec_bytes(){return Err("binary exceeds codec byte limit".into());}Ok(bytes)}else{Err("expected Binary".into())}}
fn success(value:Result<Value>)->Value{match value{Ok(value)=>Value::Ok(Box::new(value)),Err(error)=>Value::Err(Box::new(Value::Text(error)))}}
fn some(value:Option<Value>)->Value{value.map(|value|Value::Some(Box::new(value))).unwrap_or(Value::None)}
const MAX_CONFIG_NAME:usize=192;
fn config_name(name:&str)->bool{!name.is_empty()&&name.len()<=MAX_CONFIG_NAME&&name.bytes().all(|byte|byte.is_ascii_alphanumeric()||matches!(byte,b'_'|b'-'|b'.'))}
fn config_unescape(body:&str)->Result<String>{
 let mut out=String::with_capacity(body.len());let mut chars=body.chars();
 while let Some(character)=chars.next(){
  if character!='\\'{out.push(character);continue;}
  match chars.next(){Some('\\')=>out.push('\\'),Some('"')=>out.push('"'),Some('n')=>out.push('\n'),Some('t')=>out.push('\t'),Some('r')=>out.push('\r'),_=>return Err("unknown escape in quoted configuration value".into())}
 }
 Ok(out)
}
fn config_value(raw:&str)->Result<String>{
 let raw=raw.trim();
 if raw.len()>=2{
  let bytes=raw.as_bytes();let first=bytes[0];let last=bytes[bytes.len()-1];
  if first==last&&matches!(first,b'"'|b'\''){let body=&raw[1..raw.len()-1];return if first==b'\''{Ok(body.into())}else{config_unescape(body)};}
 }
 Ok(raw.into())
}
/// Flat `section.key` configuration text. Line comments start a line; a value
/// is everything after the first `=`/`:` up to the end of the line.
pub fn parse_config(input:&str)->Result<Json>{
 if input.len()>max_codec_bytes(){return Err("configuration exceeds codec byte limit".into());}
 let mut values=serde_json::Map::new();let mut prefix=String::new();
 for (offset,line) in input.lines().enumerate(){
  let number=offset+1;let line=line.trim();
  if line.is_empty()||line.starts_with('#')||line.starts_with(';'){continue;}
  if let Some(body)=line.strip_prefix('['){
   let name=body.strip_suffix(']').ok_or_else(||format!("configuration line {number}: section header needs ']'"))?.trim();
   if !config_name(name){return Err(format!("configuration line {number}: invalid section name"));}
   prefix=format!("{name}.");continue;
  }
  let split=line.find(['=',':']).ok_or_else(||format!("configuration line {number}: expected key=value"))?;
  let key=line[..split].trim();
  if !config_name(key){return Err(format!("configuration line {number}: invalid key"));}
  let full=format!("{prefix}{key}");
  if values.contains_key(&full){return Err(format!("duplicate configuration key '{full}'"));}
  values.insert(full,Json::String(config_value(line[split+1..].trim())?));
 }
 Ok(Json::Object(values))
}
pub fn merge_config(base:&Json,overlay:&Json,depth:usize)->Result<Json>{
 if depth>max_codec_depth(){return Err("configuration nesting exceeds configured depth limit".into());}
 match(base,overlay){
  (Json::Object(base),Json::Object(overlay))=>{
   let mut out=base.clone();
   for (key,value) in overlay{
    let merged=match out.get(key){Some(existing)=>merge_config(existing,value,depth+1)?,_=>value.clone()};
    out.insert(key.clone(),merged);
   }
   Ok(Json::Object(out))
  }
  _=>Ok(overlay.clone()),
 }
}
/// Whole-key match wins over dotted traversal, so `database.port` stays
/// addressable even though `parse` produces flat keys that contain dots.
fn config_get<'a>(root:&'a Json,path:&str)->Option<&'a Json>{
 if path.is_empty(){return None;}
 if let Some(value)=root.get(path){return Some(value);}
 let mut current=root;
 for part in path.split('.'){if part.is_empty(){return None;}current=current.get(part)?;}
 Some(current)
}
fn config_integer(value:&Json)->Option<i64>{match value{Json::Number(number)=>number.as_i64(),Json::String(text)=>text.trim().parse().ok(),_=>None}}
fn config_boolean(value:&Json)->Option<bool>{match value{
 Json::Bool(flag)=>Some(*flag),
 Json::Number(number)=>match number.as_u64(){Some(0)=>Some(false),Some(1)=>Some(true),_=>None},
 Json::String(text)=>match text.trim().to_ascii_lowercase().as_str(){"true"|"yes"|"on"=>Some(true),"false"|"no"|"off"=>Some(false),"1"=>Some(true),"0"=>Some(false),_=>None},
 _=>None,
}}
pub fn execute(name:&str,args:&[&Value])->Result<Value>{
 if crate::heap_codec::is_builtin(name){return crate::heap_codec::execute(name,args);}
 let builtin=ValueBuiltin::from_name(name).ok_or("unknown value intrinsic or incompatible arguments")?;
 execute_builtin(builtin,args)
}
// Keep the encode loop out of the shared intrinsic dispatcher.
#[inline(never)]
fn hex_encode(bytes:&[u8])->Result<Value>{
 const DIGITS:&[u8;16]=b"0123456789abcdef";
 if bytes.len()>max_codec_bytes()/2{return Err("hex output exceeds codec byte limit".into());}
 let mut out=String::with_capacity(bytes.len()*2);
 for &byte in bytes{
  out.push(char::from(DIGITS[usize::from(byte>>4)]));
  out.push(char::from(DIGITS[usize::from(byte&0x0f)]));
 }
 Ok(Value::Text(out))
}

fn hex_decode(input: &str) -> Result<Value> {
    const INVALID: u8 = 0xff;
    const DIGITS: [u8; 256] = {
        let mut digits = [INVALID; 256];
        let mut digit = 0u8;
        while digit < 16 {
            if digit < 10 {
                digits[(b'0' + digit) as usize] = digit;
            } else {
                digits[(b'a' + digit - 10) as usize] = digit;
                digits[(b'A' + digit - 10) as usize] = digit;
            }
            digit += 1;
        }
        digits
    };
    if !input.len().is_multiple_of(2) { return Err("hex needs an even byte count".into()); }
    let mut out = Vec::with_capacity(input.len() / 2);
    for pair in input.as_bytes().as_chunks::<2>().0 {
        let high = DIGITS[usize::from(pair[0])];
        let low = DIGITS[usize::from(pair[1])];
        if high == INVALID || low == INVALID { return Err("invalid hex".into()); }
        out.push((high << 4) | low);
    }
    Ok(Value::Bytes(out.into()))
}

/// Unary codecs accept borrowed buffers from either execution engine.
pub fn execute_text_codec(op: ValueBuiltin, input: &str) -> Result<Value> {
    if input.len() > max_codec_bytes() { return Err("text exceeds codec byte limit".into()); }
    match op {
        ValueBuiltin::TextEncodeUtf8 => Ok(Value::Bytes(input.as_bytes().to_vec().into())),
        ValueBuiltin::BinaryHexDecode => Ok(success(hex_decode(input))),
        ValueBuiltin::BinaryBase64Decode | ValueBuiltin::BinaryBase64UrlDecode => {
            let decoded = if op == ValueBuiltin::BinaryBase64Decode {
                Base64::decode_vec(input)
            } else {
                Base64UrlUnpadded::decode_vec(input)
            };
            Ok(success(decoded.map(Value::bytes).map_err(|_| "invalid Base64".into())))
        }
        ValueBuiltin::TextTrim => Ok(Value::Text(input.trim().into())),
        ValueBuiltin::TextLowerAscii => Ok(Value::Text(input.to_ascii_lowercase())),
        ValueBuiltin::TextUpperAscii => Ok(Value::Text(input.to_ascii_uppercase())),
        ValueBuiltin::UriPercentEncode => text_ops::percent_encode_str(input).map(Value::Text),
        ValueBuiltin::UriPercentDecode => Ok(success(text_ops::percent_decode_bytes(input.as_bytes()).map(Value::Text))),
        ValueBuiltin::JsonParse => Ok(success(parse_canonical(input).map(|s| Value::Record(vec![Value::Text(s)])))),
        _ => Err("expected unary text codec".into()),
    }
}

fn base64_encode<E: Encoding>(input: &[u8]) -> Result<Value> {
    if E::encoded_len(input) > max_codec_bytes() {
        return Err("Base64 output exceeds codec byte limit".into());
    }
    Ok(Value::Text(E::encode_string(input)))
}

pub fn execute_binary_codec(op: ValueBuiltin, input: &[u8]) -> Result<Value> {
    if input.len() > max_codec_bytes() { return Err("binary exceeds codec byte limit".into()); }
    match op {
        ValueBuiltin::BinaryHexEncode => hex_encode(input),
        ValueBuiltin::BinaryBase64Encode => base64_encode::<Base64>(input),
        ValueBuiltin::BinaryBase64EncodeBytes => {
            let out_len = Base64::encoded_len(input);
            if out_len > max_codec_bytes() {
                return Err("Base64 output exceeds codec byte limit".into());
            }
            let mut buf = vec![0u8; out_len];
            Base64::encode(input, &mut buf).map_err(|_| "Base64 encode failed".to_string())?;
            Ok(Value::bytes(buf))
        }
        ValueBuiltin::BinaryBase64DecodeBytes => {
            let res = std::str::from_utf8(input)
                .map_err(|_| "invalid Base64".to_string())
                .and_then(|s| Base64::decode_vec(s).map_err(|_| "invalid Base64".to_string()));
            Ok(success(res.map(Value::bytes)))
        }
        ValueBuiltin::BinaryBase64UrlEncode => base64_encode::<Base64UrlUnpadded>(input),
        ValueBuiltin::HttpEncodeChunked => Ok(success(crate::http::encode_chunked(input).map(Value::bytes))),
        ValueBuiltin::ZlibCompress => Ok(success(zlib::zlib_compress(input).map(Value::bytes))),
        ValueBuiltin::ZlibUncompress => Ok(success(zlib::zlib_uncompress(input).map(Value::bytes))),
        ValueBuiltin::ZlibGzip => Ok(success(zlib::gzip_compress(input).map(Value::bytes))),
        ValueBuiltin::ZlibGunzip => Ok(success(zlib::gunzip_decompress(input).map(Value::bytes))),
        ValueBuiltin::ZlibZip => Ok(success(zlib::deflate_raw(input).map(Value::bytes))),
        ValueBuiltin::ZlibUnzip => Ok(success(zlib::inflate_raw(input).map(Value::bytes))),
        ValueBuiltin::TextDecodeUtf8 => Ok(success(std::str::from_utf8(input)
            .map(|s| Value::Text(s.into())).map_err(|_| "invalid UTF-8 byte sequence".into()))),
        _ => Err("expected unary binary codec".into()),
    }
}

/// Concatenate two borrowed buffers within the codec's binary limit.
pub fn concat_binary(left: &[u8], right: &[u8]) -> Result<Vec<u8>> {
    if left.len() > max_codec_bytes() || right.len() > max_codec_bytes() {
        return Err("binary exceeds codec byte limit".into());
    }
    let size = left.len().checked_add(right.len()).ok_or("concatenated binary overflows")?;
    if size > max_codec_bytes() {
        return Err("concatenated binary exceeds codec byte limit".into());
    }
    let mut result = Vec::with_capacity(size);
    result.extend_from_slice(left);
    result.extend_from_slice(right);
    Ok(result)
}

/// Compare two binary operands without materializing arena-backed inputs.
pub fn binary_match(op: ValueBuiltin, data: &[u8], pattern: &[u8]) -> Result<Value> {
    if data.len() > max_codec_bytes() || pattern.len() > max_codec_bytes() {
        return Err("binary exceeds codec byte limit".into());
    }
    match op {
        ValueBuiltin::BinaryFind => Ok(some(memchr::memmem::find(data, pattern).map(|i| Value::U64(i as u64)))),
        ValueBuiltin::BinaryStartsWith => Ok(Value::Bool(data.starts_with(pattern))),
        ValueBuiltin::BinaryEndsWith => Ok(Value::Bool(data.ends_with(pattern))),
        _ => Err("expected binary comparison".into()),
    }
}

fn binary_matches(subject: &[u8], pattern: &[u8]) -> Result<Value> {
    if subject.len() > max_codec_bytes() || pattern.len() > max_codec_bytes() {
        return Err("binary exceeds codec byte limit".into());
    }
    if pattern.is_empty() {
        return Ok(Value::Vector { elements: Default::default(), capacity: 0 });
    }
    let finder = memchr::memmem::Finder::new(pattern);
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos <= subject.len() {
        let Some(rel) = finder.find(&subject[pos..]) else { break; };
        let abs = pos + rel;
        out.push(Value::Record(vec![Value::U64(abs as u64), Value::U64(pattern.len() as u64)]));
        pos = abs + pattern.len();
    }
    Ok(Value::Vector { capacity: out.len(), elements: out.into() })
}

pub fn binary_split_ranges(subject: &[u8], pattern: &[u8], global: bool) -> Result<Vec<(usize, usize)>> {
    if subject.len() > max_codec_bytes() || pattern.len() > max_codec_bytes() {
        return Err("binary exceeds codec byte limit".into());
    }
    if pattern.is_empty() {
        return Ok(vec![(0, subject.len())]);
    }
    let finder = memchr::memmem::Finder::new(pattern);
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos <= subject.len() {
        let Some(rel) = finder.find(&subject[pos..]) else { break; };
        let abs = pos + rel;
        if out.len() >= crate::sum_layout::max_container_items() {
            return Err("too many binary split fragments".into());
        }
        out.push((pos, abs));
        pos = abs + pattern.len();
        if !global {
            break;
        }
    }
    if out.len() >= crate::sum_layout::max_container_items() {
        return Err("too many binary split fragments".into());
    }
    out.push((pos, subject.len()));
    Ok(out)
}

pub fn text_split_ranges(s: &str, pat: &str, mode: &str) -> Result<Vec<(usize, usize)>> {
    text_ops::split_ranges(s, pat, mode)
}

pub fn text_replace_str(s: &str, pat: &str, repl: &str, mode: &str) -> Result<String> {
    text_ops::replace_str(s, pat, repl, mode)
}

pub fn uri_percent_encode_into(input: &[u8], out: &mut String) -> Result<()> {
    text_ops::percent_encode_into(input, out)
}

pub fn uri_dissect_query_pairs(query: &str) -> Result<Vec<(String, String)>> {
    text_ops::dissect_query_pairs(query)
}

pub fn re_compile_id(pattern: &str) -> Result<u64> {
    re::compile_id(pattern)
}

pub fn re_run_raw(subject: &str, pattern: &str) -> Result<Option<(u64, u64)>> {
    re::run_raw(subject, pattern)
}

pub fn re_find_all_ranges(subject: &str, pattern: &str) -> Result<Vec<(usize, usize)>> {
    re::find_all_ranges(subject, pattern)
}

pub fn re_replace_str(subject: &str, pattern: &str, replacement: &str, global: bool) -> Result<String> {
    re::replace(subject, pattern, replacement, global)
}

pub fn re_split_ranges(subject: &str, pattern: &str) -> Result<Vec<(usize, usize)>> {
    re::split_ranges(subject, pattern)
}

pub fn re_captures_raw_id(subject: &str, cache_id: u64, pattern: &str, offset: u64) -> Result<re::RawCaptures> {
    re::captures_raw_id(subject, cache_id, pattern, offset)
}

pub fn zip_extract_file_bytes(archive: &[u8], name: &str) -> Result<Option<Vec<u8>>> {
    zip::extract_file_bytes(archive, name)
}

fn binary_split(subject: &[u8], pattern: &[u8], global: bool) -> Result<Value> {
    if subject.len() > max_codec_bytes() || pattern.len() > max_codec_bytes() {
        return Err("binary exceeds codec byte limit".into());
    }
    if pattern.is_empty() {
        return Ok(Value::Vector { elements: vec![Value::Bytes(subject.to_vec().into())].into(), capacity: 1 });
    }
    let finder = memchr::memmem::Finder::new(pattern);
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos <= subject.len() {
        let Some(rel) = finder.find(&subject[pos..]) else { break; };
        let abs = pos + rel;
        out.push(Value::Bytes(subject[pos..abs].to_vec().into()));
        pos = abs + pattern.len();
        if !global {
            break;
        }
    }
    out.push(Value::Bytes(subject[pos..].to_vec().into()));
    Ok(Value::Vector { capacity: out.len(), elements: out.into() })
}

fn binary_replace(subject: &[u8], pattern: &[u8], replacement: &[u8], global: bool) -> Result<Vec<u8>> {
    if subject.len() > max_codec_bytes() || pattern.len() > max_codec_bytes() || replacement.len() > max_codec_bytes() {
        return Err("binary exceeds codec byte limit".into());
    }
    if pattern.is_empty() {
        return Ok(subject.to_vec());
    }
    let finder = memchr::memmem::Finder::new(pattern);
    let mut out = Vec::with_capacity(subject.len());
    let mut pos = 0usize;
    while pos <= subject.len() {
        let Some(rel) = finder.find(&subject[pos..]) else { break; };
        let abs = pos + rel;
        let add = (abs - pos) + replacement.len();
        if out.len() + add > max_codec_bytes() {
            return Err("replaced binary exceeds codec byte limit".into());
        }
        out.extend_from_slice(&subject[pos..abs]);
        out.extend_from_slice(replacement);
        pos = abs + pattern.len();
        if !global {
            break;
        }
    }
    if out.len() + (subject.len() - pos) > max_codec_bytes() {
        return Err("replaced binary exceeds codec byte limit".into());
    }
    out.extend_from_slice(&subject[pos..]);
    Ok(out)
}

fn binary_copy(subject: &[u8], count: u64) -> Result<Vec<u8>> {
    if subject.len() > max_codec_bytes() {
        return Err("binary exceeds codec byte limit".into());
    }
    let count = usize::try_from(count).map_err(|_| "copied binary exceeds codec byte limit".to_string())?;
    let total = subject.len().checked_mul(count).ok_or("copied binary overflows")?;
    if total > max_codec_bytes() {
        return Err("copied binary exceeds codec byte limit".into());
    }
    let mut out = Vec::with_capacity(total);
    for _ in 0..count {
        out.extend_from_slice(subject);
    }
    Ok(out)
}

/// Encode the raw bits of a signed or unsigned 64-bit segment.
pub fn pack_word(word: u64, little: bool) -> Result<[u8; 8]> {
 if crate::sum_layout::max_heap_bytes() < 8 { return Err("64-bit segment exceeds binary byte quota".into()); }
 Ok(if little { word.to_le_bytes() } else { word.to_be_bytes() })
}

pub fn read_signed_bytes(b: &[u8], offset: u64, bits: u64, little: bool) -> Option<i64> {
 if !(8..=64).contains(&bits) || !bits.is_multiple_of(8) { return None; }
 let nbytes = (bits / 8) as usize;
 let s = usize::try_from(offset).ok().and_then(|off| b.get(off..)).and_then(|r| r.get(..nbytes))?;
 let mut acc = 0u64;
 if little {
  for (i, &byte) in s.iter().enumerate() { acc |= u64::from(byte) << (i * 8); }
 } else {
  for &byte in s { acc = (acc << 8) | u64::from(byte); }
 }
 let shift = 64 - bits as u32;
 Some(((acc << shift) as i64) >> shift)
}

pub fn decode_utf16_char(b: &[u8], offset: u64, little: bool) -> Option<(u64, u64)> {
 let rest = usize::try_from(offset).ok().and_then(|off| b.get(off..))?;
 let b0 = *rest.first()?;
 let b1 = *rest.get(1)?;
 let u1 = if little { u16::from_le_bytes([b0, b1]) } else { u16::from_be_bytes([b0, b1]) };
 if (0xD800..=0xDBFF).contains(&u1) {
  let b2 = *rest.get(2)?;
  let b3 = *rest.get(3)?;
  let u2 = if little { u16::from_le_bytes([b2, b3]) } else { u16::from_be_bytes([b2, b3]) };
  if !(0xDC00..=0xDFFF).contains(&u2) { return None; }
  let cp = 0x10000u32 + (((u32::from(u1) - 0xD800) << 10) | (u32::from(u2) - 0xDC00));
  Some((u64::from(cp), 4))
 } else if (0xDC00..=0xDFFF).contains(&u1) {
  None
 } else {
  Some((u64::from(u1), 2))
 }
}

pub fn decode_utf32_char(b: &[u8], offset: u64, little: bool) -> Option<(u64, u64)> {
 let s = usize::try_from(offset).ok().and_then(|off| b.get(off..)).and_then(|r| r.get(..4))?;
 let raw = if little { u32::from_le_bytes([s[0], s[1], s[2], s[3]]) } else { u32::from_be_bytes([s[0], s[1], s[2], s[3]]) };
 let ch = char::from_u32(raw)?;
 Some((u64::from(ch as u32), 4))
}

pub fn execute_builtin(builtin:ValueBuiltin,args:&[&Value])->Result<Value>{
 match(builtin,args){
  (ValueBuiltin::UriNormalize,[s]) => Ok(success(text_ops::uri(text(s)?,None))),
  (ValueBuiltin::UriResolve,[s,b]) => Ok(success(text_ops::uri(text(s)?,Some(text(b)?)))),
  (ValueBuiltin::ReCompile,[p]) => Ok(success(re::prepare(text(p)?).map(|_| (**p).clone()))),
  (ValueBuiltin::ReCaptures,[s,p,Value::U64(offset)]) => Ok(success(re::captures(text(s)?,text(p)?,*offset))),
  (ValueBuiltin::HashInit,[a]) => Ok(success(crypto::initial(text(a)?).map(Value::bytes))),
  (ValueBuiltin::HashUpdate,[s,b]) => Ok(success(crypto::resume(bytes(s)?,Some(bytes(b)?)).map(Value::bytes))),
  (ValueBuiltin::HashFinal,[s]) => Ok(success(crypto::resume(bytes(s)?,None).map(Value::bytes))),
  (ValueBuiltin::AtomBytes,[Value::Atom(a)]) => Ok(Value::bytes(a.as_str().as_bytes().to_vec())),
  (ValueBuiltin::ExistingAtom,[data]) => Ok(success(std::str::from_utf8(bytes(data)?).ok()
      .and_then(crate::atom::AtomId::existing).map(Value::Atom).ok_or_else(|| "unknown atom name".into()))),
  (ValueBuiltin::TextSplit,[a,b,Value::Atom(mode)]) => text_ops::split(text(a)?, text(b)?, mode.as_str()),
  (ValueBuiltin::TextReplace,[a,b,c,Value::Atom(mode)]) => text_ops::replace(text(a)?, text(b)?, text(c)?, mode.as_str()),
  (ValueBuiltin::TextLexemes,[a,Value::Vector{elements,..}]) => text_ops::lexemes(text(a)?, elements.as_slice()),
  (ValueBuiltin::TextInteger,[a]) => Ok(success(text_ops::number(text(a)?, false))),
  (ValueBuiltin::TextFloat,[a]) => Ok(success(text_ops::number(text(a)?, true))),
  (ValueBuiltin::UnicodeGraphemes,[a]) => text_ops::unicode(builtin, text(a)?),
  (ValueBuiltin::UnicodeNext,[a]) => text_ops::unicode(builtin, text(a)?),
  (ValueBuiltin::UnicodeLength,[a]) => text_ops::unicode(builtin, text(a)?),
  (ValueBuiltin::UnicodeLower,[a]) => text_ops::unicode(builtin, text(a)?),
  (ValueBuiltin::UnicodeUpper,[a]) => text_ops::unicode(builtin, text(a)?),
  (ValueBuiltin::UnicodeFold,[a]) => text_ops::unicode(builtin, text(a)?),
  (ValueBuiltin::UnicodeNfc,[a]) => text_ops::unicode(builtin, text(a)?),
  (ValueBuiltin::UnicodeNfd,[a]) => text_ops::unicode(builtin, text(a)?),
  (ValueBuiltin::MathSqrt,[Value::Float(FloatValue::F64(bits))]) => text_ops::math(builtin, f64::from_bits(*bits)),
  (ValueBuiltin::MathLog,[Value::Float(FloatValue::F64(bits))]) => text_ops::math(builtin, f64::from_bits(*bits)),
  (ValueBuiltin::MathSin,[Value::Float(FloatValue::F64(bits))]) => text_ops::math(builtin, f64::from_bits(*bits)),
  (ValueBuiltin::CalendarParse,[a,Value::Atom(unit)]) => Ok(success(text_ops::parse_time(text(a)?, unit.as_str()))),
  (ValueBuiltin::CalendarFormat,[Value::I64(n),Value::Atom(unit)]) => Ok(success(text_ops::format_time(*n, unit.as_str()))),
  (ValueBuiltin::TimeConvert,[Value::I64(n),Value::Atom(src),Value::Atom(dst)]) => Ok(success(text_ops::convert_time(*n, src.as_str(), dst.as_str()))),
  (ValueBuiltin::BinaryEncodeInt,[Value::I64(n),Value::U64(base)]) => Ok(success(text_ops::integer_bytes(*n,*base))),
  (ValueBuiltin::BinaryDecodeInt,[a,Value::U64(base)]) => Ok(success(text_ops::parse_integer(bytes(a)?,*base))),
  (ValueBuiltin::BinaryUnsigned,[Value::U64(n),Value::Atom(order)]) => Ok(success(text_ops::unsigned(*n, order.as_str()))),
  (ValueBuiltin::BinaryReadUnsigned,[a,Value::Atom(order)]) => Ok(success(text_ops::read_unsigned(bytes(a)?, order.as_str()))),
  (ValueBuiltin::IolistSize|ValueBuiltin::IolistBytes,[Value::Vector{elements,..}]) => Ok(success(term_wire::iolist(elements, builtin==ValueBuiltin::IolistBytes))),
  (ValueBuiltin::TermEncodeTokens,[Value::Vector{elements,..}])=>Ok(success(term_wire::encode(elements).map(Value::bytes))),
  (ValueBuiltin::TermDecodeTokens,[Value::Bytes(bytes),Value::Vector{elements,..}])=>Ok(success(term_wire::decode(bytes,elements))),
  (ValueBuiltin::TextEncodeUtf8 | ValueBuiltin::BinaryHexDecode | ValueBuiltin::BinaryBase64Decode | ValueBuiltin::BinaryBase64UrlDecode |
   ValueBuiltin::TextTrim | ValueBuiltin::TextLowerAscii | ValueBuiltin::TextUpperAscii |
   ValueBuiltin::UriPercentEncode | ValueBuiltin::UriPercentDecode | ValueBuiltin::JsonParse,[value]) =>
      execute_text_codec(builtin, text(value)?),
  (ValueBuiltin::TextDecodeUtf8 | ValueBuiltin::BinaryHexEncode | ValueBuiltin::BinaryBase64Encode |
   ValueBuiltin::BinaryBase64EncodeBytes | ValueBuiltin::BinaryBase64DecodeBytes |
   ValueBuiltin::BinaryBase64UrlEncode | ValueBuiltin::HttpEncodeChunked |
   ValueBuiltin::ZlibCompress | ValueBuiltin::ZlibUncompress | ValueBuiltin::ZlibGzip |
   ValueBuiltin::ZlibGunzip | ValueBuiltin::ZlibZip | ValueBuiltin::ZlibUnzip,[value]) =>
      execute_binary_codec(builtin, bytes(value)?),
  (ValueBuiltin::ZlibCrc32,[value]) => Ok(Value::U64(u64::from(zlib::crc32(bytes(value)?)))),
  (ValueBuiltin::ZlibAdler32,[value]) => Ok(Value::U64(u64::from(zlib::adler32(bytes(value)?)))),
  (ValueBuiltin::ZipCreate,[Value::Vector{elements,..}]) => Ok(success(zip::create(elements).map(Value::bytes))),
  (ValueBuiltin::ZipExtract,[value]) => Ok(success(zip::extract(bytes(value)?))),
  (ValueBuiltin::ZipListDir,[value]) => Ok(success(zip::list_dir(bytes(value)?))),
  (ValueBuiltin::CryptoHash,[algo,data]) => Ok(success(crypto::hash(text(algo)?, bytes(data)?).map(Value::bytes))),
  (ValueBuiltin::CryptoMac,[algo,key,data]) => Ok(success(crypto::mac(text(algo)?, bytes(key)?, bytes(data)?).map(Value::bytes))),
  (ValueBuiltin::CryptoHashEquals,[a,b]) => Ok(Value::Bool(crypto::hash_equals(bytes(a)?, bytes(b)?)?)),
  (ValueBuiltin::ReRun,[subject,pattern]) => Ok(success(re::run(text(subject)?, text(pattern)?))),
  (ValueBuiltin::ReFindAll,[subject,pattern]) => Ok(success(re::find_all(text(subject)?, text(pattern)?))),
  (ValueBuiltin::ReReplace,[subject,pattern,replacement,Value::Bool(global)]) =>
      Ok(success(re::replace(text(subject)?, text(pattern)?, text(replacement)?, *global).map(Value::Text))),
  (ValueBuiltin::ReSplit,[subject,pattern]) => Ok(success(re::split(text(subject)?, text(pattern)?))),
  (ValueBuiltin::CryptoAeadEncrypt,[cipher,key,iv,plaintext,aad]) =>
      Ok(success(crypto::aead_encrypt(text(cipher)?, bytes(key)?, bytes(iv)?, bytes(plaintext)?, bytes(aad)?))),
  (ValueBuiltin::CryptoAeadDecrypt,[cipher,key,iv,ciphertext,aad,tag]) =>
      Ok(success(crypto::aead_decrypt(text(cipher)?, bytes(key)?, bytes(iv)?, bytes(ciphertext)?, bytes(aad)?, bytes(tag)?).map(Value::bytes))),
  (ValueBuiltin::CryptoPbkdf2,[algo,password,salt,Value::U64(iters),Value::U64(key_len)]) =>
      Ok(success(crypto::pbkdf2_hmac(text(algo)?, bytes(password)?, bytes(salt)?, *iters, *key_len).map(Value::bytes))),
  (ValueBuiltin::BinaryMatches,[subject,pattern]) => binary_matches(bytes(subject)?, bytes(pattern)?),
  (ValueBuiltin::BinarySplit,[subject,pattern,Value::Bool(global)]) => binary_split(bytes(subject)?, bytes(pattern)?, *global),
  (ValueBuiltin::BinaryReplace,[subject,pattern,replacement,Value::Bool(global)]) =>
      Ok(success(binary_replace(bytes(subject)?, bytes(pattern)?, bytes(replacement)?, *global).map(Value::bytes))),
  (ValueBuiltin::BinaryCopy,[subject,Value::U64(count)]) =>
      Ok(success(binary_copy(bytes(subject)?, *count).map(Value::bytes))),
  (ValueBuiltin::BinaryPackI64,[Value::I64(word),Value::Bool(little)]) =>
   Ok(Value::bytes(pack_word(*word as u64,*little)?)),
  (ValueBuiltin::BinaryPackU64,[Value::U64(word),Value::Bool(little)]) =>
   Ok(Value::bytes(pack_word(*word,*little)?)),
  (ValueBuiltin::BinaryUnpackU64,[Value::Bytes(data),Value::Bool(little)]) => {
   let word: [u8;8]=data.as_slice().try_into().map_err(|_|"unpack_u64 requires exactly eight bytes")?;
   Ok(Value::U64(if *little {u64::from_le_bytes(word)} else {u64::from_be_bytes(word)}))
  }
  (ValueBuiltin::BinaryReadI64,[data,Value::U64(offset),Value::U64(bits),Value::Bool(little)]) => {
   let b=bytes(data)?;
   let val=read_signed_bytes(b,*offset,*bits,*little)
    .ok_or_else(|| "binary read_i64 out of bounds or invalid bit width".to_string())?;
   Ok(Value::I64(val))
  }
  (ValueBuiltin::BinaryEncodeFloat,[Value::Float(FloatValue::F64(bits_f64)),Value::U64(bits),Value::Bool(little)]) => {
   let f=f64::from_bits(*bits_f64);
   let out=match *bits {
    32 => {
     let f32v=f as f32;
     if *little { f32v.to_le_bytes().to_vec() } else { f32v.to_be_bytes().to_vec() }
    }
    64 => if *little { f.to_le_bytes().to_vec() } else { f.to_be_bytes().to_vec() },
    _ => return Err("binary encode_float supports 32 or 64 bits".into()),
   };
   Ok(Value::Bytes(out.into()))
  }
  (ValueBuiltin::BinaryReadF64,[data,Value::U64(offset),Value::U64(bits),Value::Bool(little)]) => {
   let b=bytes(data)?;
   let rest=usize::try_from(*offset).ok().and_then(|off| b.get(off..));
   let val=match *bits {
    32 => rest.and_then(|s| s.get(..4)).map(|s| {
     let arr=[s[0],s[1],s[2],s[3]];
     (if *little { f32::from_le_bytes(arr) } else { f32::from_be_bytes(arr) }) as f64
    }),
    64 => rest.and_then(|s| s.get(..8)).map(|s| {
     let arr=[s[0],s[1],s[2],s[3],s[4],s[5],s[6],s[7]];
     if *little { f64::from_le_bytes(arr) } else { f64::from_be_bytes(arr) }
    }),
    _ => None,
   }.ok_or_else(|| "binary read_f64 out of bounds or invalid bit width".to_string())?;
   Ok(Value::Float(FloatValue::F64(val.to_bits())))
  }
  (ValueBuiltin::BinaryEncodeUtf8Char,[Value::U64(cp)]) => {
   let ch=u32::try_from(*cp).ok().and_then(char::from_u32)
    .ok_or_else(|| "invalid Unicode scalar value for utf8 segment".to_string())?;
   let mut buf=[0u8; 4];
   Ok(Value::Bytes(ch.encode_utf8(&mut buf).as_bytes().to_vec().into()))
  }
  (ValueBuiltin::BinaryReadUtf8Char,[data,Value::U64(offset)]) => {
   let b=bytes(data)?;
   let decoded=usize::try_from(*offset).ok().and_then(|off| b.get(off..)).and_then(|rest| {
    let first=*rest.first()?;
    let width=if first < 0x80 { 1 } else if first & 0xE0 == 0xC0 { 2 } else if first & 0xF0 == 0xE0 { 3 } else if first & 0xF8 == 0xF0 { 4 } else { return None };
    let slice=rest.get(..width)?;
    let s=std::str::from_utf8(slice).ok()?;
    let ch=s.chars().next()?;
    if ch.len_utf8() != width { return None; }
    Some(Value::Record(vec![Value::U64(ch as u64), Value::U64(width as u64)]))
   });
   Ok(some(decoded))
  }
  (ValueBuiltin::BinaryEncodeUtf16Char,[Value::U64(cp),Value::Bool(little)]) => {
   let ch=u32::try_from(*cp).ok().and_then(char::from_u32)
    .ok_or_else(|| "invalid Unicode scalar value for utf16 segment".to_string())?;
   let mut units=[0u16; 2];
   let enc=ch.encode_utf16(&mut units);
   let mut out=Vec::with_capacity(enc.len()*2);
   for u in enc.iter().copied() {
    out.extend_from_slice(&if *little { u.to_le_bytes() } else { u.to_be_bytes() });
   }
   Ok(Value::Bytes(out.into()))
  }
  (ValueBuiltin::BinaryReadUtf16Char,[data,Value::U64(offset),Value::Bool(little)]) => {
   let b=bytes(data)?;
   let decoded=decode_utf16_char(b,*offset,*little)
    .map(|(cp,w)| Value::Record(vec![Value::U64(cp), Value::U64(w)]));
   Ok(some(decoded))
  }
  (ValueBuiltin::BinaryEncodeUtf32Char,[Value::U64(cp),Value::Bool(little)]) => {
   let ch=u32::try_from(*cp).ok().and_then(char::from_u32)
    .ok_or_else(|| "invalid Unicode scalar value for utf32 segment".to_string())?;
   let raw=ch as u32;
   let out=if *little { raw.to_le_bytes().to_vec() } else { raw.to_be_bytes().to_vec() };
   Ok(Value::Bytes(out.into()))
  }
  (ValueBuiltin::BinaryReadUtf32Char,[data,Value::U64(offset),Value::Bool(little)]) => {
   let b=bytes(data)?;
   let decoded=decode_utf32_char(b,*offset,*little)
    .map(|(cp,w)| Value::Record(vec![Value::U64(cp), Value::U64(w)]));
   Ok(some(decoded))
  }
  (ValueBuiltin::BinaryConcat,[left,right])=>
   Ok(success(Ok(Value::Bytes(concat_binary(bytes(left)?,bytes(right)?)?.into())))),
  (ValueBuiltin::BinaryConcatParts,[Value::Vector{elements,..}])=>{
   let mut size=0usize;
   for part in elements{
    size=size.checked_add(bytes(part)?.len()).ok_or("concatenated binary overflows")?;
    if size>max_codec_bytes(){return Err("concatenated binary exceeds codec byte limit".into());}
   }
   let mut out=Vec::with_capacity(size);
   for part in elements{out.extend_from_slice(bytes(part)?);}
   Ok(success(Ok(Value::Bytes(out.into()))))},
  (ValueBuiltin::JsonStringify,[value])=>Ok(Value::Text(raw_json(value)?.to_owned())),
  (ValueBuiltin::AtomToString,[Value::Atom(atom)])=>Ok(Value::Text(atom.as_str().to_owned())),
  (ValueBuiltin::StringToAtom,[value])=>{
   let s=text(value)?;
   Ok(success(Value::atom(s).map_err(|e|format!("{e:?}"))))
  }
  (ValueBuiltin::StringToExistingAtom,[value])=>{
   let s=text(value)?;
   Ok(success(crate::atom::AtomId::existing(s).map(Value::Atom).ok_or_else(||format!("atom `{s}` does not exist"))))
  }
  (ValueBuiltin::AtomCount,[])=>Ok(Value::U64(crate::atom::atom_count() as u64)),
  (ValueBuiltin::Schedulers,[])=>Ok(Value::U64(crate::atom::scheduler_count() as u64)),
  (ValueBuiltin::BinaryFind | ValueBuiltin::BinaryStartsWith | ValueBuiltin::BinaryEndsWith,[data,pattern]) =>
   binary_match(builtin,bytes(data)?,bytes(pattern)?),
  (ValueBuiltin::JsonFloat,[Value::Float(FloatValue::F64(bits))]) => {
   let number=serde_json::Number::from_f64(f64::from_bits(*bits)).ok_or_else(||"JSON needs a finite number".to_string());
   Ok(success(number.and_then(|n|json(Json::Number(n)))))
  }
  (ValueBuiltin::JsonAsF64,[value]) => Ok(some(document(value)?.as_f64().filter(|x|x.is_finite())
   .map(|x|Value::Float(FloatValue::F64(x.to_bits()))))),
  (ValueBuiltin::JsonKeys,[value]) => {
   let raw=raw_json(value)?;
   Ok(some(json_keys_raw(raw).map(|keys|{
    let cap=keys.len();
    Value::Vector{capacity:cap,elements:keys.into_iter().map(Value::Text).collect()}
   })))
  }
  (ValueBuiltin::JsonNull,[])=>json(Json::Null),
  (ValueBuiltin::JsonBoolean,[Value::Bool(value)])=>json(Json::Bool(*value)),
  (ValueBuiltin::JsonInteger,[Value::I64(value)])=>json(Json::Number((*value).into())),
  (ValueBuiltin::JsonUnsigned,[Value::U64(value)])=>json(Json::Number((*value).into())),
  (ValueBuiltin::JsonString,[value])=>json(Json::String(text(value)?.into())),
  (ValueBuiltin::JsonArray,[Value::Vector{elements,..}])=>{if elements.len()>max_codec_nodes(){return Err("JSON node limit".into());}json(Json::Array(elements.iter().map(document).collect::<Result<_>>()?))},
  (ValueBuiltin::JsonObject,[Value::Map(entries)])=>{let mut out=serde_json::Map::new();for(key,value)in entries{let key=text(key)?;if out.insert(key.into(),document(value)?).is_some(){return Err("duplicate JSON object key".into());}}json(Json::Object(out))},
  (ValueBuiltin::JsonGet,[value,key])=>{let raw=raw_json(value)?;let k=text(key)?;Ok(some(json_get_raw(raw,k).map(|s|Value::Record(vec![Value::Text(s.to_owned())]))))},
  (ValueBuiltin::JsonAt,[value,Value::U64(index)])=>{let raw=raw_json(value)?;let found=usize::try_from(*index).ok().and_then(|idx|json_at_raw(raw,idx));Ok(some(found.map(|s|Value::Record(vec![Value::Text(s.to_owned())]))))},
  (ValueBuiltin::JsonAsString,[value])=>Ok(some(json_as_str_raw(raw_json(value)?).map(|s|Value::Text(s.into_owned())))),
  (ValueBuiltin::JsonAsI64,[value])=>Ok(some(json_as_i64_raw(raw_json(value)?).map(Value::I64))),
  (ValueBuiltin::JsonAsU64,[value])=>Ok(some(json_as_u64_raw(raw_json(value)?).map(Value::U64))),
  (ValueBuiltin::JsonAsBool,[value])=>Ok(some(json_as_bool_raw(raw_json(value)?).map(Value::Bool))),
  (ValueBuiltin::JsonIsNull,[value])=>Ok(Value::Bool(json_is_null_raw(raw_json(value)?))),
  (ValueBuiltin::JsonLen,[value])=>{let raw=raw_json(value)?;Ok(some(json_len_raw(raw).map(Value::U64)))},
  (ValueBuiltin::ConfigParse,[value])=>Ok(success(parse_config(text(value)?).and_then(json))),
  (ValueBuiltin::ConfigMerge,[base,overlay])=>{let base=document(base)?;let overlay=document(overlay)?;Ok(success(merge_config(&base,&overlay,0).and_then(json)))},
  (ValueBuiltin::ConfigGet,[value,path])=>{let value=document(value)?;let found=config_get(&value,text(path)?).cloned();Ok(some(found.map(json).transpose()?))},
  (ValueBuiltin::ConfigString,[value,path,default])=>{let value=document(value)?;let fallback=text(default)?.to_owned();let found=config_get(&value,text(path)?);Ok(Value::Text(match found{Some(Json::String(text))=>text.clone(),Some(Json::Number(number))=>number.to_string(),Some(Json::Bool(flag))=>flag.to_string(),_=>fallback}))},
  (ValueBuiltin::ConfigInteger,[value,path,Value::I64(fallback)])=>{let value=document(value)?;let path=text(path)?;
   let result=match config_get(&value,path){None=>Ok(*fallback),Some(found)=>config_integer(found).ok_or_else(||format!("configuration '{path}' is not a valid i64"))};
   Ok(success(result.map(Value::I64)))},
  (ValueBuiltin::ConfigBoolean,[value,path,Value::Bool(fallback)])=>{let value=document(value)?;let path=text(path)?;
   let result=match config_get(&value,path){None=>Ok(*fallback),Some(found)=>config_boolean(found).ok_or_else(||format!("configuration '{path}' is not a valid bool"))};
   Ok(success(result.map(Value::Bool)))},
  (ValueBuiltin::ConfigRequired,[value,path])=>{let value=document(value)?;let path=text(path)?;
   let result=match config_get(&value,path){
    Some(Json::String(text))=>Ok(Value::Text(text.clone())),
    Some(_)=>Err(format!("configuration '{path}' is not a string")),
    None=>Err(format!("missing required configuration '{path}'")),
   };
   Ok(success(result))},
  (ValueBuiltin::ConfigKeys,[value])=>{
   let Json::Object(entries)=document(value)? else{return Err("configuration keys need an object".into());};
   Ok(success(Ok(Value::Vector{elements:entries.keys().map(|key|Value::Text(key.clone())).collect(),capacity:entries.len()})))},
  (ValueBuiltin::ConfigSet,[value,path,replacement])=>{
   let Json::Object(mut entries)=document(value)? else{return Err("configuration set needs an object".into());};
   let path=text(path)?;
   if !config_name(path){return Err(format!("invalid configuration key '{path}'"));}
   entries.insert(path.into(),Json::String(text(replacement)?.into()));
   Ok(success(json(Json::Object(entries))))},
  (ValueBuiltin::HttpMaxHeaderBytes,[])=>Ok(Value::U64(crate::http::max_http_header_bytes() as u64)),
  (ValueBuiltin::HttpParseHead,[value])=>Ok(success(crate::http::parse_head(bytes(value)?).and_then(json))),
  (ValueBuiltin::HttpParseHeadLimited,[value,Value::U64(limit)])=>Ok(success(crate::http::parse_head_limited(bytes(value)?,usize::try_from(*limit).unwrap_or(usize::MAX)).and_then(json))),
  (ValueBuiltin::HttpParseRequest,[value])=>Ok(success(crate::http::parse_request(bytes(value)?).and_then(json))),
  (ValueBuiltin::HttpParseResponseHead,[value])=>Ok(success(crate::http::parse_response_head(bytes(value)?).and_then(json))),
  (ValueBuiltin::HttpParseResponseHeadLimited,[value,Value::U64(limit)])=>Ok(success(crate::http::parse_response_head_limited(bytes(value)?,usize::try_from(*limit).unwrap_or(usize::MAX)).and_then(json))),
  (ValueBuiltin::HttpParseResponse,[value])=>Ok(success(crate::http::parse_response(bytes(value)?).and_then(json))),
  (ValueBuiltin::HttpBuildResponse,[Value::U64(status),headers,body])=>{
   let raw=crate::http::build_response(*status,&document(headers)?,bytes(body)?);
   Ok(success(raw.map(Value::bytes)))},
  (ValueBuiltin::HttpBuildRequest,[method,target,host,headers,body])=>{
   let raw=crate::http::build_request(text(method)?,text(target)?,text(host)?,&document(headers)?,bytes(body)?);
   Ok(success(raw.map(Value::bytes)))},
  (ValueBuiltin::HttpHeader,[value,name])=>{let value=document(value)?;Ok(some(crate::http::header(&value,text(name)?).map(Value::Text)))},
  (ValueBuiltin::HttpChunkSize,[value])=>Ok(success(crate::http::chunk_size(bytes(value)?).map(Value::U64))),
  (ValueBuiltin::HttpDecodeChunked,[value,Value::U64(max)])=>Ok(success(crate::http::decode_chunked(bytes(value)?,*max).map(Value::bytes))),
  (ValueBuiltin::TextByteAt,[s,Value::U64(idx)])=>{
   let raw=text(s)?.as_bytes();
   let b=usize::try_from(*idx).ok().and_then(|i|raw.get(i).copied()).ok_or_else(||"string:byte_at index out of bounds".to_string())?;
   Ok(Value::U64(u64::from(b)))
  }
  (ValueBuiltin::TextJoin,[Value::Vector{elements,..},sep])=>{
   let sep_s=text(sep)?;
   if elements.is_empty(){return Ok(Value::Text(String::new()));}
   let mut total=0usize;
   for (i,el) in elements.iter().enumerate(){
    if i>0{total=total.checked_add(sep_s.len()).ok_or("joined string overflows")?;}
    total=total.checked_add(text(el)?.len()).ok_or("joined string overflows")?;
   }
   let max_str=crate::sum_layout::max_heap_bytes().max(max_codec_bytes());
   if total>max_str{return Err("joined string exceeds limit".into());}
   let mut out=String::with_capacity(total);
   for (i,el) in elements.iter().enumerate(){
    if i>0{out.push_str(sep_s);}
    out.push_str(text(el)?);
   }
   Ok(Value::Text(out))
  }
  (ValueBuiltin::UriComposeQuery,[Value::Vector{elements,..}])=>{
   if elements.is_empty(){return Ok(Value::Text(String::new()));}
   let mut out=String::with_capacity(elements.len()*16);
   for (i,el) in elements.iter().enumerate(){
    if i>0{
     if out.len()+1>max_codec_bytes(){return Err("URI query exceeds codec byte limit".into());}
     out.push('&');
    }
    let Value::Record(fields)=el else{return Err("compose_query expects {String, String} tuples".into());};
    let [k,v]=fields.as_slice() else{return Err("compose_query expects {String, String} tuples".into());};
    text_ops::percent_encode_into(text(k)?.as_bytes(),&mut out)?;
    if out.len()+1>max_codec_bytes(){return Err("URI query exceeds codec byte limit".into());}
    out.push('=');
    text_ops::percent_encode_into(text(v)?.as_bytes(),&mut out)?;
   }
   Ok(Value::Text(out))
  }
  (ValueBuiltin::UriDissectQuery,[q])=>{
   let res=text_ops::dissect_query_pairs(text(q)?).map(|pairs|{
    let cap=pairs.len();
    let elems=pairs.into_iter().map(|(k,v)|Value::Record(vec![Value::Text(k),Value::Text(v)])).collect::<Vec<_>>();
    Value::Vector{capacity:cap,elements:elems.into()}
   });
   Ok(success(res))
  }
  (ValueBuiltin::ReCompileId,[p])=>Ok(success(re::compile_id(text(p)?).map(Value::U64))),
  (ValueBuiltin::ReCapturesId,[s,Value::U64(cid),p,Value::U64(off)])=>Ok(success(re::captures_with_id(text(s)?,*cid,text(p)?,*off))),
  (ValueBuiltin::ZipExtractFile,[arch,name])=>Ok(success(zip::extract_file_bytes(bytes(arch)?,text(name)?).map(|opt|some(opt.map(Value::bytes))))),
  (ValueBuiltin::BinaryCompilePatternId,[Value::Vector{elements,..}])=>{
   let mut slices:Vec<&[u8]>=Vec::with_capacity(elements.len());
   for e in elements.iter(){slices.push(bytes(e)?);}
   Ok(success(bin_pattern::compile_id(&slices).map(Value::U64)))
  }
  (ValueBuiltin::BinaryMatchCp,[subj,Value::U64(cid),Value::Vector{elements,..},Value::U64(spos),Value::U64(slen)])=>{
   let sb=bytes(subj)?;
   if sb.len()>max_codec_bytes(){return Err("binary exceeds codec byte limit".into());}
   let (Ok(p),Ok(l))=(usize::try_from(*spos),usize::try_from(*slen)) else {return Ok(Value::None);};
   if p>sb.len()||l>sb.len()-p{return Ok(Value::None);}
   let slice=&sb[p..p+l];
   let found=if let Some(hit)=bin_pattern::try_with_cached_id(*cid,|cp|cp.find_first(slice)){
    hit
   }else{
    let mut pats:Vec<&[u8]>=Vec::with_capacity(elements.len());
    for e in elements.iter(){pats.push(bytes(e)?);}
    bin_pattern::with_compiled_or_fallback(*cid,&pats,|cp|Ok(cp.find_first(slice)))?
   };
   Ok(some(found.map(|(rel,mlen)|Value::Record(vec![Value::U64((p+rel) as u64),Value::U64(mlen as u64)]))))
  }
  (ValueBuiltin::BinaryMatchesCp,[subj,Value::U64(cid),Value::Vector{elements,..},Value::U64(spos),Value::U64(slen)])=>{
   let sb=bytes(subj)?;
   if sb.len()>max_codec_bytes(){return Err("binary exceeds codec byte limit".into());}
   let (Ok(p),Ok(l))=(usize::try_from(*spos),usize::try_from(*slen)) else {
    return Ok(Value::Vector{elements:Default::default(),capacity:0});
   };
   if p>sb.len()||l>sb.len()-p{
    return Ok(Value::Vector{elements:Default::default(),capacity:0});
   }
   let max_items=crate::sum_layout::max_container_items();
   let hits=if let Some(res)=bin_pattern::try_with_cached_id(*cid,|cp|cp.find_all_in_scope(sb,p,l,max_items)){
    res?
   }else{
    let mut pats:Vec<&[u8]>=Vec::with_capacity(elements.len());
    for e in elements.iter(){pats.push(bytes(e)?);}
    bin_pattern::with_compiled_or_fallback(*cid,&pats,|cp|cp.find_all_in_scope(sb,p,l,max_items))?
   };
   let cap=hits.len();
   let elems:Vec<Value>=hits.into_iter().map(|(a,m)|Value::Record(vec![Value::U64(a),Value::U64(m)])).collect();
   Ok(Value::Vector{capacity:cap,elements:elems.into()})
  }
  (ValueBuiltin::BinarySplitCp,[subj,Value::U64(cid),Value::Vector{elements,..},Value::Bool(global)])=>{
   let sb=bytes(subj)?;
   if sb.len()>max_codec_bytes(){return Err("binary exceeds codec byte limit".into());}
   let max_items=crate::sum_layout::max_container_items();
   let ranges=if let Some(res)=bin_pattern::try_with_cached_id(*cid,|cp|cp.split_ranges(sb,*global,max_items)){
    res?
   }else{
    let mut pats:Vec<&[u8]>=Vec::with_capacity(elements.len());
    for e in elements.iter(){pats.push(bytes(e)?);}
    bin_pattern::with_compiled_or_fallback(*cid,&pats,|cp|cp.split_ranges(sb,*global,max_items))?
   };
   let cap=ranges.len();
   let elems:Vec<Value>=ranges.into_iter().map(|(s,e)|Value::bytes(sb[s..e].to_vec())).collect();
   Ok(Value::Vector{capacity:cap,elements:elems.into()})
  }
  (ValueBuiltin::BinaryReplaceCp,[subj,Value::U64(cid),Value::Vector{elements,..},repl,Value::Bool(global)])=>{
   let sb=bytes(subj)?;
   let rb=bytes(repl)?;
   let max_b=max_codec_bytes();
   if sb.len()>max_b||rb.len()>max_b{return Err("binary exceeds codec byte limit".into());}
   let res=if let Some(r)=bin_pattern::try_with_cached_id(*cid,|cp|cp.replace_bytes(sb,rb,*global,max_b)){
    r
   }else{
    let mut pats:Vec<&[u8]>=Vec::with_capacity(elements.len());
    for e in elements.iter(){pats.push(bytes(e)?);}
    bin_pattern::with_compiled_or_fallback(*cid,&pats,|cp|cp.replace_bytes(sb,rb,*global,max_b))
   };
   Ok(success(res.map(Value::bytes)))
  }
  (ValueBuiltin::BinaryFindFrom,[subj,pat,Value::U64(start)])=>{
   let sb=bytes(subj)?;
   let pb=bytes(pat)?;
   let max_b=max_codec_bytes();
   if sb.len()>max_b||pb.len()>max_b{return Err("binary exceeds codec byte limit".into());}
   let found=usize::try_from(*start).ok().and_then(|st|bin_fast::find_from(sb,pb,st));
   Ok(some(found.map(Value::U64)))
  }
  (ValueBuiltin::BinaryXorMask4,[subj,Value::U64(mask32)])=>{
   let sb=bytes(subj)?;
   Ok(success(bin_fast::xor_mask4(sb,*mask32,max_codec_bytes()).map(Value::bytes)))
  }
  (ValueBuiltin::BinaryHpackHuffmanEncode,[raw])=>{
   let rb=bytes(raw)?;
   Ok(success(bin_fast::hpack_huffman_encode(rb,max_codec_bytes()).map(Value::bytes)))
  }
  (ValueBuiltin::BinaryHpackHuffmanDecode,[wire])=>{
   let wb=bytes(wire)?;
   Ok(success(bin_fast::hpack_huffman_decode(wb,max_codec_bytes()).map(Value::bytes)))
  }
  _=>Err("unknown value intrinsic or incompatible arguments".into()),
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn extended_codecs_preserve_formats_and_limits() {
  use ValueBuiltin::*;
  for (encode, decode, wire) in [
   (BinaryBase64Encode, BinaryBase64Decode, "+/8="),
   (BinaryBase64UrlEncode, BinaryBase64UrlDecode, "-_8"),
  ] {
   for (data, expected) in [(&[251,255][..], wire), (&[], "")] {
    assert_eq!(execute_binary_codec(encode,data).unwrap(), Value::Text(expected.into()));
    assert_eq!(execute_text_codec(decode,expected).unwrap(), success(Ok(Value::Bytes(data.into()))));
   }
   assert!(execute_binary_codec(encode,&vec![0; MAX_BYTES * 3 / 4 + 1]).is_ok());
  }
  for (op,bad) in [(BinaryBase64Decode,"aA"),(BinaryBase64Decode,"aA==\n"),(BinaryBase64UrlDecode,"aA==")] {
   assert!(matches!(execute_text_codec(op,bad),Ok(Value::Err(_))));
  }
  assert_eq!(binary_match(BinaryFind,b"ababa",b"ba").unwrap(),some(Some(Value::U64(1))));
  assert_eq!(binary_match(BinaryFind,b"",b"").unwrap(),some(Some(Value::U64(0))));
  assert_eq!(binary_match(BinaryFind,b"ab",b"ba").unwrap(),Value::None);
  assert_eq!(execute_text_codec(TextTrim,"　x　").unwrap(),Value::Text("x".into()));
  assert_eq!(execute_text_codec(TextUpperAscii,"aß").unwrap(),Value::Text("Aß".into()));
  for x in [f64::INFINITY,f64::NAN] {
   assert!(matches!(execute_builtin(JsonFloat,&[&Value::Float(FloatValue::F64(x.to_bits()))]),Ok(Value::Err(_))));
  }
  let keys=execute_builtin(JsonKeys,&[&json(serde_json::json!({"z":1,"a":0})).unwrap()]).unwrap();
  assert_eq!(keys,some(Some(Value::Vector{elements:vec![Value::Text("a".into()),Value::Text("z".into())].into(),capacity:2})));
  assert_eq!(json_keys_raw("{}"), Some(vec![]));
  assert_eq!(json_keys_raw("[1,2]"), None);
  assert_eq!(json_keys_raw("42"), None);
  assert_eq!(
   json_keys_raw(r#"{"b": [1, {"x": 2}], "a\n1": "hi", "a": true}"#),
   Some(vec!["a".into(), "a
1".into(), "b".into()])
  );
  assert_eq!(json_len_raw("{}"), Some(0));
  assert_eq!(json_len_raw("[]"), Some(0));
  assert_eq!(json_len_raw(r#"{"a":[1,2],"b":{"c":3}}"#), Some(2));
  assert_eq!(json_len_raw(r#"[1, "x,y", {"k": [1,2]}]"#), Some(3));
  assert_eq!(json_len_raw("true"), None);
  for body in [vec![],vec![255,0],vec![1;65536]] {
   let wire=crate::http::encode_chunked(&body).unwrap();
   assert_eq!(crate::http::decode_chunked(&wire,65536).unwrap(),body);
  }
  assert!(crate::http::encode_chunked(&vec![0;65537]).is_ok());
 }
 #[test]
 fn dispatch_table_tracks_native_numbers(){
  for (index,name) in celc_parser::value_builtins::NAMES.iter().enumerate(){
   assert_eq!(ValueBuiltin::from_name(name).unwrap() as usize,index);
  }
  assert_eq!(ValueBuiltin::JsonIsNull as u32,20);
  assert_eq!(ValueBuiltin::HttpHeader as u32,38);
  assert_eq!(ValueBuiltin::BinaryConcatParts as u32,39);
 }
 #[test]
 fn service_codec_json_rejects_ambiguity_and_preserves_exact_numbers(){
  let number="123456789012345678901234567890.01234567890123456789";let parsed=parse(&format!("{{\"number\":{number},\"unicode\":\"\\uD83D\\uDE00\"}}")).unwrap();assert!(encode(&parsed).unwrap().contains(number));assert_eq!(parsed["unicode"].as_str(),Some("😀"));
  for text in ["{\"a\":1,\"\\u0061\":2}","[1,]","01","NaN","{}{}","\"\\uD800\"","[true false]"]{assert!(parse(text).is_err(),"{text}");}
  let marker="{\"$serde_json::private::Number\":\"1\"}";assert!(parse(marker).unwrap().is_object());assert_eq!(encode(&parse(marker).unwrap()).unwrap(),marker);
  let over=max_codec_depth()+2;assert!(parse(&format!("{}0{}","[".repeat(over),"]".repeat(over))).is_err());assert!(parse(&format!("{}0{}","[".repeat(34),"]".repeat(34))).is_ok());
 }
 #[test]
 fn service_config_parses_flat_sections_and_reads_types(){
  let text="# service\n[server]\nhost = 0.0.0.0\nport: 8080\nname = \"api \\\"v1\\\"\"\nmotd='a=b'\nempty =\n[db]\nurl: postgres://x\n";
  let parsed=parse_config(text).unwrap();
  assert_eq!(parsed,serde_json::json!({
   "server.host":"0.0.0.0","server.port":"8080","server.name":"api \"v1\"","server.motd":"a=b","server.empty":"","db.url":"postgres://x"
  }));
  assert_eq!(config_get(&parsed,"server.port").and_then(config_integer),Some(8080));
  assert_eq!(config_get(&parsed,"server.name").and_then(Json::as_str),Some("api \"v1\""));
  assert_eq!(config_get(&parsed,"db.url").and_then(Json::as_str),Some("postgres://x"));
  // Nested traversal still works for hand-built objects, whole key wins first.
  let nested=serde_json::json!({"server":{"port":"9"},"server.port":"8"});
  assert_eq!(config_get(&nested,"server.port").and_then(Json::as_str),Some("8"));
  assert_eq!(config_get(&serde_json::json!({"a":{"b":"c"}}),"a.b").and_then(Json::as_str),Some("c"));
  assert_eq!(config_get(&parsed,"server.missing"),None);
  assert_eq!(parse_config("a=1\na=2").unwrap_err(),"duplicate configuration key 'a'");
  assert_eq!(parse_config("no separator").unwrap_err(),"configuration line 1: expected key=value");
  assert!(parse_config("[broken\na=1").is_err());
 }
 #[test]
 fn service_config_merges_and_reads_bounded_types(){
  let base=parse_config("a=1\nb=2\n").unwrap();let overlay=parse_config("b=3\nc=4\n").unwrap();
  let merged=merge_config(&base,&overlay,0).unwrap();
  assert_eq!(merged,serde_json::json!({"a":"1","b":"3","c":"4"}));
  assert_eq!(config_get(&merged,"b").and_then(config_integer),Some(3));
  for (text,want) in [("yes",true),("FALSE",false),("on",true),("0",false),("off",false)]{
   assert_eq!(config_boolean(&Json::String(text.into())),Some(want),"{text}");
  }
  assert_eq!(config_boolean(&Json::String("maybe".into())),None);
  assert_eq!(config_integer(&Json::String("99999999999999999999".into())),None);
  assert_eq!(execute("std::config::integer",&[&json(merged.clone()).unwrap(),&Value::Text("b".into()),&Value::I64(0)]).unwrap(),Value::Ok(Box::new(Value::I64(3))));
  assert!(matches!(execute("std::config::boolean",&[&json(merged.clone()).unwrap(),&Value::Text("c".into()),&Value::Bool(false)]).unwrap(),Value::Err(_)));
  assert_eq!(execute("std::config::boolean",&[&json(merged.clone()).unwrap(),&Value::Text("a".into()),&Value::Bool(false)]).unwrap(),Value::Ok(Box::new(Value::Bool(true))));
  assert_eq!(execute("std::config::string",&[&json(merged.clone()).unwrap(),&Value::Text("zz".into()),&Value::Text("fallback".into())]).unwrap(),Value::Text("fallback".into()));
  assert!(matches!(execute("std::config::required",&[&json(merged.clone()).unwrap(),&Value::Text("zz".into())]).unwrap(),Value::Err(_)));
  assert_eq!(execute("std::config::keys",&[&json(merged.clone()).unwrap()]).unwrap(),Value::Ok(Box::new(Value::Vector{elements:vec![Value::Text("a".into()),Value::Text("b".into()),Value::Text("c".into())].into(),capacity:3})));
  let updated=execute("std::config::set",&[&json(merged.clone()).unwrap(),&Value::Text("d".into()),&Value::Text("5".into())]).unwrap();
  let Value::Ok(updated)=updated else{panic!("set must succeed")};assert_eq!(config_get(&document(&updated).unwrap(),"d").and_then(Json::as_str),Some("5"));
 }
 #[test]
 fn service_codec_utf8_hex_and_composed_values_are_owned_and_strict(){
  let original=Value::Text("你\0😀".into());let encoded=execute("std::text::encode_utf8",&[&original]).unwrap();assert_eq!(execute("std::text::decode_utf8",&[&encoded]).unwrap(),Value::Ok(Box::new(original.clone())));
  assert!(matches!(execute("std::text::decode_utf8",&[&Value::Bytes(vec![255].into())]).unwrap(),Value::Err(_)));
  let hex=execute("std::binary::hex_encode",&[&encoded]).unwrap();assert_eq!(execute("std::binary::hex_decode",&[&hex]).unwrap(),Value::Ok(Box::new(encoded)));
  for text in ["0","gg","你好"]{assert!(matches!(execute("std::binary::hex_decode",&[&Value::Text(text.into())]).unwrap(),Value::Err(_)));}
  let value=execute("std::json::string",&[&original]).unwrap();let array=execute("std::json::array",&[&Value::Vector{elements:vec![value].into(),capacity:1}]).unwrap();assert_eq!(parse(&json_text(&array).unwrap()).unwrap(),serde_json::json!(["你\0😀"]));
 }
 #[test]
 fn hex_decode_accepts_only_digit_pairs_and_preserves_errors_and_limits(){
  let decode=|s:&str|execute_text_codec(ValueBuiltin::BinaryHexDecode,s);
  let invalid=|message:&str|Ok(Value::Err(Box::new(Value::Text(message.into()))));
  for s in ["+a","00+a","a+","-1"," 0","0 ","0x","é","fféa0"] {
   assert_eq!(decode(s),invalid("invalid hex"),"{s:?}");
  }
  assert_eq!(decode("a"),invalid("hex needs an even byte count"));
  assert_eq!(decode(""),Ok(Value::Ok(Box::new(Value::Bytes(vec![].into())))));
  let expected:Vec<u8>=(0..=255).collect();
  let mixed:String=expected.iter().map(|b|format!("{:x}{:X}",b>>4,b&15)).collect();
  assert_eq!(decode(&mixed),Ok(Value::Ok(Box::new(Value::Bytes(expected.into())))));
  let limit="aB".repeat(MAX_BYTES/2);
  assert_eq!(decode(&limit),Ok(Value::Ok(Box::new(Value::Bytes(vec![0xab;MAX_BYTES/2].into())))));
  assert_eq!(decode(&(limit+"00")),Ok(Value::Ok(Box::new(Value::Bytes(vec![0xab;MAX_BYTES/2].into_iter().chain([0u8]).collect::<Vec<_>>().into())))));
 }
 #[test]
 fn hex_encode_matches_lowercase_format_for_every_byte_and_keeps_size_limits(){
  let encode=|value:&Value|execute_builtin(ValueBuiltin::BinaryHexEncode,&[value]);
  assert_eq!(encode(&Value::Bytes(vec![].into())),Ok(Value::Text(String::new())));
  let pattern:Vec<u8>=(0..=255).collect();
  let expected:String=pattern.iter().map(|byte|format!("{byte:02x}")).collect();
  assert_eq!(encode(&Value::Bytes(pattern.clone().into())),Ok(Value::Text(expected.clone())));
  let repetitions=MAX_BYTES/2/pattern.len();
  let mut limit=pattern.repeat(repetitions);
  assert_eq!(encode(&Value::Bytes(limit.clone().into())),Ok(Value::Text(expected.repeat(repetitions))));
  limit.push(0);
  assert!(encode(&Value::Bytes(limit.into())).is_ok());
  assert!(encode(&Value::Bytes(vec![0;MAX_BYTES+1].into())).is_ok());
 }
 #[test]
 fn binary_concat_is_bounded_and_returns_an_owned_value(){
  let left=Value::Bytes(b"ab".to_vec().into());let right=Value::Bytes(vec![0,255].into());
  assert_eq!(execute("std::binary::concat",&[&left,&right]).unwrap(),Value::Ok(Box::new(Value::Bytes(vec![b'a',b'b',0,255].into()))));
  assert_eq!(execute("std::binary::concat",&[&Value::Bytes(vec![].into()),&left]).unwrap(),Value::Ok(Box::new(Value::Bytes(b"ab".to_vec().into()))));
  let big=Value::Bytes(vec![0;MAX_BYTES].into());
  assert!(execute("std::binary::concat",&[&big,&Value::Bytes(vec![1].into())]).is_ok());
 }
 #[test]
 fn binary_concat_parts_preserves_order_and_enforces_the_total_limit(){
  let concat=|elements:Vec<Value>| {
   let parts=Value::Vector{capacity:elements.len(),elements:elements.into()};
   execute_builtin(ValueBuiltin::BinaryConcatParts,&[&parts])
  };
  assert_eq!(concat(vec![]),Ok(Value::Ok(Box::new(Value::Bytes(vec![].into())))));
  let start=vec![0;MAX_BYTES-2];
  let end=vec![0xff,0x42];
  let mut expected=start.clone();
  expected.extend_from_slice(&end);
  assert_eq!(concat(vec![Value::Bytes(start.clone().into()),Value::Bytes(vec![].into()),Value::Bytes(end.clone().into())]),
   Ok(Value::Ok(Box::new(Value::Bytes(expected.into())))));
  assert!(concat(vec![Value::Bytes(start.into()),Value::Bytes(end.into()),Value::Bytes(vec![1].into())]).is_ok());
 }
 #[test]
 fn zlib_zip_crypto_re_builtins_roundtrip_and_enforce_bounds() {
  // CRC32 & Adler32 standard vectors
  assert_eq!(
   execute_builtin(ValueBuiltin::ZlibCrc32, &[&Value::Bytes(b"123456789".to_vec().into())]).unwrap(),
   Value::U64(0xCBF4_3926)
  );
  assert_eq!(
   execute_builtin(ValueBuiltin::ZlibAdler32, &[&Value::Bytes(b"Wikipedia".to_vec().into())]).unwrap(),
   Value::U64(0x11E6_0398)
  );

  // zlib / gzip / raw deflate roundtrip on repetitive & empty payloads
  let sample = b"hello erlang stdlib! ".repeat(64);
  for (comp, decomp) in [
   (ValueBuiltin::ZlibCompress, ValueBuiltin::ZlibUncompress),
   (ValueBuiltin::ZlibGzip, ValueBuiltin::ZlibGunzip),
   (ValueBuiltin::ZlibZip, ValueBuiltin::ZlibUnzip),
  ] {
   for data in [&sample[..], &[][..], b"x"] {
    let Value::Ok(compressed) = execute_binary_codec(comp, data).unwrap() else { panic!("compress failed"); };
    let Value::Bytes(ref cbytes) = *compressed else { panic!("expected bytes"); };
    if data.len() > 100 {
     assert!(cbytes.len() < data.len(), "expected compression ratio < 1");
    }
    assert_eq!(
     execute_binary_codec(decomp, cbytes).unwrap(),
     Value::Ok(Box::new(Value::Bytes(data.to_vec().into())))
    );
   }
  }

  // ZIP create / list_dir / extract + path traversal rejection
  let entries = Value::Vector {
   capacity: 2,
   elements: vec![
    Value::Record(vec![Value::Text("a.txt".into()), Value::Bytes(b"alpha".repeat(30).into())]),
    Value::Record(vec![Value::Text("dir/b.bin".into()), Value::Bytes(vec![1, 2, 3, 4].into())]),
   ].into(),
  };
  let Value::Ok(archive) = execute_builtin(ValueBuiltin::ZipCreate, &[&entries]).unwrap() else {
   panic!("zip create failed");
  };
  assert_eq!(execute_builtin(ValueBuiltin::ZipExtract, &[&archive]).unwrap(), Value::Ok(Box::new(entries)));
  let Value::Ok(listing) = execute_builtin(ValueBuiltin::ZipListDir, &[&archive]).unwrap() else {
   panic!("zip list_dir failed");
  };
  let Value::Vector { elements, .. } = *listing else { panic!("expected vec"); };
  assert_eq!(elements.len(), 2);

  let bad_entries = Value::Vector {
   capacity: 1,
   elements: vec![Value::Record(vec![Value::Text("../evil".into()), Value::Bytes(b"x".to_vec().into())])].into(),
  };
  assert!(matches!(execute_builtin(ValueBuiltin::ZipCreate, &[&bad_entries]).unwrap(), Value::Err(_)));

  // Crypto SHA-256 ("abc") & HMAC-SHA256 & constant-time equals
  let Value::Ok(digest) = execute_builtin(
   ValueBuiltin::CryptoHash,
   &[&Value::Text("sha256".into()), &Value::Bytes(b"abc".to_vec().into())],
  ).unwrap() else { panic!("sha256 failed"); };
  assert_eq!(
   execute_builtin(ValueBuiltin::BinaryHexEncode, &[&digest]).unwrap(),
   Value::Text("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into())
  );
  let Value::Ok(mac) = execute_builtin(
   ValueBuiltin::CryptoMac,
   &[&Value::Text("sha256".into()), &Value::Bytes(b"key".to_vec().into()), &Value::Bytes(b"The quick brown fox jumps over the lazy dog".to_vec().into())],
  ).unwrap() else { panic!("hmac failed"); };
  assert_eq!(
   execute_builtin(ValueBuiltin::BinaryHexEncode, &[&mac]).unwrap(),
   Value::Text("f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8".into())
  );
  assert_eq!(
   execute_builtin(ValueBuiltin::CryptoHashEquals, &[&mac, &mac]).unwrap(),
   Value::Bool(true)
  );

  // Regex run / find_all / replace / split + linear-time ReDoS safety
  assert_eq!(
   execute_builtin(ValueBuiltin::ReRun, &[&Value::Text("abc123def".into()), &Value::Text(r"\d+".into())]).unwrap(),
   Value::Ok(Box::new(Value::Some(Box::new(Value::Record(vec![Value::U64(3), Value::U64(3)])))))
  );
  assert_eq!(
   execute_builtin(ValueBuiltin::ReReplace, &[
    &Value::Text("a1b22c333".into()),
    &Value::Text(r"\d+".into()),
    &Value::Text("#".into()),
    &Value::Bool(true),
   ]).unwrap(),
   Value::Ok(Box::new(Value::Text("a#b#c#".into())))
  );
  // Pathological ReDoS pattern finishes instantly in Thompson NFA
  assert_eq!(
   execute_builtin(ValueBuiltin::ReRun, &[
    &Value::Text("a".repeat(200)),
    &Value::Text("(a+)+b".into()),
   ]).unwrap(),
   Value::Ok(Box::new(Value::None))
  );

  // AEAD (AES-256-GCM, AES-128-GCM, ChaCha20-Poly1305) + tamper rejection + PBKDF2
  let iv = Value::Bytes(vec![7u8; 12].into());
  let pt = Value::Bytes(b"secret erlang payload".to_vec().into());
  let aad = Value::Bytes(b"header".to_vec().into());
  for (cipher, key_len) in [("aes_128_gcm", 16), ("aes_256_gcm", 32), ("chacha20_poly1305", 32)] {
   let key = Value::Bytes(vec![0x42u8; key_len].into());
   let Value::Ok(sealed) = execute_builtin(
    ValueBuiltin::CryptoAeadEncrypt,
    &[&Value::Text(cipher.into()), &key, &iv, &pt, &aad],
   ).unwrap() else { panic!("aead encrypt failed for {cipher}"); };
   let Value::Record(mut parts) = *sealed else { panic!("expected tuple"); };
   let tag = parts.pop().unwrap();
   let ct = parts.pop().unwrap();
   assert_eq!(
    execute_builtin(
     ValueBuiltin::CryptoAeadDecrypt,
     &[&Value::Text(cipher.into()), &key, &iv, &ct, &aad, &tag],
    ).unwrap(),
    Value::Ok(Box::new(pt.clone()))
   );
   // Tampered AAD must fail authentication
   assert!(matches!(
    execute_builtin(
     ValueBuiltin::CryptoAeadDecrypt,
     &[&Value::Text(cipher.into()), &key, &iv, &ct, &Value::Bytes(b"bad".to_vec().into()), &tag],
    ).unwrap(),
    Value::Err(_)
   ));
  }
  let Value::Ok(dk) = execute_builtin(
   ValueBuiltin::CryptoPbkdf2,
   &[&Value::Text("sha256".into()), &Value::Bytes(b"password".to_vec().into()), &Value::Bytes(b"salt".to_vec().into()), &Value::U64(1), &Value::U64(32)],
  ).unwrap() else { panic!("pbkdf2 failed"); };
  assert_eq!(
   execute_builtin(ValueBuiltin::BinaryHexEncode, &[&dk]).unwrap(),
   Value::Text("120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b".into())
  );

  // Binary high-frequency search/split/replace/copy
  assert_eq!(
   execute_builtin(ValueBuiltin::BinaryMatches, &[&Value::Bytes(b"ababa".to_vec().into()), &Value::Bytes(b"ab".to_vec().into())]).unwrap(),
   Value::Vector {
    capacity: 2,
    elements: vec![
     Value::Record(vec![Value::U64(0), Value::U64(2)]),
     Value::Record(vec![Value::U64(2), Value::U64(2)]),
    ].into(),
   }
  );
  assert_eq!(
   execute_builtin(ValueBuiltin::BinaryReplace, &[
    &Value::Bytes(b"a-b-c".to_vec().into()),
    &Value::Bytes(b"-".to_vec().into()),
    &Value::Bytes(b"::".to_vec().into()),
    &Value::Bool(true),
   ]).unwrap(),
   Value::Ok(Box::new(Value::Bytes(b"a::b::c".to_vec().into())))
  );
  assert!(matches!(
   execute_builtin(ValueBuiltin::BinaryCopy, &[&Value::Bytes(vec![1; 1024].into()), &Value::U64(1000)]).unwrap(),
   Value::Ok(_)
  ));
  assert!(matches!(
   execute_builtin(ValueBuiltin::BinaryCopy, &[&Value::Bytes(vec![1; 1024].into()), &Value::U64((max_codec_bytes() as u64 / 1024) + 1)]).unwrap(),
   Value::Err(_)
  ));
  // #3: BinaryReadI64 / BinaryReadF64 must never overflow or panic on u64::MAX offset
  assert!(execute_builtin(
   ValueBuiltin::BinaryReadI64,
   &[&Value::Bytes(vec![1, 2, 3, 4, 5, 6, 7, 8].into()), &Value::U64(u64::MAX), &Value::U64(64), &Value::Bool(false)]
  ).is_err());
  assert!(execute_builtin(
   ValueBuiltin::BinaryReadF64,
   &[&Value::Bytes(vec![1, 2, 3, 4, 5, 6, 7, 8].into()), &Value::U64(u64::MAX), &Value::U64(64), &Value::Bool(false)]
  ).is_err());
 }
}

#[cfg(test)]
mod boundary_tests;
