//! UTF-8 tokenization with byte spans for the .cer language.
use std::ops::Range;

pub const MAX_ATOM_BYTES: usize = 255;
/// Reject oversized inputs before allocating their token buffers.
pub const MAX_SOURCE_BYTES:usize=128*1024*1024;
pub const MAX_SOURCE_TOKENS:usize=64_000_000;
const MAX_LEX_ERRORS:usize=64;

/// Canonical lexer-reserved keywords recognized as `Kind::Keyword`.
/// Single source of truth shared by `cel lsp` and editor TextMate grammar generation.
pub const LEXER_KEYWORDS: &[&str] = &[
    "begin", "end", "case", "of", "when", "if", "else", "select", "const",
    "andalso", "orelse", "not", "band", "bnot", "bor", "bxor", "bsl", "bsr",
];

/// Contextual keywords recognized by the parser/language grammar (used by LSP & editors).
pub const CONTEXTUAL_KEYWORDS: &[&str] = &[
    "module", "import", "export", "export_all", "struct", "enum", "actor",
    "trait", "impl", "fn", "async", "on", "while", "for", "in", "break",
    "continue", "return", "defer", "try", "catch", "after", "maybe", "move", "by", "where", "codec",
    "spawn", "send", "await", "receive", "fn_ref", "true", "false",
    "Ok", "Err", "Some", "None",
];

#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Kind {
    Ident(String),
    Keyword(&'static str),
    Integer(i64),
    /// Positive literal larger than i64::MAX, still representable by u64.
    UnsignedInteger(u64),
    WideInteger(u128),
    TypedInteger { value: u128, suffix: &'static str },
    Float(String),
    String(String),
    Atom(String),
    Char(char),
    Symbol(&'static str),
    Eof,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Token { pub kind:Kind, pub span:Range<usize> }
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct LexError { pub span:Range<usize>, pub message:String }

pub const INTEGER_SUFFIXES: &[&str] = &[
    "i128", "u128", "i16", "i32", "i64", "u16", "u32", "u64", "i8", "u8",
];

pub fn static_integer_suffix(s: &str) -> Option<&'static str> {
    INTEGER_SUFFIXES.iter().copied().find(|&suf| suf == s)
}

fn integer_suffix_max_magnitude(suffix: &str) -> u128 {
    match suffix {
        "u8" => u8::MAX as u128,
        "u16" => u16::MAX as u128,
        "u32" => u32::MAX as u128,
        "u64" => u64::MAX as u128,
        "u128" => u128::MAX,
        "i8" => 1u128 << 7,
        "i16" => 1u128 << 15,
        "i32" => 1u128 << 31,
        "i64" => 1u128 << 63,
        "i128" => 1u128 << 127,
        _ => unreachable!(),
    }
}

/// Return the canonical `'static` keyword slice for binary macro deserialization.
pub fn static_keyword(s: &str) -> Option<&'static str> {
    LEXER_KEYWORDS.iter().copied().find(|&kw| kw == s)
}

/// Return the canonical `'static` symbol slice for binary macro deserialization.
pub fn static_symbol(s: &str) -> Option<&'static str> {
    const SYMBOLS: &[&str] = &[
        "=:=", "=/=", "=>", "==", "..=", "..", "->", "-=", "<-", "<<", "<=",
        ">>", ">=", ":=", "::", "!=", "||", "|>>", "|>", "+=", "*=", "/=",
        "%=", "??", "?=", "{", "}", "(", ")", "[", "]", ":", ";", ",", ".",
        "=", "+", "-", "*", "/", "%", "<", ">", "&", "|", "?", "@", "#",
    ];
    SYMBOLS.iter().copied().find(|&sym| sym == s)
}

fn ident_start(c:char)->bool{c=='_'||c.is_alphabetic()}
fn ident_next(c:char)->bool{ident_start(c)||c.is_numeric()}
fn next_char(s:&str,position:usize)->Option<char>{
 let byte=*s.as_bytes().get(position)?;
 if byte.is_ascii(){Some(char::from(byte))}else{s.get(position..)?.chars().next()}
}

