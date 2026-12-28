//! Machine-readable grammar & lexer token table exporter (`cel grammar [--ebnf|--json|--textmate]`).
//!
//! Single source of truth synced directly with `celc_lexer::LEXER_KEYWORDS` and
//! `celc_lexer::CONTEXTUAL_KEYWORDS` so docs, LSP, and editor grammars never drift.
use celc_lexer::{CONTEXTUAL_KEYWORDS, LEXER_KEYWORDS};

const USAGE: &str = "cel grammar [--ebnf | --json | --textmate]\n\
Emit the canonical Cel grammar and keyword tables synced with `celc-lexer`.\n\
  --ebnf      print canonical EBNF grammar (default)\n\
  --json      print JSON keyword, contextual keyword, and grammar summary\n\
  --textmate  print TextMate `.tmLanguage.json` grammar generated from `celc-lexer`";

pub(crate) fn render_ebnf() -> String {
    let mut out = String::new();
    out.push_str("(* Cel Canonical EBNF Grammar — synced with celc-lexer *)\n");
    out.push_str("(* Reserved Keywords: ");
    out.push_str(&LEXER_KEYWORDS.join(", "));
    out.push_str(" *)\n");
    out.push_str("(* Contextual Keywords: ");
    out.push_str(&CONTEXTUAL_KEYWORDS.join(", "));
    out.push_str(" *)\n\n");
    out.push_str(
        r##"program         = { module_decl | import_decl | export_decl | directive | item } ;
module_decl     = "module" , ident , ( "." | ";" ) ;
import_decl     = "import" , module_path , [ ":" , "[" , import_list , "]" | "(" , ident_list , ")" ] , ( "." | ";" ) ;
export_decl     = "export" , "[" , export_list , "]" , "."
                | "export_all" , "." ;
directive       = "-" , ident , [ "(" , [ term_list ] , ")" ] , "." ;

item            = fn_item
                | actor_item
                | record_item
                | type_item
                | trait_item
                | impl_item
                | const_item ;

fn_item         = fn_clause , { ";" , fn_clause } , "." ;
fn_clause       = [ "async" ] , [ "fn" ] , ident , [ type_params ] ,
                  "(" , [ param_list ] , ")" , [ ":" , type_expr ] ,
                  [ where_clause ] , [ "when" , expr ] , "->" , expr_seq ;
const_item      = "const" , ident , [ ":" , type_expr ] , "=" , expr , "." ;

actor_item      = "actor" , ident , [ type_params ] , [ "(" , [ param_list ] , ")" ] ,
                  [ "version" , int_lit ] , "{" ,
                  [ state_block ] , { handler_item | code_change_item } , "}" ;
state_block     = "state" , "{" , [ state_entry , { "," , state_entry } ] , "}" ;
handler_item    = [ "async" ] , [ "on" ] , ident , "(" , [ param_list ] , ")" ,
                  [ ":" , type_expr ] , "->" , expr_seq , "." ;

record_item     = "struct" , ident , [ type_params ] , "{" , [ field_list ] , "}" ;
type_item       = "enum" , ident , [ type_params ] , "{" , [ variant_list ] , "}"
                | "type" , ident , [ type_params ] , "=" , type_expr , "." ;
trait_item      = "trait" , ident , [ type_params ] , [ ":" , trait_bounds ] , "{" , { trait_member } , "}" ;
impl_item       = "impl" , [ type_params ] , [ type_expr , "for" ] , type_expr ,
                  [ where_clause ] , "{" , { impl_member } , "}" ;

expr_seq        = stmt , { "," , stmt } ;
stmt            = defer_stmt
                | return_stmt
                | "break"
                | "continue"
                | bind_or_else_stmt
                | expr ;
defer_stmt      = "defer" , ( "{" , expr_seq , "}" | "begin" , expr_seq , "end" | expr ) ;
return_stmt     = "return" , [ expr ] ;
bind_or_else_stmt = pattern , [ ":" , type_expr ] , "=" , expr , [ "else" , expr_seq , "end" ] ;

expr            = if_expr
                | case_expr
                | receive_expr
                | try_expr
                | maybe_expr
                | select_expr
                | while_expr
                | for_expr
                | block_expr
                | fn_expr
                | binary_expr ;

if_expr         = "if" , if_arm , { ";" , if_arm } , "end" ;
if_arm          = ( "_" | expr ) , "->" , expr_seq ;
case_expr       = "case" , expr , "of" , match_clauses , "end" ;
match_clauses   = match_clause , { ";" , match_clause } ;
match_clause    = pattern , [ "when" , expr ] , "->" , expr_seq ;

receive_expr    = "receive" , expr , [ "," , selector_path ] , "of" , match_clauses ,
                  [ "after" , expr , "->" , expr_seq ] , "end" ;

try_expr        = "try" , expr_seq , [ "of" , try_of_clauses ] ,
                  ( "catch" , catch_clauses , [ after_clause ] | after_clause ) , "end" ;
try_of_clauses  = match_clauses ;
catch_clauses   = catch_clause , { ";" , catch_clause } ;
catch_clause    = ( pattern , ":" , pattern , [ ":" , pattern ] | "_" ) ,
                  [ "when" , expr ] , "->" , expr_seq ;
after_clause    = "after" , expr_seq ;

maybe_expr      = "maybe" , maybe_step , { "," , maybe_step } ,
                  [ "else" , match_clauses ] , "end" ;
maybe_step      = pattern , "?=" , expr
                | stmt ;

select_expr     = "select" , "(" , expr , "," , expr , ")" ;
while_expr      = "while" , expr , "{" , [ expr_seq ] , "}" ;
for_expr        = "for" , pattern , "in" , [ "&" | "move" ] , for_source , "{" , [ expr_seq ] , "}" ;
for_source      = expr , [ ( ".." | "..=" ) , expr , [ "by" , expr ] ] ;
block_expr      = "begin" , expr_seq , "end"
                | "{" , expr_seq , "}"
                | "(" , expr_seq , ")" ;
fn_expr         = "fn" , [ "[" , capture_list , "]" ] , "(" , [ param_list ] , ")" ,
                  [ ":" , type_expr ] , "->" , expr_seq , "end"
                | "|" , [ param_list ] , "|" , ( "{" , expr_seq , "}" | expr ) ;

binary_lit      = "<<" , [ bit_segment , { "," , bit_segment } ] , ">>" ;
comprehension   = "[" , expr , "||" , comp_qual , { "," , comp_qual } , "]"
                | "#{" , expr , "=>" , expr , "||" , comp_qual , { "," , comp_qual } , "}"
                | "<<" , bit_segment , { "," , bit_segment } , "||" , comp_qual , { "," , comp_qual } , ">>" ;
comp_qual       = pattern , "<-" , [ "&" | "move" ] , expr
                | pattern , ":=" , pattern , "<-" , expr
                | "<<" , bit_segment , { "," , bit_segment } , ">>" , "<=" , expr
                | expr ;
list_lit        = "[" , [ expr_list , [ "|" , expr ] | expr , ";" , int_lit ] , "]" ;
tuple_lit       = "{" , [ expr_list ] , "}" ;
map_lit         = "#{" , [ map_entry , { "," , map_entry } ] , "}" ;
"##,
    );
    out
}

