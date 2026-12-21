//! Conservative lexer-preserving formatter. Never rewrites literals,
//! comment text, token adjacency, or source line numbers (?LINE).
//! This is a whitespace normalizer, not a grammar-rewriting pretty printer.
use celc_lexer::{Kind,LexError,tokenize};

fn gap(text:&str,at_line_start:bool,out:&mut String)->bool{
    // Non-ASCII whitespace and comments are preserved byte for byte.
    if !text.bytes().all(|b|matches!(b,b' '|b'\t'|b'\r'|b'\n')){
        out.push_str(text);return true;
    }
    if !text.contains('\n')&&!text.contains('\r')&&!at_line_start{
        if !text.is_empty(){out.push(' ');}
        return true;
    }
    // Preserve newline count and CRLF spelling. Strip trailing horizontal
    // spaces, retain indentation depth, and expand tabs to four-column stops.
    let bytes=text.as_bytes();
    let mut index=0;
    let mut columns=0usize;
    while index<bytes.len(){
        match bytes[index]{
            b' '=>{columns+=1;index+=1;}
            b'\t'=>{columns+=4-columns%4;index+=1;}
            b'\r'=>{
                out.push('\r');index+=1;
                if bytes.get(index)==Some(&b'\n'){out.push('\n');index+=1;}
                columns=0;
            }
            b'\n'=>{out.push('\n');columns=0;index+=1;}
            _=>unreachable!("validated whitespace"),
        }
    }
    // Do not increase hostile input size without a bound.
    if columns<=celc_lexer::MAX_SOURCE_BYTES.saturating_sub(out.len()){
        out.extend(std::iter::repeat_n(' ',columns));
        true
    }else{
        false
    }
}

pub fn format_source(source:&str)->Result<String,Vec<LexError>>{
    let tokens=tokenize(source)?;
    let mut out=String::with_capacity(source.len());
    let mut previous=0;
    for token in &tokens{
        if token.kind==Kind::Eof{break;}
        if !gap(&source[previous..token.span.start],previous==0,&mut out)
            || token.span.len()>celc_lexer::MAX_SOURCE_BYTES.saturating_sub(out.len()){
            return Err(vec![LexError{span:0..source.len(),message:"formatted source byte budget exceeded".into()}]);
        }
        out.push_str(&source[token.span.clone()]);
        previous=token.span.end;
    }
    // Preserve trailing comments. Whitespace-only suffix can lose trailing
    // spaces, but not its line endings (stable source positions).
    let suffix=&source[previous..];
    if suffix.bytes().all(|b|matches!(b,b' '|b'\t'|b'\r'|b'\n')){
        for c in suffix.chars().filter(|c|matches!(c,'\r'|'\n')){out.push(c);}
    }else{out.push_str(suffix);}
    let formatted=tokenize(&out)?;
    if source.matches('\n').count()!=out.matches('\n').count(){
        return Err(vec![LexError{span:0..source.len(),message:"formatter would change source line numbers".into()}]);
    }
    let same=tokens.len()==formatted.len()&&tokens.iter().zip(&formatted).all(|(a,b)|
        a.kind==b.kind&&source[a.span.clone()]==out[b.span.clone()])
        &&tokens.windows(2).zip(formatted.windows(2)).all(|(a,b)|
            a[1].kind==Kind::Eof||((a[0].span.end==a[1].span.start)==(b[0].span.end==b[1].span.start)));
    if !same{
        return Err(vec![LexError{span:0..source.len(),message:"formatter would change token identity or adjacency".into()}]);
    }
    Ok(out)
}

