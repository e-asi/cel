//! Contextual lexical boundaries shared by parser lookahead, macro token
//! trees, conditional compilation and multiline Shell input. Delimiter
//! recognition is not a replacement for the actual syntax/type checker.
use super::{Kind,Token};

pub const MAYBE:&str="maybe-end";
pub const MAYBE_ELSE:&str="maybe-else-end";
pub const LAMBDA:&str="lambda";
pub const LAMBDA_TYPED:&str="lambda-typed";

pub fn starts_try_block(tokens:&[Token])->bool{
    let [Token{kind:Kind::Ident(name),..},next,..]=tokens else{return false;};
    if name!="try"{return false;}
    match &next.kind{
        Kind::Eof=>false,
        Kind::Symbol(sym)=>matches!(*sym,"("|"["|"{"|"<<"|"#"|"-"|"?"|"??"|"&"|"|"),
        Kind::Keyword(kw)=>!matches!(*kw,"end"|"else"|"of"|"after"|"when"|"andalso"|"orelse"|"band"|"bor"|"bxor"|"bsl"|"bsr"),
        Kind::Ident(id)=>!matches!(id.as_str(),"andalso"|"orelse"|"in"|"end"|"else"|"of"|"after"|"catch"|"when"),
        Kind::Integer(_)|Kind::UnsignedInteger(_)|Kind::WideInteger(_)|Kind::TypedInteger{..}|Kind::Float(_)|Kind::String(_)|Kind::Atom(_)|Kind::Char(_)=>true,
    }
}

pub fn starts_maybe_block(tokens:&[Token])->bool{
    let [Token{kind:Kind::Ident(name),..},next,..]=tokens else{return false;};
    if name!="maybe"{return false;}
    match &next.kind{
        Kind::Eof=>false,
        Kind::Symbol(sym)=>matches!(*sym,"["|"{"|"<<"|"#"),
        Kind::Keyword(kw)=>!matches!(*kw,"end"|"else"|"of"|"after"|"when"|"andalso"|"orelse"),
        Kind::Ident(id)=>!matches!(id.as_str(),"andalso"|"orelse"|"in"|"end"|"else"|"of"|"after"|"when"),
        Kind::Integer(_)|Kind::UnsignedInteger(_)|Kind::WideInteger(_)|Kind::TypedInteger{..}|Kind::Float(_)|Kind::String(_)|Kind::Atom(_)|Kind::Char(_)=>true,
    }
}

pub fn starts_lambda(tokens:&[Token])->bool{
    matches!(tokens,[Token{kind:Kind::Ident(name),..},Token{kind:Kind::Symbol("("|"["),..},..] if name=="fn")
}

pub fn is_lambda(close:&str)->bool{matches!(close,LAMBDA|LAMBDA_TYPED)}
pub fn matches_close(expected:&str,actual:&str)->bool{
    expected==actual||(actual=="end"&&matches!(expected,MAYBE|MAYBE_ELSE))
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum WordBoundary{
    Open(&'static str),
    Switch(&'static str),
}
pub fn word_boundary(tokens:&[Token],index:usize,top:Option<&str>)->Option<WordBoundary>{
    let token=tokens.get(index)?;
    let qualified=index.checked_sub(1).and_then(|i|tokens.get(i)).is_some_and(|t|
        matches!(t.kind,Kind::Symbol("."|"::"|":"|"?"|"??"|"@")));
    match token.kind{
        Kind::Keyword("begin"|"case"|"if")=>Some(WordBoundary::Open("end")),
        Kind::Keyword("else") if top==Some(MAYBE)=>Some(WordBoundary::Switch(MAYBE_ELSE)),
        Kind::Keyword("else")=>Some(WordBoundary::Open("end")),
        _ if !qualified&&starts_try_block(&tokens[index..])=>Some(WordBoundary::Open("end")),
        _ if !qualified&&starts_maybe_block(&tokens[index..])=>Some(WordBoundary::Open(MAYBE)),
        _ if !qualified&&super::starts_receive_block(&tokens[index..])=>Some(WordBoundary::Open("end")),
        _=>None,
    }
}

/// Update delimiter stack for a word or anonymous-function boundary.
/// Returns true when the token is handled. Callers retain their own
/// punctuation-specific validation and macro generic-close handling.
pub(super) fn advance_word(tokens:&[Token],index:usize,stack:&mut Vec<&'static str>)->bool{
    let token=&tokens[index];
    let top=stack.last().copied();
    if starts_lambda(&tokens[index..]){stack.push(LAMBDA);return true;}
    match token.kind{
        Kind::Symbol(":") if top==Some(LAMBDA)=>{*stack.last_mut().unwrap()=LAMBDA_TYPED;return true;}
        Kind::Symbol("->") if top.is_some_and(is_lambda)=>{
            stack.pop();
            if top==Some(LAMBDA_TYPED)||!super::legacy_arrow_tail(&tokens[index+1..]){stack.push("end");}
            return true;
        }
        Kind::Symbol("{") if top.is_some_and(is_lambda)=>{stack.pop();return false;}
        Kind::Keyword("begin") if top.is_some_and(is_lambda)=>{stack.pop();stack.push("end");return true;}
        _=>{}
    }
    match word_boundary(tokens,index,top){
        Some(WordBoundary::Open(close))=>{stack.push(close);true}
        Some(WordBoundary::Switch(close))=>{*stack.last_mut().unwrap()=close;true}
        None=>false,
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn maybe_else_switches_existing_boundary(){
        let tokens=celc_lexer::tokenize("maybe Some(n) ?= x, n else None -> 0 end").unwrap();
        let mut stack=Vec::new();
        for i in 0..tokens.len(){
            if advance_word(&tokens,i,&mut stack){continue;}
            if tokens[i].kind==Kind::Keyword("end"){assert!(matches_close(stack.pop().unwrap(),"end"));}
        }
        assert!(stack.is_empty());
        let tokens=celc_lexer::tokenize("maybe + 1").unwrap();
        assert!(!starts_maybe_block(&tokens));
    }
}