pub(crate) fn render_textmate_json() -> String {
    let mut control_kw = Vec::new();
    let mut storage_kw = Vec::new();
    let mut literal_kw = Vec::new();
    let mut operator_kw = Vec::new();
    for &kw in LEXER_KEYWORDS {
        match kw {
            "true" | "false" | "none" | "None" | "Some" | "Ok" | "Err" => literal_kw.push(kw),
            "andalso" | "orelse" | "and" | "or" | "not" | "div" | "rem" | "band" | "bor" | "bxor"
            | "bsl" | "bsr" | "bnot" | "as" | "in" => operator_kw.push(kw),
            "fn" | "actor" | "state" | "record" | "struct" | "enum" | "type" | "trait" | "impl"
            | "module" | "import" | "export" | "export_all" | "pub" | "let" | "mut" | "const"
            | "async" | "extern" => storage_kw.push(kw),
            _ => control_kw.push(kw),
        }
    }
    let grammar = serde_json::json!({
        "$schema": "https://raw.githubusercontent.com/martinring/tmlanguage/master/tmlanguage.json",
        "name": "Cel",
        "scopeName": "source.cel",
        "fileTypes": ["cer", "cel"],
        "patterns": [
            { "include": "#comments" },
            { "include": "#strings" },
            { "include": "#numbers" },
            { "include": "#atoms" },
            { "include": "#macros" },
            { "include": "#keywords" },
            { "include": "#types" },
            { "include": "#operators" }
        ],
        "repository": {
            "comments": {
                "patterns": [
                    { "name": "comment.line.documentation.cel", "match": "//[!/].*$" },
                    { "name": "comment.line.double-slash.cel", "match": "//.*$" },
                    { "name": "comment.line.percentage.cel", "match": "%.*$" },
                    { "name": "comment.block.cel", "begin": "/\\*", "end": "\\*/" }
                ]
            },
            "strings": {
                "patterns": [
                    { "name": "string.quoted.triple.cel", "begin": "\"\"\"", "end": "\"\"\"" },
                    { "name": "string.quoted.raw.cel", "begin": "r\"", "end": "\"" },
                    {
                        "name": "string.quoted.double.cel",
                        "begin": "\"",
                        "end": "\"",
                        "patterns": [
                            { "name": "constant.character.escape.cel", "match": "\\\\." },
                            { "name": "meta.embedded.expression.cel", "begin": "\\$\\{", "end": "\\}" }
                        ]
                    }
                ]
            },
            "numbers": {
                "patterns": [
                    { "name": "constant.numeric.hex.cel", "match": "\\b0[xX][0-9a-fA-F_]+\\b" },
                    { "name": "constant.numeric.binary.cel", "match": "\\b0[bB][01_]+\\b" },
                    { "name": "constant.numeric.float.cel", "match": "\\b[0-9][0-9_]*\\.[0-9][0-9_]*([eE][+-]?[0-9_]+)?\\b" },
                    { "name": "constant.numeric.integer.cel", "match": "\\b[0-9][0-9_]*\\b" }
                ]
            },
            "atoms": {
                "patterns": [
                    { "name": "constant.other.symbol.atom.cel", "match": ":[a-zA-Z_][a-zA-Z0-9_]*" }
                ]
            },
            "macros": {
                "patterns": [
                    { "name": "entity.name.function.preprocessor.cel", "match": "\\?[A-Za-z_][A-Za-z0-9_:]*" }
                ]
            },
            "keywords": {
                "patterns": [
                    { "name": "keyword.control.cel", "match": format!("\\b({})\\b", control_kw.join("|")) },
                    { "name": "storage.type.cel", "match": format!("\\b({})\\b", storage_kw.join("|")) },
                    { "name": "constant.language.cel", "match": format!("\\b({})\\b", literal_kw.join("|")) },
                    { "name": "keyword.operator.word.cel", "match": format!("\\b({})\\b", operator_kw.join("|")) },
                    { "name": "keyword.other.contextual.cel", "match": format!("\\b({})\\b", CONTEXTUAL_KEYWORDS.join("|")) }
                ]
            },
            "types": {
                "patterns": [
                    { "name": "storage.type.primitive.cel", "match": "\\b(i8|i16|i32|i64|i128|u8|u16|u32|u64|u128|f32|f64|bool|char|void|String|Binary|Atom|Vec|Map|Set|Option|Result|ActorRef|RequestRef|Pid|Port)\\b" },
                    { "name": "entity.name.type.cel", "match": "\\b[A-Z][A-Za-z0-9_]*\\b" }
                ]
            },
            "operators": {
                "patterns": [
                    { "name": "keyword.operator.cel", "match": "(\\|>>|=:=|=/=|\\.\\.=|\\|>|\\|\\||->|=>|::|:=|<<|>>|<-|<=|>=|==|!=|\\.\\.|\\?\\?|\\?=|\\+=|-=|\\*=|/=|%=|[+\\-*/%=<>!&|?])" }
                ]
            }
        }
    });
    serde_json::to_string_pretty(&grammar).unwrap_or_default() + "\n"
}