pub fn string_escape(input: &str, pos: &mut usize, escape: char) -> Result<char, &'static str> {
    const HEX_ERROR: &str = "expected exactly two hex digits after \\x";
    const UNICODE_ERROR: &str = "expected one to six hex digits in \\u{...}";
    if escape == 'x' {
        let end = *pos + 2;
        let digits = input.get(*pos..end)
            .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or(HEX_ERROR)?;
        *pos = end;
        return Ok(char::from(u8::from_str_radix(digits, 16).expect("two hex digits")));
    }
    let bytes = input.as_bytes();
    if bytes.get(*pos) != Some(&b'{') { return Err(UNICODE_ERROR); }
    *pos += 1;
    let start = *pos;
    while bytes.get(*pos).is_some_and(u8::is_ascii_hexdigit) { *pos += 1; }
    let digits = &input[start..*pos];
    if bytes.get(*pos) != Some(&b'}') { return Err(UNICODE_ERROR); }
    *pos += 1;
    if !(1..=6).contains(&digits.len()) { return Err(UNICODE_ERROR); }
    let scalar = u32::from_str_radix(digits, 16).expect("at most six hex digits");
    char::from_u32(scalar).ok_or("Unicode escape is not a scalar value")
}

/// Find the closing brace of an interpolation, starting immediately after
/// its opening brace. Quoted literals and comments are lexical regions:
/// braces inside them cannot close the enclosing interpolation.
/// Keep the same scanner available to the parser so the two layers agree.
pub fn interpolation_end(input:&str,start:usize)->Result<usize,&'static str>{
 #[derive(Clone,Copy)]
 enum Mode{Code(usize),Quoted(&'static [u8],bool)}
 let bytes=input.as_bytes();
 let mut stack=vec![Mode::Code(1)];
 let mut pos=start;
 while pos<bytes.len(){
  let tail=&bytes[pos..];
  match *stack.last().expect("interpolation mode"){
   Mode::Code(depth)=>{
    if tail.starts_with(b"//"){
     pos=bytes[pos..].iter().position(|b|*b==b'\n').map_or(bytes.len(),|n|pos+n);
    }else if tail.starts_with(b"/*"){
     pos+=2;
     let mut comments=1usize;
     while pos<bytes.len()&&comments!=0{
      if bytes[pos..].starts_with(b"/*"){comments+=1;pos+=2;}
      else if bytes[pos..].starts_with(b"*/"){comments-=1;pos+=2;}
      else{pos+=1;}
     }
     if comments!=0{return Err("unterminated comment in string interpolation");}
    }else if tail.starts_with(b"r\"")
     && (pos==start||!(bytes[pos-1].is_ascii_alphanumeric()||bytes[pos-1]==b'_')){
     stack.push(Mode::Quoted(b"\"",true));pos+=2;
    }else if tail.starts_with(b"\"\"\""){
     stack.push(Mode::Quoted(b"\"\"\"",false));pos+=3;
    }else if tail[0]==b'"'{
     stack.push(Mode::Quoted(b"\"",false));pos+=1;
    }else if tail[0]==b'\''{
     stack.push(Mode::Quoted(b"'",false));pos+=1;
    }else if tail[0]==b'{'{
     *stack.last_mut().unwrap()=Mode::Code(depth+1);pos+=1;
    }else if tail[0]==b'}'{
     if depth==1{
      stack.pop();
      if stack.is_empty(){return Ok(pos);}
     }else{*stack.last_mut().unwrap()=Mode::Code(depth-1);}
     pos+=1;
    }else{pos+=1;}
   }
   Mode::Quoted(delimiter,raw)=>{
    if tail.starts_with(delimiter){stack.pop();pos+=delimiter.len();}
    else if !raw&&tail[0]==b'\\'{pos=pos.saturating_add(2).min(bytes.len());}
    else if !raw&&delimiter!=b"'"&&tail.starts_with(b"${"){
     stack.push(Mode::Code(1));pos+=2;
    }else{pos+=1;}
   }
  }
 }
 Err("unterminated ${...} string interpolation")
}

pub fn tokenize(input:&str)->Result<Vec<Token>,Vec<LexError>>{
 let mut tokens=Vec::new();
 tokenize_into(input,&mut tokens)?;
 Ok(tokens)
}

/// Retain token spans even on a lexical error so the shell can deliver complete
/// submissions preceding or following an invalid one. Parsers use `tokenize`.
pub fn tokenize_into(input:&str,tokens:&mut Vec<Token>)->Result<(),Vec<LexError>>{
 tokens.clear();
 if input.len()>MAX_SOURCE_BYTES{return Err(vec![LexError{span:0..input.len(),message:"source byte budget exceeded".into()}]);}
 let mut pos=0;
 let mut errors=Vec::new();
 while pos<input.len(){
  if errors.len()>=MAX_LEX_ERRORS{return Err(errors);}
  if tokens.len()>=MAX_SOURCE_TOKENS-1{return Err(vec![LexError{span:pos..input.len(),message:"source token budget exceeded".into()}]);}
  let start=pos;
  let c=next_char(input,pos).expect("UTF-8 position invariant");
  if c.is_whitespace(){pos+=c.len_utf8();continue;}
  if input[start..].starts_with("//"){
   pos=input[start..].find('\n').map_or(input.len(),|offset|start+offset);continue;
  }
  if input[start..].starts_with("/*"){
   pos+=2;let mut depth=1usize;
   while pos<input.len()&&depth>0{
    if input[pos..].starts_with("/*"){depth+=1;pos+=2;}
    else if input[pos..].starts_with("*/"){depth-=1;pos+=2;}
    else{pos+=next_char(input,pos).unwrap().len_utf8();}
   }
   if depth!=0{errors.push(LexError{span:start..pos,message:"unterminated block comment".into()});}
   continue;
  }
  let char_literal=c=='c'&&input.as_bytes().get(start+1)==Some(&b'\'');
  let kind=if input[start..].starts_with("r\""){
   pos+=2;
   let Some(length)=input[pos..].find('"') else{
    pos=input.len();
    errors.push(LexError{span:start..pos,message:"unterminated string literal".into()});
    continue;
   };
   let end=pos+length;
   let value=Kind::String(input[pos..end].into());
   pos=end+1;
   value
  }else if ident_start(c)&&!char_literal{
   pos+=c.len_utf8();
   while let Some(ch)=next_char(input,pos){
    if !ident_next(ch){break;}pos+=ch.len_utf8();
   }
   match &input[start..pos] {
    "begin"=>Kind::Keyword("begin"),
    "end"=>Kind::Keyword("end"),
    "case"=>Kind::Keyword("case"),
    "of"=>Kind::Keyword("of"),
    "when"=>Kind::Keyword("when"),
    "if"=>Kind::Keyword("if"),
    "else"=>Kind::Keyword("else"),
    "select"=>Kind::Keyword("select"),
    "const"=>Kind::Keyword("const"),
    "andalso"=>Kind::Keyword("andalso"),
    "orelse"=>Kind::Keyword("orelse"),
    "not"=>Kind::Keyword("not"),
    "band"=>Kind::Keyword("band"),
    "bnot"=>Kind::Keyword("bnot"),
    "bor"=>Kind::Keyword("bor"),
    "bxor"=>Kind::Keyword("bxor"),
    "bsl"=>Kind::Keyword("bsl"),
    "bsr"=>Kind::Keyword("bsr"),
    name=>Kind::Ident(name.into()),
   }
  }else if c.is_ascii_digit(){
   // Explicit binary/octal/hex and decimal literals share checked
   // parsing and underscore validation. A malformed token must not
   // silently split into two identifiers or wrap an i64.
   let (radix,offset)=if input[start..].starts_with("0x")||input[start..].starts_with("0X"){
    (16u32,2usize)
   }else if input[start..].starts_with("0b")||input[start..].starts_with("0B"){
    (2u32,2usize)
   }else if input[start..].starts_with("0o")||input[start..].starts_with("0O"){
    (8u32,2usize)
   }else{(10u32,0usize)};
   if radix==10{
    let bytes=input.as_bytes();
    let mut end=start;
    let digits_end=|mut index| {
     while bytes.get(index).is_some_and(|byte:&u8|byte.is_ascii_digit()||*byte==b'_'){index+=1;}
     index
    };
    end=digits_end(end);
    let whole=&input[start..end];
    let fraction=if bytes.get(end)==Some(&b'.')&&bytes.get(end+1).is_some_and(u8::is_ascii_digit){
     let begin=end+1;end=digits_end(begin);Some(&input[begin..end])
    }else{None};
    let exponent=if matches!(bytes.get(end),Some(b'e'|b'E')){
     end+=1;
     if matches!(bytes.get(end),Some(b'+'|b'-')){end+=1;}
     let begin=end;end=digits_end(begin);Some(&input[begin..end])
    }else{None};
    if fraction.is_some()||exponent.is_some(){
     pos=end;
     while bytes.get(pos).is_some_and(|byte|byte.is_ascii_alphanumeric()||*byte==b'_'){pos+=1;}
     let valid=|part:&str|!part.is_empty()&&!part.starts_with('_')&&!part.ends_with('_')&&!part.contains("__");
     if end==pos&&valid(whole)&&fraction.is_none_or(valid)&&exponent.is_none_or(valid){
      let raw=&input[start..end];
       let value=if raw.as_bytes().contains(&b'_'){raw.replace('_',"")}else{raw.to_owned()};
       tokens.push(Token{kind:Kind::Float(value),span:start..end});
     }else{errors.push(LexError{span:start..pos,message:"invalid float literal or digit separator".into()});}
     continue;
    }
   }
   pos=start+offset;
   while input.as_bytes().get(pos).is_some_and(|byte|
    byte.is_ascii_alphanumeric()||*byte==b'_'){
    pos+=1;
   }
   let raw_literal=&input[start+offset..pos];
   let suffix=INTEGER_SUFFIXES.iter().copied().find(|suf|raw_literal.ends_with(suf));
   let literal=if let Some(suf)=suffix{
    let head=&raw_literal[..raw_literal.len()-suf.len()];
    head.strip_suffix('_').unwrap_or(head)
   }else{
    raw_literal
   };
   let valid=!literal.is_empty()&&
    !literal.starts_with('_')&&!literal.ends_with('_')&&
    !literal.contains("__")&&literal.bytes().all(|byte|
     byte==b'_'||char::from(byte).is_digit(radix)
    );
   if !valid{
    errors.push(LexError{
     span:start..pos,message:"invalid integer literal or digit separator".into()
    });
    continue;
   }
   let clean;
   let digits=if literal.as_bytes().contains(&b'_'){
    clean=literal.replace('_',"");
    clean.as_str()
   }else{literal};
   match (u128::from_str_radix(digits,radix),suffix){
    (Ok(value),Some(suf))=>{
     if value>integer_suffix_max_magnitude(suf){
      errors.push(LexError{
       span:start..pos,message:format!("integer literal out of range for {suf}")
      });
      continue;
     }
     Kind::TypedInteger{value,suffix:suf}
    }
    (Ok(value),None) if value<=i64::MAX as u128=>Kind::Integer(value as i64),
    (Ok(value),None) if value<=u64::MAX as u128=>Kind::UnsignedInteger(value as u64),
    (Ok(value),None)=>Kind::WideInteger(value),
    (Err(_),Some(suf))=>{
     errors.push(LexError{
      span:start..pos,message:format!("integer literal out of range for {suf}")
     });continue;
    }
    (Err(_),None)=>{
     errors.push(LexError{
      span:start..pos,message:"integer overflow (exceeds u128)".into()
     });continue;
    }
   }
  }else if c=='"'||c=='\''||char_literal{
   if char_literal{pos+=1;}
   let atom=c=='\'';
   let single_quoted=atom||char_literal;
   let multiline=input[pos..].starts_with("\"\"\"");
   let delimiter=if multiline{"\"\"\""}else if single_quoted{"'"}else{"\""};
   pos+=delimiter.len();let mut value=String::new();let mut terminated=false;
   while pos<input.len(){
    if errors.len()>=MAX_LEX_ERRORS{return Err(errors);}
    if input[pos..].starts_with(delimiter){pos+=delimiter.len();terminated=true;break;}
    if !single_quoted&&input[pos..].starts_with("${"){
     match interpolation_end(input,pos+2){
      Ok(end)=>{value.push_str(&input[pos..=end]);pos=end+1;continue;}
      Err(message)=>{errors.push(LexError{span:pos..input.len(),message:message.into()});return Err(errors);}
     }
    }
    if multiline&&input[pos..].starts_with("\r\n"){
     value.push('\n');pos+=2;continue;
    }
    let char_start=pos;
    let ch=next_char(input,pos).unwrap();pos+=ch.len_utf8();
    if ch=='\\'{
     let Some(escaped)=next_char(input,pos) else{break;};
     pos+=escaped.len_utf8();
     match escaped{
      'n'=>value.push('\n'),'r'=>value.push('\r'),'t'=>value.push('\t'),
      '"'=>value.push('"'),'\\'=>value.push('\\'),'0'=>value.push('\0'),
      '\'' if single_quoted=>value.push('\''),
      '$' if !single_quoted=>value.push('$'),
      'x'|'u' if !single_quoted=>match string_escape(input,&mut pos,escaped){
       Ok(ch)=>value.push(ch),
       Err(message)=>errors.push(LexError{span:char_start..pos,message:message.into()}),
      },
      _=>errors.push(LexError{span:start..pos,message:"unknown escape".into()}),
     }
    }else{value.push(ch);}
   }
   if !terminated{errors.push(LexError{span:start..pos,message:if char_literal{"unterminated character literal"}else if atom{"unterminated atom literal"}else{"unterminated string literal"}.into()});}
   if char_literal{
    let mut chars=value.chars();
    match (chars.next(),chars.next()){
     (Some(ch),None)=>Kind::Char(ch),
     _=>{if terminated{errors.push(LexError{span:start..pos,message:"character literal requires one Unicode scalar value".into()});}continue;}
    }
   }else if atom{
    if value.len()>MAX_ATOM_BYTES{errors.push(LexError{span:start..pos,message:format!("atom exceeds {MAX_ATOM_BYTES} UTF-8 bytes")});}
    Kind::Atom(value)
   }else{Kind::String(value)}
  }else{
   let mut symbol=None;
   let candidates:&'static [&'static str]=match c{
     '='=>&["=:=","=/=","=>","=="],'.'=>&["..=",".."],'-'=>&["->","-="],
     '<'=>&["<-","<<","<="],'>'=>&[">>",">="],':'=>&[":=","::"],
     '!'=>&["!="],'|'=>&["||","|>>","|>"],'+'=>&["+="],'*'=>&["*="],
     '/'=>&["/="],'%'=>&["%="],'?'=>&["??","?="],_=>&[],
    };
    for &op in candidates{
    if op=="?="&&input[start..].starts_with("?=="){continue;}
    if input[start..].starts_with(op){symbol=Some(op);pos+=op.len();break;}
   }
   if symbol.is_none(){
    let s=match c{
     '{'=>"{",'}'=>"}",'('=>"(",')'=>")",'['=>"[",']'=>"]",
     ':'=>":",';'=>";",','=>",",'.'=>".",'='=>"=",'+'=>"+",'-'=>"-",
     '*'=>"*",'/'=>"/",'%'=>"%",'<'=>"<",'>'=>">",'&'=>"&",
     '|'=>"|",'?'=>"?",'@'=>"@",'#'=>"#",'^'=>"^",'!'=>"!",
     _=>{pos+=c.len_utf8();errors.push(LexError{span:start..pos,message:format!("unexpected character: {c}")});continue;}
    };
    pos+=c.len_utf8();symbol=Some(s);
   }
   Kind::Symbol(symbol.expect("symbol assigned"))
  };
  tokens.push(Token{kind,span:start..pos});
 }
 tokens.push(Token{kind:Kind::Eof,span:pos..pos});
 if errors.is_empty(){Ok(())}else{Err(errors)}
}
#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn interpolation_scanner_ignores_quoted_and_comment_braces(){
  for source in [
   r#""${f(/* } */ 42)}""#,
   r#""${f(c'}', '}', "}")}""#,
   r#""${f(r"}", "${g("}")}")}""#,
   "\"${f(// }\n42)}\"",
  ]{
   let tokens=tokenize(source).expect("valid interpolation");
   assert!(matches!(&tokens[0].kind,Kind::String(_)));
   assert_eq!(tokens[0].span,0..source.len());
   assert_eq!(tokens[1].kind,Kind::Eof);
  }
  assert!(tokenize(r#""${f(/* } */ 42)""#).is_err());
 }

 #[test]
 fn string_spellings_produce_decoded_values_and_keep_source_spans(){
  for (source,value) in [
   (r#""\x00\x41F\xff\u{0}\u{03BB}\u{1F600}\u{10ffff}""#,
    "\0AFÿ\0λ😀\u{10ffff}"),
   (r#"r"C:\new\tab\x41\u{41}\ ""#,"C:\\new\\tab\\x41\\u{41}\\ "),
   ("r\"\"",""),
   ("\"\"\"\"\"\"",""),
   ("\"\"\"\r\n  one \"quote\" and \"\"\r\n  two\\x21\\u{1F600}\r\n\"\"\"",
    "\n  one \"quote\" and \"\"\n  two!😀\n"),
   (r#""""one\"""two""""#,"one\"\"\"two"),
  ]{
   let tokens=tokenize(source).unwrap();
   assert_eq!(tokens[0],Token{kind:Kind::String(value.into()),span:0..source.len()});
   assert_eq!(tokens[1].kind,Kind::Eof);
  }
  let tokens=tokenize(r#"r r"" "r" """r""" r"#).unwrap();
  assert_eq!(tokens[0].kind,Kind::Ident("r".into()));
  assert_eq!(tokens[4].kind,Kind::Ident("r".into()));
 }
 #[test]
 fn malformed_string_escapes_and_missing_delimiters_report_errors(){
  for source in [r#""\x""#,r#""\xA""#,r#""\xG1""#,r#""\xéA""#,
   r#""\u41""#,r#""\u{}""#,r#""\u{41""#,r#""\u{ZZ}""#,
   r#""\u{0000041}""#,r#""\u{D800}""#,r#""\u{110000}""#,
   r#""""bad \u{DFFF}""""#]{
   let errors=tokenize(source).unwrap_err();
   assert_eq!(errors.len(),1,"{source}");
   assert!(source[errors[0].span.clone()].starts_with('\\'),"{source}");
  }
  for source in ["r\"raw","\"\"\"line\n\"quote\""]{
   let errors=tokenize(source).unwrap_err();
   assert_eq!(errors[0].message,"unterminated string literal");
  }
 }
 #[test]
 fn floating_point_tokens_keep_dot_and_range_distinct(){
  let tokens=tokenize("1_024.5 2.5e-2 1e+3 3..5").unwrap();
  assert_eq!(tokens[0].kind,Kind::Float("1024.5".into()));
  assert_eq!(tokens[1].kind,Kind::Float("2.5e-2".into()));
  assert_eq!(tokens[2].kind,Kind::Float("1e+3".into()));
  assert_eq!(tokens[3].kind,Kind::Integer(3));
  assert_eq!(tokens[4].kind,Kind::Symbol(".."));
  assert_eq!(tokens[5].kind,Kind::Integer(5));
  for source in ["3.14_", "3.1__4", "1e", "1e+_2", "1.0foo"]{
   assert!(tokenize(source).is_err(),"{source}");
  }
 }
 #[test]
 fn quoted_atoms_and_identifiers_are_distinct(){
  let tokens=tokenize(r#"ready 'ready' "ready" '状态\'\\\n' '' 'true'"#).unwrap();
  assert_eq!(tokens[0].kind,Kind::Ident("ready".into()));
  assert_eq!(tokens[1].kind,Kind::Atom("ready".into()));
  assert_eq!(tokens[2].kind,Kind::String("ready".into()));
  assert_eq!(tokens[3].kind,Kind::Atom("状态'\\\n".into()));
  assert_eq!(tokens[4].kind,Kind::Atom(String::new()));
  assert_eq!(tokens[5].kind,Kind::Atom("true".into()));
  assert!(tokenize(&format!("'{}'","界".repeat(85))).is_ok());
  assert!(tokenize(&format!("'{}x'","界".repeat(85))).is_err());
  assert!(tokenize(r"'\q'").is_err());
  assert!(tokenize("'unfinished").is_err());
 }
 #[test]
 fn unicode_and_comments(){
  let ts=tokenize("module 游戏. /* nested /* ok */ */ main() -> 0x2a .").unwrap();
  assert_eq!(ts[1].kind,Kind::Ident("游戏".into()));
  assert!(ts.iter().any(|t|t.kind==Kind::Integer(42)));
 }
 #[test]
 fn accepts_full_u64_literal_range_without_sign_wrap(){
  let tokens=tokenize("9223372036854775807 9223372036854775808 18446744073709551615 0xffff_ffff_ffff_ffff").unwrap();
  assert_eq!(tokens[0].kind,Kind::Integer(i64::MAX));
  assert_eq!(tokens[1].kind,Kind::UnsignedInteger((i64::MAX as u64)+1));
  assert_eq!(tokens[2].kind,Kind::UnsignedInteger(u64::MAX));
  assert_eq!(tokens[3].kind,Kind::UnsignedInteger(u64::MAX));
  let wide=tokenize("18446744073709551616 0x1_0000_0000_0000_0000").unwrap();
  assert_eq!(wide[0].kind,Kind::WideInteger(1u128<<64));
  assert_eq!(wide[1].kind,Kind::WideInteger(1u128<<64));
 }
 #[test]
 fn checked_binary_octal_hex_decimal_with_separators(){
  let tokens=tokenize("0b1010_0011 0o755 0Xff 1_000_002 0B11 0O10").unwrap();
  let integers=tokens.iter().filter_map(|t|match t.kind{
   Kind::Integer(value)=>Some(value),_=>None
  }).collect::<Vec<_>>();
  assert_eq!(integers,vec![163,493,255,1_000_002,3,8]);
 }
 #[test]
 fn character_literal_requires_one_unicode_scalar() {
  let tokens=tokenize(r"c'λ' c'😀' c'\n' c'\'' 'λ'").unwrap();
  assert_eq!(tokens[0].kind,Kind::Char('λ'));
  assert_eq!(tokens[1].kind,Kind::Char('😀'));
  assert_eq!(tokens[2].kind,Kind::Char('\n'));
  assert_eq!(tokens[3].kind,Kind::Char('\''));
  assert!(matches!(tokens[4].kind,Kind::Atom(_)));
  for invalid in ["c''","c'ab'","c'e\u{301}'","c'λ"]{
   assert!(tokenize(invalid).is_err(),"{invalid}");
  }
 }
 #[test]
 fn rejects_malformed_numeric_literals_without_silent_token_splits(){
  for source in [
   "0x","0b","0o","0b102","0o98","0xGG",
   "0x_FF","123_","1__0","340282366920938463463374607431768211456",
   "0x100000000000000000000000000000000","123foo"
  ]{
   let diagnostics=tokenize(source).unwrap_err();
   assert!(!diagnostics.is_empty(),"bad literal accepted: {source}");
   assert_eq!(diagnostics[0].span.start,0);
  }
 }
 #[test]
 fn errors_have_positions(){
  let err=tokenize("fn a(){ \"hello }").unwrap_err();
  assert!(err.iter().any(|e|e.message.contains("unterminated")));
 }

 #[test]
 fn malformed_truncated_and_deep_inputs_never_panic(){
  let deep="(".repeat(2048)+&")".repeat(2048);
  let _=tokenize(&deep);
  for bad in ["","\"unterminated","<<1,2","/* unterminated","0x_","b\"unterminated","'unterminated","\0\u{00ff}"]{
   let _=tokenize(bad);
  }
 }

 #[test]
 fn tokenizes_pipe_last_without_conflicting_with_pipe_or_comprehension_or_binary(){
  let toks=tokenize("a |> b |>> c || <<1, 2>> |>>d").unwrap();
  let syms:Vec<&str>=toks.iter().filter_map(|t|match t.kind{Kind::Symbol(s)=>Some(s),_=>None}).collect();
  assert_eq!(syms,vec!["|>","|>>","||","<<",",",">>","|>>"]);
 }

 #[test]
 fn tokenizes_pin_caret_and_bang_send_without_conflicting_with_not_equal(){
  let toks=tokenize("pid ! {'tcp', ^sock} != other").unwrap();
  let syms:Vec<&str>=toks.iter().filter_map(|t|match t.kind{Kind::Symbol(s)=>Some(s),_=>None}).collect();
  assert_eq!(syms,vec!["!","{",",","^","}","!="]);
 }
}