/// Structural pretty-printer (`cel fmt --pretty [--max-width N]`):
/// - Re-indents blocks (`{ ... }`, `case/if/begin/receive/maybe/select ... end`) and Erlang
///   arrow-body continuations (`->` ... `.`) to canonical 4-space indentation.
/// - Wraps lines exceeding `max_width` at safe top-level break points (`|>`, `|>>`, `,`).
/// - Preserves all comments, string/atom/char literals, and token identities verbatim.
pub fn format_source_pretty(source:&str,max_width:usize)->Result<String,Vec<LexError>>{
    let tokens=tokenize(source)?;
    let max_width=max_width.max(40);
    // First normalize intra-line whitespace conservatively so comments and adjacency stay intact.
    let base=format_source(source)?;
    let mut out=String::with_capacity(base.len()+64);
    let mut indent:usize=0;
    let mut in_arrow_body=false;
    let mut paren_depth:usize=0;

    for raw_line in base.lines(){
        let trimmed=raw_line.trim();
        if trimmed.is_empty(){
            out.push('\n');
            continue;
        }
        // Compute leading dedent for closing delimiters on this line.
        let line_tokens=tokenize(trimmed).unwrap_or_default();
        let first_tok=line_tokens.first().filter(|t|t.kind!=Kind::Eof).map(|t|&trimmed[t.span.clone()]);
        let leading_dedent=matches!(first_tok,Some("}"|"end"|"]"|")"));
        let effective_indent=if leading_dedent{
            indent.saturating_sub(1)
        }else if in_arrow_body&&indent==0{
            1
        }else{
            indent
        };

        // Wrap long non-comment lines at `|>` / `|>>` or `, ` when exceeding `max_width`.
        let is_comment=trimmed.starts_with("//")||trimmed.starts_with('%')||trimmed.starts_with("/*");
        let prefix_spaces=effective_indent*4;
        if !is_comment&&prefix_spaces+trimmed.len()>max_width{
            let mut segments:Vec<String>=Vec::new();
            let mut seg_start=0usize;
            let mut last_break:Option<usize>=None;
            for tok in &line_tokens{
                if tok.kind==Kind::Eof{break;}
                let s=&trimmed[tok.span.clone()];
                let seg_indent=if segments.is_empty(){prefix_spaces}else{prefix_spaces+4};
                let col=seg_indent+(tok.span.end.saturating_sub(seg_start));
                if matches!(s,"|>"|"|>>")&&tok.span.start>seg_start{
                    if col>max_width{
                        let cut=last_break.filter(|&b|b>seg_start).unwrap_or(tok.span.start);
                        let part=trimmed[seg_start..cut].trim_end();
                        if !part.is_empty(){segments.push(part.to_string());}
                        seg_start=trimmed[cut..].find(|c:char|!c.is_whitespace()).map_or(cut,|o|cut+o);
                    }
                    last_break=Some(tok.span.start);
                }else if s==","&&tok.span.end<trimmed.len(){
                    if col>max_width{
                        let cut=last_break.filter(|&b|b>seg_start).unwrap_or(tok.span.end);
                        let part=trimmed[seg_start..cut].trim_end();
                        if !part.is_empty(){segments.push(part.to_string());}
                        seg_start=trimmed[cut..].find(|c:char|!c.is_whitespace()).map_or(cut,|o|cut+o);
                    }
                    last_break=Some(tok.span.end);
                }
            }
            let tail_indent=if segments.is_empty(){prefix_spaces}else{prefix_spaces+4};
            if tail_indent+trimmed[seg_start..].len()>max_width{
                if let Some(cut)=last_break.filter(|&b|b>seg_start){
                    let part=trimmed[seg_start..cut].trim_end();
                    if !part.is_empty(){segments.push(part.to_string());}
                    seg_start=trimmed[cut..].find(|c:char|!c.is_whitespace()).map_or(cut,|o|cut+o);
                }
            }
            let tail=trimmed[seg_start..].trim();
            if !tail.is_empty(){segments.push(tail.to_string());}
            for (idx,seg) in segments.iter().enumerate(){
                let sp=if idx==0{prefix_spaces}else{prefix_spaces+4};
                out.extend(std::iter::repeat_n(' ',sp));
                out.push_str(seg);
                out.push('\n');
            }
        }else{
            out.extend(std::iter::repeat_n(' ',prefix_spaces));
            out.push_str(trimmed);
            out.push('\n');
        }

        // Update block/arrow nesting state for subsequent lines.
        let mut last_sig:Option<&str>=None;
        for tok in &line_tokens{
            if tok.kind==Kind::Eof{break;}
            let s=&trimmed[tok.span.clone()];
            last_sig=Some(s);
            match s{
                "{"|"case"|"if"|"begin"|"receive"|"maybe"|"select"=>{indent+=1;}
                "}"|"end"=>{indent=indent.saturating_sub(1);}
                "("=>{paren_depth+=1;}
                ")"=>{paren_depth=paren_depth.saturating_sub(1);}
                _=>{}
            }
        }
        if indent==0&&paren_depth==0{
            if last_sig==Some("->"){
                in_arrow_body=true;
            }else if matches!(last_sig,Some("."|";")){
                in_arrow_body=false;
            }
        }
    }

    // Verify token-stream equivalence (all comments/literals preserved and re-lexes cleanly).
    let formatted_tokens=tokenize(&out)?;
    let same_tokens=tokens.len()==formatted_tokens.len()
        &&tokens.iter().zip(&formatted_tokens).all(|(a,b)|a.kind==b.kind&&source[a.span.clone()]==out[b.span.clone()]);
    if !same_tokens{
        return Err(vec![LexError{span:0..source.len(),message:"pretty formatter would alter token stream".into()}]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn preserves_literals_comments_adjacency_and_line_count(){
        let source="f():  String ->  \r\n\t// untouched   \r\n\t x = \"a  b\",  \r\n\t x.\r\n";
        let output=format_source(source).unwrap();
        assert!(output.contains("f(): String ->"));
        assert!(output.contains("// untouched   "));
        assert!(output.contains("\"a  b\""));
        assert_eq!(source.matches('\n').count(),output.matches('\n').count());
        assert_eq!(format_source(&output).unwrap(),output);
        let source="f(): i64 -> mod : value(), mod:value(), record.field.";
        let output=format_source(source).unwrap();
        assert!(output.contains("mod : value()"));
        assert!(output.contains("mod:value()"));
        assert!(output.contains("record.field"));
    }
    #[test]
    fn packed_words_reparse_after_formatting(){
        let source="fn pack(n:i64)->Binary { return  <<(n+1):64/little-signed>>; }";
        let formatted=format_source(source).unwrap();
        assert_eq!(crate::parse(source).unwrap().items,crate::parse(&formatted).unwrap().items);
        assert!(formatted.contains("<<") && formatted.contains(":64/little-signed>>"));
    }
    #[test]
    fn invalid_source_is_not_rewritten(){
        assert!(format_source("f() -> \"unterminated.").is_err());
    }
    #[test]
    fn pretty_formatter_indents_blocks_arrow_bodies_and_wraps_long_pipes(){
        let src="fn demo(x: i64) -> i64 {\nif x > 0 ->\nreturn x;\n_ ->\nreturn 0;\nend\n}\n";
        let pretty=format_source_pretty(src,80).unwrap();
        assert!(pretty.contains("    if x > 0 ->\n"),"{pretty}");
        assert!(pretty.contains("        return x;\n"),"{pretty}");
        assert_eq!(format_source_pretty(&pretty,80).unwrap(),pretty,"pretty formatter must be idempotent");

        let long_pipe="f(xs: Vec<i64>): Vec<i64> ->\nxs |>> lists:filter(|x| x > 1) |>> lists:map(|x| x * 2) |>> lists:map(|x| x + 1).\n";
        let wrapped=format_source_pretty(long_pipe,50).unwrap();
        assert!(wrapped.lines().count()>=4,"expected wrapped lines: {wrapped}");
        assert_eq!(crate::parse(long_pipe).unwrap().items,crate::parse(&wrapped).unwrap().items);
    }
}