pub(super) fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return 0;
    }
    let mode = match args {
        [] => "ebnf",
        [flag] if flag == "--ebnf" => "ebnf",
        [flag] if flag == "--json" => "json",
        [flag] if flag == "--textmate" => "textmate",
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    match mode {
        "ebnf" => {
            print!("{}", render_ebnf());
            0
        }
        "textmate" => {
            print!("{}", render_textmate_json());
            0
        }
        "json" => {
            let kws: Vec<String> = LEXER_KEYWORDS.iter().map(|k| format!("\"{k}\"")).collect();
            let ctx: Vec<String> = CONTEXTUAL_KEYWORDS.iter().map(|k| format!("\"{k}\"")).collect();
            println!(
                "{{\"ok\":true,\"command\":\"grammar\",\"keywords\":[{}],\"contextualKeywords\":[{}]}}",
                kws.join(","),
                ctx.join(",")
            );
            0
        }
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grammar_ebnf_and_textmate_include_all_lexer_keywords() {
        let ebnf = render_ebnf();
        let tm = render_textmate_json();
        let parsed: serde_json::Value = serde_json::from_str(&tm).expect("valid TextMate JSON");
        assert_eq!(parsed["scopeName"], "source.cel");
        for kw in LEXER_KEYWORDS {
            assert!(ebnf.contains(kw), "EBNF missing keyword {kw}");
            assert!(tm.contains(kw), "TextMate grammar missing keyword {kw}");
        }
        for kw in CONTEXTUAL_KEYWORDS {
            assert!(ebnf.contains(kw), "EBNF missing contextual keyword {kw}");
            assert!(tm.contains(kw), "TextMate grammar missing contextual keyword {kw}");
        }
        for production in [
            "try_expr        =",
            "catch_clause    =",
            "after_clause    =",
            "defer_stmt      =",
        ] {
            assert!(
                ebnf.contains(production),
                "EBNF missing canonical production `{production}`"
            );
        }
        let op_match = parsed["repository"]["operators"]["patterns"][0]["match"]
            .as_str()
            .expect("operators match regex");
        for required in ["\\|>>", "\\|>", "=:=", "=/=", "\\.\\.=", "\\.\\.", "<-", "\\?\\?", "\\?=", "\\+=", "-=", "\\*=", "/=", "%="] {
            assert!(op_match.contains(required), "TextMate operators regex missing {required}");
        }
        for forbidden in ["&&", "\\+\\+", "--", "^", "~"] {
            assert!(!op_match.contains(forbidden), "TextMate operators regex should not contain {forbidden}");
        }
    }
}
