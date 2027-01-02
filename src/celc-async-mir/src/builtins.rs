//! Compiler-owned async standard-library signatures. Implementations belong
//! to a selected VM effect driver, never to these placeholder bodies.
use celc_parser::{Program,Item,Function,Parameter,Type,Statement,Expr};
use crate::{Error,Result};
pub use celc_parser::runtime_primitives::*;
pub const UDP_SEND:&str="std::udp::send";
pub const UDP_RECV:&str="std::udp::recv";
pub const WS_SEND:&str="std::ws::send";
pub const WS_RECV:&str="std::ws::recv";
pub const HTTP2_REQUEST:&str="std::http2::request";
pub const HTTP2_REQUEST_TIMEOUT:&str="std::http2::request_timeout";
pub const HTTP2_ACCEPT_REQUEST:&str="std::http2::accept_request";
pub const HTTP2_ACCEPT_REQUEST_TIMEOUT:&str="std::http2::accept_request_timeout";
pub const HTTP2_READ_REQUEST:&str="std::http2::read_request";
pub const HTTP2_READ_REQUEST_TIMEOUT:&str="std::http2::read_request_timeout";
pub const HTTP2_RESPOND:&str="std::http2::respond";
pub const HTTP2_RESPOND_TIMEOUT:&str="std::http2::respond_timeout";
pub const HTTP3_REQUEST:&str="std::http3::request";
pub const HTTP3_REQUEST_TIMEOUT:&str="std::http3::request_timeout";
pub const HTTP3_ACCEPT_REQUEST:&str="std::http3::accept_request";
pub const HTTP3_ACCEPT_REQUEST_TIMEOUT:&str="std::http3::accept_request_timeout";
pub const HTTP3_READ_REQUEST:&str="std::http3::read_request";
pub const HTTP3_READ_REQUEST_TIMEOUT:&str="std::http3::read_request_timeout";
pub const HTTP3_RESPOND:&str="std::http3::respond";
pub const HTTP3_RESPOND_TIMEOUT:&str="std::http3::respond_timeout";
fn ty(name:&str)->Type{
 signature_type(name,"Term")
}
fn signature_type(name:&str,term_name:&str)->Type{
 if let Some(inner)=name.strip_prefix("Vec<").and_then(|s|s.strip_suffix('>')){return Type{name:"Vec".into(),arguments:vec![signature_type(inner,term_name)]};}
 if let Some(inner)=name.strip_prefix("Option<").and_then(|s|s.strip_suffix('>')){return Type{name:"Option".into(),arguments:vec![signature_type(inner,term_name)]};}
 // These concrete group signatures contain nested tuples inside vectors.
 if name.starts_with('{') && name.contains("String,u64,u64") {
  return celc_parser::parse_type(name).expect("valid process group reply type");
 }
 if name=="{u64,u64,String}"{return Type{name:celc_parser::TUPLE_TYPE.into(),arguments:vec![ty("u64"),ty("u64"),ty("String")]};}
 if name=="{u64,u64}"{return Type{name:celc_parser::TUPLE_TYPE.into(),arguments:vec![ty("u64"),ty("u64")]};}
 if name=="{String,u64,Binary}"{return Type{name:celc_parser::TUPLE_TYPE.into(),arguments:vec![ty("String"),ty("u64"),ty("Binary")]};}
 if name=="{String,u64}"{return Type{name:celc_parser::TUPLE_TYPE.into(),arguments:vec![ty("String"),ty("u64")]};}
 if name=="{String,Binary}"{return Type{name:celc_parser::TUPLE_TYPE.into(),arguments:vec![ty("String"),ty("Binary")]};}
 if name=="{String,String,Binary}"{return Type{name:celc_parser::TUPLE_TYPE.into(),arguments:vec![ty("String"),ty("String"),ty("Binary")]};}
 if name=="{String,String,String,Vec<String>,u64}"{return Type{name:celc_parser::TUPLE_TYPE.into(),arguments:vec![ty("String"),ty("String"),ty("String"),ty("Vec<String>"),ty("u64")]};}
 if name=="{u64, Binary}"{return Type{name:celc_parser::TUPLE_TYPE.into(),arguments:vec![ty("u64"),ty("Binary")]};}
 if name=="{Binary, Binary}"{return Type{name:celc_parser::TUPLE_TYPE.into(),arguments:vec![ty("Binary"),ty("Binary")]};}
 if name=="{u64, Vec<{Binary, Binary}>}"{return Type{name:celc_parser::TUPLE_TYPE.into(),arguments:vec![ty("u64"),ty("Vec<{Binary, Binary}>")]};}
 if name=="{u64, Term}"{return Type{name:celc_parser::TUPLE_TYPE.into(),arguments:vec![signature_type("u64",term_name),signature_type("Term",term_name)]};}
 if name=="{Vec<Term>, Option<u64>}"{return Type{name:celc_parser::TUPLE_TYPE.into(),arguments:vec![signature_type("Vec<Term>",term_name),signature_type("Option<u64>",term_name)]};}
 if name=="{Binary,f64}"{return Type{name:celc_parser::TUPLE_TYPE.into(),arguments:vec![ty("Binary"),ty("f64")]};}
 if name=="{u64,u64,u64,u64}"{return Type{name:celc_parser::TUPLE_TYPE.into(),arguments:vec![ty("u64"),ty("u64"),ty("u64"),ty("u64")]};}
 Type{name:if name=="Term"{term_name}else{name}.into(),arguments:Vec::new()}
}
fn builtin_signature(name:&str,parameters:&[(&str,&str)],result:Option<&str>,term_name:&str)->Function{
 let ty=|name:&str|signature_type(name,term_name);
 Function{name:name.into(),type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],is_async:true,public:false,message_id:None,
  params:parameters.iter().map(|(name,kind)|Parameter{name:(*name).into(),ty:ty(kind)}).collect(),
  output:result.map(|kind|Type{name:"Result".into(),arguments:vec![ty(kind),ty("String")]}),
  // These bodies only satisfy shared semantic validation. The selected
  // builtin may never be lowered as an entry or a synchronous helper.
  body:result.map(|_|vec![Statement::Return(Some(Expr::Call{callee:Box::new(Expr::Variable("Err".into())),
   arguments:vec![Expr::String("compiler-owned I/O requires an effect driver".into())]}))]).unwrap_or_default(),
 }
}
/// Semantic-only signatures. Keep the original program for executable
/// lowering so no placeholder body becomes an executable builtin entry.
pub const STD_TERM_MANGLED:&str="__cel_type_3_std_4_term_4_Term";
fn is_canonical_term_enum(decl:&celc_parser::EnumDecl)->bool{
 decl.variants.len()==21
  && decl.variants.first().is_some_and(|v|v.name=="Nil"&&v.payload.is_none())
  && decl.variants.last().is_some_and(|v|v.name=="Char")
}
fn canonical_term_enum(name:&str)->celc_parser::TypeDecl{
 use celc_parser::{EnumDecl,EnumVariant};
 let heap_term=ty("Binary");
 let vec_heap=Type{name:"Vec".into(),arguments:vec![heap_term.clone()]};
 let map_heap=Type{name:"Map".into(),arguments:vec![ty("atom"),heap_term]};
 let v=|vname:&str,payload:Option<Type>|EnumVariant{name:vname.into(),payload};
 celc_parser::TypeDecl::Enum(EnumDecl{
  name:name.into(),type_params:Vec::new(),type_bounds:Vec::new(),where_clause:Vec::new(),public:true,
  variants:vec![
   v("Nil",None),v("Bool",Some(ty("bool"))),v("Int",Some(ty("i64"))),v("UInt",Some(ty("u64"))),
   v("Float",Some(ty("f64"))),v("Atom",Some(ty("atom"))),v("Str",Some(ty("String"))),v("Bin",Some(ty("Binary"))),
   v("List",Some(vec_heap.clone())),v("Tuple",Some(vec_heap)),v("Map",Some(map_heap)),
   v("I8",Some(ty("i8"))),v("U8",Some(ty("u8"))),v("I16",Some(ty("i16"))),v("U16",Some(ty("u16"))),
   v("I32",Some(ty("i32"))),v("U32",Some(ty("u32"))),v("I128",Some(ty("i128"))),v("U128",Some(ty("u128"))),
   v("F32",Some(ty("f32"))),v("Char",Some(ty("char"))),
  ],
 })
}
fn resolve_term_type(program:&mut Program)->String{
 if program.types.iter().any(|t|matches!(t,celc_parser::TypeDecl::Enum(e) if e.name==STD_TERM_MANGLED)){
  return STD_TERM_MANGLED.into();
 }
 if let Some(celc_parser::TypeDecl::Enum(e))=program.types.iter().find(|t|matches!(t,celc_parser::TypeDecl::Enum(e) if e.name=="Term")){
  if is_canonical_term_enum(e){
   return "Term".into();
  }
  let name="__cel_builtin_Term";
  if !program.types.iter().any(|t|matches!(t,celc_parser::TypeDecl::Enum(e) if e.name==name)){
   program.types.push(canonical_term_enum(name));
  }
  return name.into();
 }
 program.types.push(canonical_term_enum("Term"));
 "Term".into()
}
fn collect_expr_names<'a>(expr:&'a Expr,out:&mut std::collections::HashSet<&'a str>){
 match expr{
  Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)|Expr::Float(_)|Expr::Boolean(_)|Expr::String(_)|Expr::Atom(_)|Expr::Char(_)=>{}
  Expr::Variable(name)=>{out.insert(name.as_str());}
  Expr::Case{scrutinee,arms}=>{collect_expr_names(scrutinee,out);for arm in arms{for st in &arm.body{collect_stmt_names(st,out);}}}
  Expr::Try(t)=>{
   for st in &t.body{collect_stmt_names(st,out);}
   if let Some((_,of_e))=&t.of_matcher{collect_expr_names(of_e,out);}
   if let Some((_,_,catch_e))=&t.catch_matcher{collect_expr_names(catch_e,out);}
   for st in &t.after_body{collect_stmt_names(st,out);}
  }
  Expr::Typed{expression,..}|Expr::Unary{operand:expression,..}|Expr::Field{base:expression,..}|Expr::Group(expression)=>{collect_expr_names(expression,out);}
  Expr::Binary{left,right,..}|Expr::Index{base:left,index:right}=>{collect_expr_names(left,out);collect_expr_names(right,out);}
  Expr::Call{callee,arguments}=>{collect_expr_names(callee,out);for a in arguments{collect_expr_names(a,out);}}
  Expr::Record{fields,..}=>{for (_,e) in fields{collect_expr_names(e,out);}}
  Expr::Array(items)|Expr::BinaryLiteral(items)=>{for e in items{collect_expr_names(e,out);}}
  Expr::MapLiteral(entries)=>{for (k,v) in entries{collect_expr_names(k,out);collect_expr_names(v,out);}}
  Expr::Comprehension{output,qualifiers}=>{
   match output{
    celc_parser::ComprehensionOutput::List(e)=>{collect_expr_names(e,out);}
    celc_parser::ComprehensionOutput::Map{key,value}=>{collect_expr_names(key,out);collect_expr_names(value,out);}
    celc_parser::ComprehensionOutput::Binary(items)=>{for e in items{collect_expr_names(e,out);}}
   }
   for q in qualifiers{
    match q{
     celc_parser::Qualifier::Generate{iterable,..}|celc_parser::Qualifier::MapGenerate{iterable,..}|celc_parser::Qualifier::BinaryGenerate{iterable,..}|celc_parser::Qualifier::Filter(iterable)=>{collect_expr_names(iterable,out);}
    }
   }
  }
  Expr::Slice{base,start,end}=>{
   collect_expr_names(base,out);
   if let Some(s)=start{collect_expr_names(s,out);}
   if let Some(e)=end{collect_expr_names(e,out);}
  }
 }
}
fn collect_stmt_names<'a>(stmt:&'a Statement,out:&mut std::collections::HashSet<&'a str>){
 match stmt{
  Statement::Let{value,..}|Statement::Expr(value)=>{collect_expr_names(value,out);}
  Statement::Return(v)=>{if let Some(e)=v{collect_expr_names(e,out);}}
  Statement::Block(stmts)=>{for s in stmts{collect_stmt_names(s,out);}}
  Statement::If{condition,then_body,else_body}=>{collect_expr_names(condition,out);for s in then_body{collect_stmt_names(s,out);}for s in else_body{collect_stmt_names(s,out);}}
  Statement::While{condition,body}|Statement::For{iterable:condition,body,..}=>{collect_expr_names(condition,out);for s in body{collect_stmt_names(s,out);}}
  Statement::Match{scrutinee,arms}=>{collect_expr_names(scrutinee,out);for arm in arms{for s in &arm.body{collect_stmt_names(s,out);}}}
  Statement::Break|Statement::Continue=>{}
 }
}
fn referenced_builtins(program:&Program)->std::collections::HashSet<String>{
 let mut names=std::collections::HashSet::new();
 for item in &program.items{
  match item{
   Item::Function(f)=>{for s in &f.body{collect_stmt_names(s,&mut names);}}
   Item::Actor(a)=>{
    for field in &a.state{collect_expr_names(&field.initial,&mut names);}
    for h in &a.handlers{for s in &h.body{collect_stmt_names(s,&mut names);}}
   }
  }
 }
 let mut needed=std::collections::HashSet::new();
 for name in names{
  if is_builtin(name){
   needed.insert(name.to_string());
   if let Some(base)=timeout_base(name){
    needed.insert(base.to_string());
   }
  }
 }
 needed
}
pub fn inject(program:&Program)->Result<Program>{
 if program.items.iter().any(|item|matches!(item,Item::Function(function) if is_builtin(&function.name))){
  return Err(Error("compiler-owned async standard-library function cannot be redefined".into()));
 }
 let filter=!program.items.is_empty();
 let needed=if filter{referenced_builtins(program)}else{std::collections::HashSet::new()};
 let mut program=program.clone();
 let term_ty=resolve_term_type(&mut program);
 if filter&&needed.is_empty(){return Ok(program);}
 let want=|name:&str|!filter||needed.contains(name);
 let signature=|name:&str,parameters:&[(&str,&str)],result:Option<&str>|builtin_signature(name,parameters,result,&term_ty);
 for &(name,parameters,result) in CODE_OPERATIONS{
  if !want(name){continue;}
  let mut function=signature(name,parameters,Some(result));
  function.is_async=name!=CODE_APPLY;
  program.items.push(Item::Function(function));
 }
 for function in [
  signature(OBSERVER_LISTEN,&[("port","u64")],Some("String")),
  signature(OBSERVER_STOP,&[],Some("bool")),
  signature(SLEEP_MS,&[("milliseconds","u64")],None),
  signature(FS_APPEND,&[("path","String"),("bytes","Binary")],Some("u64")),
  signature(FS_APPEND_TEXT,&[("path","String"),("text","String")],Some("u64")),
  signature(FS_SIZE,&[("path","String")],Some("u64")),
  signature(WRITE_STDERR,&[("text","String")],Some("bool")),
  signature(INPUT_LINE,&[],Some("Option<String>")),
  signature(INPUT_CHARS,&[("count","u64")],Some("Option<String>")),
  signature(OS_GETENV,&[("key","String")],Some("Option<String>")),
  signature(FILE_OPEN,&[("path","String"),("mode","atom")],Some("u64")),
  signature(FILE_READ,&[("handle","u64"),("bytes","u64")],Some("Option<Binary>")),
  signature(FILE_READ_LINE,&[("handle","u64")],Some("Option<Binary>")),
  signature(FILE_WRITE,&[("handle","u64"),("bytes","Binary")],Some("u64")),
  signature(FILE_POSITION,&[("handle","u64"),("offset","u64")],Some("u64")),
  signature(FILE_SYNC,&[("handle","u64")],Some("bool")),
  signature(FILE_CLOSE,&[("handle","u64")],Some("bool")),
  signature(FS_LIST_DIR,&[("path","String")],Some("Vec<String>")),
  signature(FS_READ_FILE_INFO,&[("path","String")],Some("{String,u64}")),
  signature(FS_MAKE_DIR,&[("path","String")],Some("bool")),
  signature(FS_DEL_DIR,&[("path","String")],Some("bool")),
  signature(FS_DELETE,&[("path","String")],Some("bool")),
  signature(FS_RENAME,&[("path","String"),("destination","String")],Some("bool")),
  signature(FS_ENSURE_DIR,&[("path","String")],Some("bool")),
  signature(FS_IS_REGULAR,&[("path","String")],Some("bool")),
  signature(STORE_OPEN,&[("path","String"),("mode","atom"),("keypos","u64")],Some("u64")),
  signature(STORE_GET,&[("id","u64"),("key","Binary")],Some("Option<Binary>")),
  signature(STORE_PUT,&[("id","u64"),("key","Binary"),("value","Binary")],Some("bool")),
  signature(STORE_REMOVE,&[("id","u64"),("key","Binary")],Some("bool")),
  signature(STORE_APPEND,&[("id","u64"),("data","Binary")],Some("u64")),
  signature(STORE_READ,&[("id","u64"),("index","u64")],Some("Option<Binary>")),
  signature(STORE_SYNC,&[("id","u64")],Some("bool")),
  signature(STORE_CLOSE,&[("id","u64")],Some("bool")),
  signature(FS_ABSNAME,&[("path","String")],Some("String")),
  signature(FS_WILDCARD,&[("pattern","String")],Some("Vec<String>")),
  signature(FS_IS_DIR,&[("path","String")],Some("bool")),
  signature(STRONG_RAND_BYTES,&[("count","u64")],Some("Binary")),
  signature(FS_READ_RANGE,&[("path","String"),("offset","u64"),("max_bytes","u64")],Some("Binary")),
  signature(TCP_ACTIVE,&[("socket","u64"),("mode","u64"),("count","u64"),("packet","u64"),("max_bytes","u64")],Some("bool")),
  signature(TCP_NODELAY,&[("socket","u64")],Some("bool")),
  signature(TCP_SET_NODELAY,&[("socket","u64"),("enabled","bool")],Some("bool")),
  signature(TCP_RAW_SHUTDOWN,&[("socket","u64"),("max_bytes","u64")],Some("Binary")),
  signature(FS_READ,&[("path","String"),("max_bytes","u64")],Some("Binary")),
  signature(FS_READ_TEXT,&[("path","String"),("max_bytes","u64")],Some("String")),
  signature(FS_WRITE,&[("path","String"),("bytes","Binary")],Some("u64")),
  signature(FS_WRITE_TEXT,&[("path","String"),("text","String")],Some("u64")),
  signature(TCP_EXCHANGE,&[("address","String"),("request","Binary"),("max_bytes","u64")],Some("Binary")),
  signature(TCP_LISTEN,&[("address","String")],Some("u64")),
  signature(TLS_LISTEN,&[("address","String"),("certificate","String"),("key","String")],Some("u64")),
  signature(TLS_CONNECT,&[("address","String"),("server_name","String")],Some("u64")),
  signature(TLS_CONNECT_CA,&[("address","String"),("server_name","String"),("ca","String")],Some("u64")),
  signature(TCP_CONNECT,&[("address","String")],Some("u64")),
  signature(TCP_ACCEPT,&[("listener","u64")],Some("u64")),
  signature(TCP_ACCEPT_SHUTDOWN,&[("listener","u64")],Some("u64")),
  signature(TCP_FRAME_SHUTDOWN,&[("socket","u64"),("max_bytes","u64")],Some("Option<Binary>")),
  signature(TCP_FRAME2_SHUTDOWN,&[("socket","u64"),("max_bytes","u64")],Some("Option<Binary>")),
  signature(TCP_LINE_SHUTDOWN,&[("socket","u64"),("max_bytes","u64")],Some("Option<Binary>")),
  signature(TCP_READ,&[("socket","u64"),("max_bytes","u64")],Some("Binary")),
  signature(TCP_READ_EXACT,&[("socket","u64"),("bytes","u64")],Some("Binary")),
  signature(TCP_EXACT_SHUTDOWN,&[("socket","u64"),("bytes","u64")],Some("Binary")),
  signature(TCP_WRITE,&[("socket","u64"),("bytes","Binary")],Some("u64")),
  signature(TCP_WRITE_VECTORED,&[("socket","u64"),("chunks","Vec<Binary>")],Some("u64")),
  signature(TCP_CLOSE,&[("socket","u64")],Some("bool")),
  signature(TCP_LOCAL_ADDR,&[("socket","u64")],Some("String")),
  signature(TCP_PEER_ADDR,&[("socket","u64")],Some("String")),
  signature(TCP_READ_FRAME,&[("socket","u64"),("max_bytes","u64")],Some("Option<Binary>")),
  signature(TCP_WRITE_FRAME,&[("socket","u64"),("bytes","Binary")],Some("u64")),
  signature(TCP_READ_FRAMES,&[("socket","u64"),("max_bytes","u64"),("max_messages","u64")],Some("Option<Vec<Binary>>")),
  signature(TCP_WRITE_FRAMES,&[("socket","u64"),("messages","Vec<Binary>")],Some("u64")),
  signature(TCP_READ_FRAME2,&[("socket","u64"),("max_bytes","u64")],Some("Option<Binary>")),
  signature(TCP_WRITE_FRAME2,&[("socket","u64"),("bytes","Binary")],Some("u64")),
  signature(TCP_READ_LINE,&[("socket","u64"),("max_bytes","u64")],Some("Option<Binary>")),
  signature(TCP_WRITE_LINE,&[("socket","u64"),("bytes","Binary")],Some("u64")),
  signature(TCP_READ_UNTIL,&[("socket","u64"),("delimiter","Binary"),("max_bytes","u64")],Some("Option<Binary>")),
  signature(TCP_UNTIL_SHUTDOWN,&[("socket","u64"),("delimiter","Binary"),("max_bytes","u64")],Some("Option<Binary>")),
  signature(DNS_RESOLVE,&[("host","String"),("port","u64")],Some("Vec<String>")),
 ]{if want(&function.name){program.items.push(Item::Function(function));}}
 for (name,result) in [(UNIX_MS,Some(ty("i64"))),(MONOTONIC_NS,Some(ty("u64"))),(MONOTONIC_US,Some(ty("u64"))),(MONOTONIC_MS,Some(ty("u64"))),(PROCESS_ARGS,Some(ty("Vec<String>"))),(WAIT_SHUTDOWN,None),
  (SHUTDOWN_REQUESTED,Some(ty("bool"))),(REQUEST_SHUTDOWN,Some(ty("bool")))]{
  if !want(name){continue;}
  let mut function=signature(name,&[],None);function.output=result;
  function.body=match name{
   UNIX_MS=>vec![Statement::Return(Some(Expr::Integer(0)))],
   MONOTONIC_MS|MONOTONIC_US|MONOTONIC_NS=>vec![Statement::Return(Some(Expr::UnsignedInteger(0)))],
   PROCESS_ARGS=>vec![Statement::Return(Some(Expr::Call{callee:Box::new(Expr::Variable("vec_new".into())),arguments:Vec::new()}))],
   SHUTDOWN_REQUESTED|REQUEST_SHUTDOWN=>vec![Statement::Return(Some(Expr::Boolean(false)))],_=>Vec::new(),
  };
  program.items.push(Item::Function(function));
 }
 for (module,ops) in [("http2",HTTP_OPS),("http3",HTTP_OPS),("ws",WS_OPS),("udp",UDP_OPS),("port",PORT_OPS),("fs_watch",FS_WATCH_OPS)].into_iter().chain(CONCURRENT.iter().copied()) {
  for (op,args,result) in ops {
   let name=format!("std::{module}::{op}");
   if !want(&name){continue;}
   program.items.push(Item::Function(signature(&name,args,Some(result))));
  }
 }
 let timed=program.items.iter().filter_map(|item|match item{
  Item::Function(function)if plain_io(&function.name)=>{
   let mut tname=function.name.clone();tname.push_str("_timeout");
   if !want(&tname){return None;}
   let mut function=function.clone();function.name=tname;
   function.params.push(Parameter{name:"timeout_ms".into(),ty:ty("u64")});Some(Item::Function(function))
  },_=>None,
 }).collect::<Vec<_>>();program.items.extend(timed);
 Ok(program)
}

#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn shutdown_aware_delimiter_reads_are_registered(){
  assert!(observes_shutdown(TCP_EXACT_SHUTDOWN));
  assert!(observes_shutdown("std::net::tcp_read_exact_or_shutdown_timeout"));
  assert!(is_socket(TCP_EXACT_SHUTDOWN));
  assert!(timeout_base("std::net::tcp_read_exact_or_shutdown_timeout").is_some());
  assert!(observes_shutdown(TCP_UNTIL_SHUTDOWN));
  assert!(observes_shutdown("std::net::tcp_read_until_or_shutdown_timeout"));
  assert!(!observes_shutdown(TCP_READ_UNTIL));
  assert!(is_io(TCP_UNTIL_SHUTDOWN));
  assert!(is_socket(TCP_UNTIL_SHUTDOWN));
  assert!(is_socket("std::net::tcp_read_until_or_shutdown_timeout"));
  assert!(timeout_base("std::net::tcp_read_until_timeout").is_some());
  assert!(!is_io("std::config::parse"));
 }
}
