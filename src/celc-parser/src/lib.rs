//! Recursive-descent .cer AST and Pratt expression parser.
use std::ops::Range;
use std::collections::{HashMap,HashSet};
use celc_lexer::{tokenize,Kind,Token};
pub mod comprehension;
pub mod coalesce;
pub mod bitwise;
pub mod value_builtins;
pub mod bounds;
pub mod type_aliases;
pub mod dead_bindings;
pub mod local_infer;
pub mod narrow;
pub mod native_entry;
pub mod float;
pub mod wide;
mod exports;
mod lc_sugar;
mod lc_sugar_ext;
pub mod ast_walk;
pub mod call_lowering;
pub mod record_lowering;
pub mod ast_budget;
pub mod value_limits;
pub mod ccm_codec;
struct ClauseHeadPattern{
 patterns:Vec<list_patterns::CasePattern>,
 binding:Option<String>,
 alias:bool,
 ty:Option<Type>,
}
mod syntax_sugar;
pub mod formatter;
pub mod legacy_lint;
pub use celc_lexer::MAX_ATOM_BYTES;
pub const TUPLE_TYPE: &str = "__cel_tuple";
pub const FIELD_INDEX_MARKER: &str = "__cel_field_index";
pub const TUPLE_BINDING_PREFIX: &str = "__cel_tuple_binding_";
/// Compatibility name for the shared AST resource budget, not a tuple arity rule.
pub const MAX_TUPLE_FIELDS: usize = ast_budget::MAX_AST_NODES;
/// Guard recursive-descent parsing against native OS thread stack overflow.
const MAX_RECURSIVE_PARSE_DEPTH: usize = 96;
pub const VOID_TYPE: &str = "void";
pub fn tuple_field(arity: usize, index: usize) -> String { format!("__cel_tuple_field_{arity}_{index}") }
pub use bounds::WherePredicate;
mod anonymous;
pub use anonymous::{LAMBDA_CAPTURE,LAMBDA_INPUT,LAMBDA_OUTPUT};
mod bindings;
mod constants;
pub use constants::{constant_name, CONSTANT_PREFIX};
mod macros;
pub use macros::{MacroDefinitions, SourceContext, source_file_name, starts_definition};
pub use receive_selectors::{expand_gen_server_call, expand_supervisor_call, ReplySelectors};
/// Type a GenServer reply after the linker has resolved the callee's module.
pub fn linked_response(reference: Expr, timeout: Expr) -> Expr { receive_selectors::unresolved(0, reference, timeout) }
pub fn resolve_linked_responses(program: &mut Program) -> Result<(), Vec<Diagnostic>> { receive_selectors::resolve(program,None).map(|_|()) }
mod conditionals;
pub mod syntax_boundaries;
pub mod runtime_primitives;
pub use conditionals::{ConditionalError, select_conditionals};
mod traits;
mod tuples;
pub mod list_patterns;
pub mod proc_syntax;
mod receive_selectors;
#[cfg(test)] mod trait_tests;
pub fn is_defer_marker_name(name:&str)->bool{name==lc_sugar_ext::DEFER_MARKER}
pub const RETHROW_INTRINSIC: &str = "__cel_rethrow";
pub const TRY_CLAUSE_INTRINSIC: &str = "__cel_try_clause";
pub fn is_throw_intrinsic_name(name: &str) -> bool {
 matches!(
  name,
  "throw"
   | "exception:throw"
   | "std_exception:throw"
   | "std::exception::throw"
   | "__cel_mod_3_std_9_exception__throw"
   | "__cel_mod_9_exception__throw"
 )
}
pub fn is_raise_intrinsic_name(name: &str) -> bool {
 matches!(
  name,
  "raise"
   | "exception:raise"
   | "std_exception:raise"
   | "std::exception::raise"
   | "__cel_mod_3_std_9_exception__raise"
   | "__cel_mod_9_exception__raise"
 )
}
pub fn is_diverging_exception_intrinsic(name: &str) -> bool {
 is_throw_intrinsic_name(name)
  || is_raise_intrinsic_name(name)
  || matches!(name, RETHROW_INTRINSIC | TRY_CLAUSE_INTRINSIC)
}
pub fn is_default_helper_name(name:&str)->bool{call_lowering::is_default_helper(name)}
pub const DEFAULT_ARITY_MARKER:&str="__cel_default_arity_";
pub fn default_arity_name(name:&str,arity:usize)->String{format!("{name}{DEFAULT_ARITY_MARKER}{arity}")}
pub fn is_anonymous_name(name:&str)->bool{name.starts_with("__cel_lambda_")}
pub fn is_inferred_lambda_type(name:&str)->bool{name==LAMBDA_OUTPUT||name.starts_with(LAMBDA_INPUT)||name.starts_with(LAMBDA_CAPTURE)}
const RECEIVE_BINDING_PREFIX: &str = "__cel_receive_reply_";

/// The legacy receive(ref, schema, timeout) call remains an ordinary call.
/// Both `receive <ref> of ... end` and unified mailbox `receive ... end` open an `end`-delimited block.
pub fn starts_receive_block(tokens: &[Token]) -> bool {
 let [Token { kind: Kind::Ident(name), .. }, rest @ ..] = tokens else { return false };
 name == "receive" && !matches!(rest, [Token { kind: Kind::Symbol("("), .. }, ..])
}

#[derive(Clone,Copy,Debug,PartialEq,Eq,Default)]
pub struct SourceLoc{pub line:u32,pub column:u32,pub start:u32,pub end:u32}
#[derive(Clone,Debug,Default,PartialEq,Eq)]
pub struct FunctionSpans{
 pub file:String,
 pub decl:SourceLoc,
 pub calls:Vec<(String,SourceLoc)>,
 pub statements:Vec<SourceLoc>,
 pub body_statements:Vec<SourceLoc>,
}
/// Handlers in different Actors can share a name and arity.
pub fn actor_handler_span_key(actor:&str,handler:&str)->String{format!("{actor}::{handler}")}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Diagnostic{pub span:Range<usize>,pub message:String}
#[derive(Clone,Debug,Eq)]
pub struct Program{
 pub module:Option<String>,
 /// Explicit dotted module dependencies, resolved only by the
 /// bounded multi-file project linker (never network-loaded).
 pub imports:Vec<String>,
 /// Source aliases retained until the declaring module has been linked.
 pub aliases:Vec<TypeAlias>,
 pub types:Vec<TypeDecl>,
 pub traits:Vec<TraitDecl>,pub impls:Vec<ImplDecl>,
 pub items:Vec<Item>,
 pub spans:std::collections::HashMap<String,FunctionSpans>,
}
impl PartialEq for Program{
 fn eq(&self,other:&Self)->bool{
  self.module==other.module&&self.imports==other.imports&&self.aliases==other.aliases
   &&self.types==other.types&&self.traits==other.traits&&self.impls==other.impls&&self.items==other.items
 }
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct TraitDecl{pub name:String,pub supertraits:Option<String>,pub where_clause:Vec<WherePredicate>,pub associated_types:Vec<AssociatedType>,pub methods:Vec<TraitMethod>}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct AssociatedType{pub name:String,pub bound:Option<String>}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct TraitMethod{pub function:Function,pub has_default:bool}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct ImplDecl{pub trait_name:String,pub for_type:Type,pub type_params:Vec<String>,pub type_bounds:Vec<Option<String>>,pub where_clause:Vec<WherePredicate>,pub associated_types:Vec<Parameter>,pub methods:Vec<Function>}
impl ImplDecl {
 pub fn is_inherent(&self)->bool{self.trait_name.is_empty()}
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum TypeDecl{Struct(StructDecl),Enum(EnumDecl)}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct TypeAlias{pub name:String,pub type_params:Vec<String>,pub target:Type,pub public:bool}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct StructDecl{pub name:String,pub type_params:Vec<String>,pub type_bounds:Vec<Option<String>>,pub where_clause:Vec<WherePredicate>,pub fields:Vec<Parameter>,pub public:bool}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct EnumDecl{pub name:String,pub type_params:Vec<String>,pub type_bounds:Vec<Option<String>>,pub where_clause:Vec<WherePredicate>,pub variants:Vec<EnumVariant>,pub public:bool}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct EnumVariant{pub name:String,pub payload:Option<Type>}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Item{Function(Function),Actor(Actor)}
#[derive(Clone,Debug,PartialEq,Eq,Hash)]
pub struct Type{pub name:String,pub arguments:Vec<Type>}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Parameter{pub name:String,pub ty:Type}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Function{
 pub name:String,pub type_params:Vec<String>,
 /// Canonical trait constraints parallel to type_params, including named
 /// associated equalities. Parameter where predicates normalize here.
 /// None permits
 /// supported concrete values, including Owned/nominal types. Scalar is
 /// i64/u64/bool, Integer is i64/u64 and Bool is bool. Other names are
 /// statically selected traits in the closed compilation unit.
 pub type_bounds:Vec<Option<String>>,pub where_clause:Vec<WherePredicate>,pub is_async:bool,pub public:bool,pub message_id:Option<u32>,
 pub params:Vec<Parameter>,pub output:Option<Type>,pub body:Vec<Statement>,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Actor{
 pub name:String,pub type_params:Vec<String>,pub type_bounds:Vec<Option<String>>,pub where_clause:Vec<WherePredicate>,pub state_version:Option<u32>,
 pub params:Vec<Parameter>,pub state:Vec<StateField>,
 pub handlers:Vec<Function>,pub upgrades:Vec<UpgradeDecl>,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct StateField{pub id:Option<u32>,pub name:String,pub ty:Type,pub initial:Expr}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct UpgradeDecl{pub from:u32,pub to:u32,pub old_parameter:String,pub body:Vec<Statement>}
impl Actor{
 pub fn inherit_member_ids<'a>(&mut self,fields:impl Iterator<Item=(&'a str,u32)>,handlers:impl Iterator<Item=(&'a str,u32)>){
  self.inherit_member_ids_with_floor(fields,handlers,0,0);
 }
 /// Existing names retain their IDs; newly allocated IDs exceed all
 /// previously issued IDs, including members removed by earlier releases.
 pub fn inherit_member_ids_with_floor<'a>(&mut self,fields:impl Iterator<Item=(&'a str,u32)>,handlers:impl Iterator<Item=(&'a str,u32)>,field_floor:u32,handler_floor:u32){
  fn align<'a,'b>(next:impl Iterator<Item=(&'a str,&'a mut Option<u32>)>,previous:impl Iterator<Item=(&'b str,u32)>,floor:u32){
   let previous=previous.collect::<std::collections::BTreeMap<_,_>>();
   let mut next_id=previous.values().copied().max().unwrap_or(0).max(floor);
   for(name,id)in next{
    *id=previous.get(name).copied().or_else(||{next_id=next_id.checked_add(1)?;Some(next_id)});
   }
  }
  align(self.state.iter_mut().map(|field|(field.name.as_str(),&mut field.id)),fields,field_floor);
  align(self.handlers.iter_mut().map(|handler|(handler.name.as_str(),&mut handler.message_id)),handlers,handler_floor);
 }
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Statement{
 Let{name:String,ty:Option<Type>,value:Expr},
 Return(Option<Expr>),Expr(Expr),Block(Vec<Statement>),
 Match{scrutinee:Expr,arms:Vec<MatchArm>},
 If{condition:Expr,then_body:Vec<Statement>,else_body:Vec<Statement>},
 While{condition:Expr,body:Vec<Statement>},
 For{name:String,iterable:Expr,body:Vec<Statement>},
 Break,Continue,
}
#[derive(Clone,Debug,PartialEq,Eq,Hash)]
pub enum Pattern{
 Wildcard,Bool(bool),Integer(i64),UnsignedInteger(u64),Atom(String),
 /// Built-in sum or qualified enum variant, with an optional payload binding.
 Variant{name:String,binding:Option<String>},
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct MatchArm{pub pattern:Pattern,pub body:Vec<Statement>}
/// Canonical syntax sugar encoding: a guaranteed single-arm scoped block.
pub fn unconditional_block<'a>(scrutinee:&Expr,arms:&'a [MatchArm])->Option<&'a [Statement]>{
 if !matches!(scrutinee,Expr::Boolean(true)){return None;}
 match arms{[MatchArm{pattern:Pattern::Wildcard,body}]=>Some(body),_=>None}
}
struct Conditional {
 tests: Vec<(Expr, Vec<Statement>)>,
 fallback: Option<Vec<Statement>>,
}
impl Conditional {
 fn has_value(&self)->bool{
  (self.fallback.is_some()||matches!(self.tests.last(),Some((Expr::Boolean(true),_))))&&
   self.tests.iter().map(|(_,body)|body).chain(&self.fallback)
    .any(|body|matches!(body.last(),Some(Statement::Expr(_))))
 }
 fn into_value(self)->Option<Expr>{
  let mut tests=self.tests.into_iter().rev();
  let mut otherwise=match self.fallback{
   Some(body)=>body,
   None=>match tests.next()?{
    (Expr::Boolean(true),body)=>body,
    _=>return None,
   },
  };
  if let Some((condition,body))=tests.next(){
   let mut result=Parser::if_value(condition,body,otherwise);
   for (condition,body) in tests {
    otherwise=vec![Statement::Expr(result)];
    result=Parser::if_value(condition,body,otherwise);
   }
   Some(result)
  }else{
   Some(Expr::Case{scrutinee:Box::new(Expr::Boolean(true)),
    arms:vec![MatchArm{pattern:Pattern::Wildcard,body:otherwise}]})
  }
 }
 fn into_statement(self)->Statement{
  let mut otherwise=self.fallback.unwrap_or_default();
  if self.tests.is_empty(){return Statement::Block(otherwise);}
  for (condition,then_body) in self.tests.into_iter().rev(){
   otherwise=vec![Statement::If{condition,then_body,else_body:otherwise}];
  }
  if otherwise.len()==1{otherwise.pop().unwrap()}else{Statement::Block(otherwise)}
 }
}
/// Visit the expression roots in a block, including its nested statements.
pub fn block_has_expression(body:&[Statement], test:&impl Fn(&Expr)->bool)->bool{
 body.iter().any(|statement|match statement{
  Statement::Let{value,..}|Statement::Expr(value)=>test(value),
  Statement::Return(value)=>value.as_ref().is_some_and(test),
  Statement::Block(body)=>block_has_expression(body,test),
  Statement::Match{scrutinee,arms}=>test(scrutinee)||arms.iter().any(|arm|block_has_expression(&arm.body,test)),
  Statement::If{condition,then_body,else_body}=>
   test(condition)||block_has_expression(then_body,test)||block_has_expression(else_body,test),
  Statement::While{condition,body}|Statement::For{iterable:condition,body,..}=>test(condition)||block_has_expression(body,test),
  Statement::Break|Statement::Continue=>false,
 })
}
pub fn block_has_return(body:&[Statement])->bool{
 fn embedded(expr:&Expr)->bool{
  match expr{
   Expr::Case{scrutinee,arms}=>embedded(scrutinee)||arms.iter().any(|arm|block_has_return(&arm.body)),
   Expr::Try(t)=>block_has_return(&t.body)
    ||t.of_matcher.as_ref().is_some_and(|(_,e)|embedded(e))
    ||t.catch_matcher.as_ref().is_some_and(|(_,_,e)|embedded(e))
    ||block_has_return(&t.after_body),
   Expr::Typed{expression,..}|Expr::Group(expression)|Expr::Unary{operand:expression,..}|Expr::Field{base:expression,..}=>embedded(expression),
   Expr::Binary{left,right,..}|Expr::Index{base:left,index:right}=>embedded(left)||embedded(right),
   Expr::Call{callee,arguments}=>embedded(callee)||arguments.iter().any(embedded),
   Expr::Array(values)=>values.iter().any(embedded),
   Expr::Record{fields,..}=>fields.iter().any(|(_,value)|embedded(value)),
   Expr::Slice{base,start,end}=>embedded(base)||start.iter().chain(end).any(|bound|embedded(bound)),
   Expr::MapLiteral(_)|Expr::BinaryLiteral(_)|Expr::Comprehension{..}=>comprehension::children(expr).into_iter().any(embedded),
   _=>false,
  }
 }
 body.iter().any(|statement|{
  match statement{
   Statement::Return(_)=>true,
   Statement::Block(body)=>block_has_return(body),
   Statement::While{condition,body}|Statement::For{iterable:condition,body,..}=>embedded(condition)||block_has_return(body),
   Statement::If{condition,then_body,else_body}=>embedded(condition)||block_has_return(then_body)||block_has_return(else_body),
   Statement::Match{scrutinee,arms}=>embedded(scrutinee)||arms.iter().any(|arm|block_has_return(&arm.body)),
   Statement::Let{value,..}|Statement::Expr(value)=>embedded(value),
   Statement::Break|Statement::Continue=>false,
  }
 })
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum ComprehensionOutput{
 List(Box<Expr>),Map{key:Box<Expr>,value:Box<Expr>},Binary(Vec<Expr>),
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Qualifier{
 Generate{name:String,iterable:Expr},
 MapGenerate{key:String,value:String,iterable:Expr},
 BinaryGenerate{name:String,iterable:Expr},Filter(Expr),
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct TryCatchExpr{
 pub body:Vec<Statement>,
 pub of_matcher:Option<(String,Box<Expr>)>,
 pub catch_matcher:Option<(String,bool,Box<Expr>)>,
 pub after_body:Vec<Statement>,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Expr{
 Integer(i64),UnsignedInteger(u64),WideInteger(u128),Float(String),Boolean(bool),String(String),Atom(String),Char(char),Variable(String),
 Case{scrutinee:Box<Expr>,arms:Vec<MatchArm>},
 Try(Box<TryCatchExpr>),
 /// Explicit nominal constructor/Actor specialization, eliminated before HIR.
 Typed{ty:Type,expression:Box<Expr>},
 Unary{operator:String,operand:Box<Expr>},
 Binary{operator:String,left:Box<Expr>,right:Box<Expr>},
 Call{callee:Box<Expr>,arguments:Vec<Expr>},
 Field{base:Box<Expr>,name:String},
 Record{name:String,fields:Vec<(String,Expr)>},
 Array(Vec<Expr>),
 MapLiteral(Vec<(Expr,Expr)>),BinaryLiteral(Vec<Expr>),
 Comprehension{output:ComprehensionOutput,qualifiers:Vec<Qualifier>},
 Index{base:Box<Expr>,index:Box<Expr>},
 Slice{base:Box<Expr>,start:Option<Box<Expr>>,end:Option<Box<Expr>>},
 Group(Box<Expr>),
}
enum Declaration{Item(Item),Type(TypeDecl),Alias(TypeAlias),Trait(TraitDecl),Impl(ImplDecl)}
pub fn starts_type_alias(tokens:&[Token])->bool{
 matches!(tokens,[Token{kind:Kind::Ident(keyword),..},Token{kind:Kind::Ident(_),..},..] if keyword=="type")
}
enum BlockTail{Discard,Value,Return}
pub const CODE_CHANGE_STATE: &str = "__cel_shell_migration_next";
/// Detect block-style `-> ReturnType { ... }` or `-> ReturnType where ...` arrow tails.
pub fn legacy_arrow_tail(tokens:&[Token])->bool{
 let Some(eof)=tokens.last()else{return false;};
 let mut lookahead=Parser::new(tokens.iter().take(512).cloned().chain(std::iter::once(eof.clone())).collect());
 if lookahead.ty().is_err(){return false;}
 if lookahead.at("where"){return true;}
 if !lookahead.at("{"){return false;}
 // Distinguish struct literals (`Point { x: 1 }`, `Point { ..base }`, `Point {} end`)
 // from legacy `-> ReturnType { body }` blocks (which may start with `x: Type = expr;`).
 let after_brace = lookahead.pos + 1;
 let looks_like_struct_start =
  (matches!(lookahead.tokens.get(after_brace), Some(Token{kind:Kind::Ident(_),..}))
   && matches!(lookahead.tokens.get(after_brace + 1), Some(Token{kind:Kind::Symbol(":"),..})))
  || matches!(lookahead.tokens.get(after_brace), Some(Token{kind:Kind::Symbol(".."),..}))
  || (matches!(lookahead.tokens.get(after_brace), Some(Token{kind:Kind::Symbol("}"),..}))
      && matches!(lookahead.tokens.get(after_brace + 1), Some(Token{kind:Kind::Keyword("end") | Kind::Symbol(")" | "," | ";" | "."),..})));
 if looks_like_struct_start {
  let mut depth = 0usize;
  let mut has_block_syntax = false;
  for tok in lookahead.tokens.iter().skip(after_brace) {
   match &tok.kind {
    Kind::Symbol("{" | "(" | "[") => depth += 1,
    Kind::Symbol("}" | ")" | "]") => {
     if depth == 0 { break; }
     depth -= 1;
    }
    Kind::Symbol(";" | "=") if depth == 0 => { has_block_syntax = true; break; }
    Kind::Eof => break,
    _ => {}
   }
  }
  if !has_block_syntax {
   return false;
  }
 }
 true
}
struct LoopFrame{label:Option<String>,flag_var:Option<String>,flag_used:bool,used_outer:Vec<String>}
struct Parser<'a>{tokens:Vec<Token>,pos:usize,diagnostics:Vec<Diagnostic>,lifted:Vec<Function>,type_scope:Vec<(String,Option<String>)>,where_scope:Vec<WherePredicate>,inferred_receives:bool,snippet:bool,
 code_change:bool,constants:std::collections::HashMap<String,Function>,macros:macros::State<'a>,
 aliases:Vec<TypeAlias>,prior_aliases:&'a [TypeAlias],type_lookahead:Option<Vec<(usize,Token)>>,
 current_spans:Option<FunctionSpans>,function_spans:std::collections::HashMap<String,FunctionSpans>,
 struct_defaults:std::collections::HashMap<String,Vec<(String,Option<Expr>)>>,
 fn_defaults:std::collections::HashMap<(String,usize),Vec<Option<Expr>>>,sugar_seq:usize,
 expression_depth:usize,block_depth:usize,loop_stack:Vec<LoopFrame>,codec_impls:Vec<ImplDecl>,
 behaviours:Vec<String>,call_reply_variants:Vec<proc_syntax::CallReplyVariantMeta>,
 defer_cloned_nodes:usize,pattern_cloned_nodes:usize,repeat_nodes:usize,repeat_bytes:usize}
impl Parser<'_>{
 fn new(tokens:Vec<Token>)->Self{
  Self{tokens,pos:0,diagnostics:vec![],lifted:vec![],type_scope:vec![],where_scope:vec![],inferred_receives:false,snippet:false,code_change:false,constants:Default::default(),macros:Default::default(),aliases:vec![],prior_aliases:&[],type_lookahead:None,current_spans:None,function_spans:Default::default(),struct_defaults:Default::default(),fn_defaults:Default::default(),sugar_seq:0,expression_depth:0,block_depth:0,loop_stack:vec![],codec_impls:vec![],behaviours:vec![],call_reply_variants:vec![],defer_cloned_nodes:0,pattern_cloned_nodes:0,repeat_nodes:0,repeat_bytes:0}
 }
 fn source_span(&self,start:usize,end:usize)->Option<SourceLoc>{
  if start<self.macros.source_start||self.macros.line_starts.is_empty(){return None;}
  let idx=self.macros.line_starts.partition_point(|&s|s<=start).saturating_sub(1);
  let line_start=self.macros.line_starts[idx];
  let rel_start=start.saturating_sub(self.macros.source_start);
  let rel_end=end.max(start).saturating_sub(self.macros.source_start);
  Some(SourceLoc{
   line:(idx+1) as u32,
   column:(start.saturating_sub(line_start)+1) as u32,
   start:rel_start as u32,
   end:rel_end as u32,
  })
 }
 fn source_loc(&self,offset:usize)->Option<SourceLoc>{
  self.source_span(offset,offset)
 }
 fn prev_token_end(&self,fallback:usize)->usize{
  if self.pos==0{return fallback;}
  self.tokens.get(self.pos-1).map_or(fallback,|t|t.span.end).max(fallback)
 }
 fn at(&self,s:&str)->bool{
  match &self.current().kind{Kind::Ident(v)=>v==s,Kind::Keyword(v)|Kind::Symbol(v)=>*v==s,_=>false}
 }
 fn current(&self)->&Token{&self.tokens[self.pos.min(self.tokens.len()-1)]}
 fn eof(&self)->bool{matches!(self.current().kind,Kind::Eof)}
 fn advance(&mut self){if !self.eof(){self.pos+=1;}}
 fn eat(&mut self,s:&str)->bool{if self.at(s){self.advance();true}else{false}}
 pub(crate) fn starts_return_statement_at(&self,pos:usize)->bool{
  // Prefix stringification in a return statement has already been expanded.
  matches!(self.tokens.get(pos).map(|t|&t.kind),Some(Kind::Ident(v)) if v=="return")
   &&!matches!(self.tokens.get(pos+1).map(|token|&token.kind),Some(Kind::Symbol("??")))
 }
 fn starts_return_statement(&self)->bool{
  self.starts_return_statement_at(self.pos)
 }
 pub(crate) fn expect_decl_period(&mut self,context:&str)->Result<(),Diagnostic>{
  if self.eat("."){return Ok(());}
  if self.at(";"){
   if Self::is_migrating(){
    let span=self.current().span.clone();
    self.advance();
    self.record_migration_edit(span,".");
    return Ok(());
   }
   return self.fail(format!("expected '.' after {context} (top-level declarations end with '.', not ';')"));
  }
  self.fail(format!("expected '.' after {context}"))
 }
 fn fail<T>(&self,message:impl Into<String>)->Result<T,Diagnostic>{
  Err(Diagnostic{span:self.current().span.clone(),message:message.into()})
 }
 fn expect(&mut self,s:&str)->Result<(),Diagnostic>{
  if self.eat(s){Ok(())}else{self.fail(format!("expected {s}"))}
 }
 /// In a type, consume one closing byte from >> or >= and leave the
 /// remaining token/span for its caller. Expression/binary parsing
 /// continues to see the original operators outside a type context.
 fn type_close(&mut self)->Result<(),Diagnostic>{
  let suffix=match self.current().kind{
   Kind::Symbol(">>")=>">",
   Kind::Symbol(">=")=>"=",
   _=>return self.expect(">"),
  };
  let token=&mut self.tokens[self.pos];
  if let Some(changes)=&mut self.type_lookahead{changes.push((self.pos,token.clone()));}
  token.kind=Kind::Symbol(suffix);
  token.span.start+=1;
  Ok(())
 }
 fn name(&mut self)->Result<String,Diagnostic>{
  if let Kind::Ident(name)=self.current().kind.clone(){
   // Loop control words must not be reused as function, module,
   // variable or pattern binding identifiers.
   if matches!(name.as_str(),"break"|"continue"|"for"|"in"){
    return self.fail("reserved loop control keyword is not an identifier");
   }
   self.advance();Ok(name)
  }else if self.at("select"){self.fail("select is a reserved keyword")}
  else{self.fail("expected identifier")}
 }
 fn qualified_name(&mut self)->Result<String,Diagnostic>{
  let mut name=self.name()?;
  while self.eat("::"){name.push_str("::");name.push_str(&self.name()?);}
  Ok(name)
 }
 fn declared_type_name(&mut self)->Result<String,Diagnostic>{
  let name=self.name()?;
  if narrow::NarrowInt::from_name(&name).is_some()||wide::WideInt::from_name(&name).is_some()||
     float::FloatKind::from_name(&name).is_some()||matches!(name.as_str(),"i64"|"u64"|"bool"|"atom"|"char"|"String"|"string"|
     "Self"|"Heap"|"Text"|"unit"|VOID_TYPE|"Option"|"Result"|"Array"|"Slice"|"Vec"|"Map"|"Binary"){
   return self.fail(format!("cannot redefine built-in type: {name}"));
  }
  Ok(name)
 }
 fn push_codec_impl(&mut self,name:&str,type_params:&[String])->Result<(),Diagnostic>{
  if !type_params.is_empty(){
   return self.fail("codec currently requires a concrete struct or enum (no generic type parameters)");
  }
  let self_ty=Type{name:name.to_owned(),arguments:Vec::new()};
  let mk=|method:&str,builtin:&str,ret:&str|Function{
   name:method.into(),type_params:Vec::new(),type_bounds:Vec::new(),where_clause:Vec::new(),
   is_async:false,public:true,message_id:None,
   params:vec![Parameter{name:"self".into(),ty:self_ty.clone()}],
   output:Some(Type{name:ret.into(),arguments:Vec::new()}),
   body:vec![Statement::Return(Some(Expr::Call{
    callee:Box::new(Expr::Variable(builtin.into())),
    arguments:vec![Expr::Variable("self".into())],
   }))],
  };
  self.codec_impls.push(ImplDecl{
   trait_name:String::new(),for_type:self_ty.clone(),
   type_params:Vec::new(),type_bounds:Vec::new(),where_clause:Vec::new(),
   associated_types:Vec::new(),
   methods:vec![
    mk("to_json","__cel_codec_to_json","String"),
    mk("to_term","__cel_codec_to_term","Binary"),
   ],
  });
  Ok(())
 }
 fn struct_decl(&mut self,public:bool)->Result<StructDecl,Diagnostic>{
  let name=self.declared_type_name()?;
  let (type_params,mut type_bounds)=self.generic_params()?;
  let where_clause=self.where_clause(&type_params,&mut type_bounds)?;
  let has_codec=self.eat("codec");
  if has_codec{self.push_codec_impl(&name,&type_params)?;}
  self.expect("{")?;
  let mut fields=Vec::new();let mut defaults=Vec::new();let mut seen=HashSet::new();
  while !self.at("}")&&!self.eof(){
   
   let field_name=self.name()?;
   if !seen.insert(field_name.clone()){
    return self.fail(format!("duplicate struct field: {field_name}"));
   }
   self.expect(":")?;
   let field_ty=self.ty()?;
   let default_expr=if self.eat("="){Some(self.expression(0)?)}else{None};
   defaults.push((field_name.clone(),default_expr));
   fields.push(Parameter{name:field_name,ty:field_ty});
   if !self.eat(","){break;}
  }
  self.expect("}")?;
  if fields.is_empty(){
   let unit="__cel_unit".to_owned();
   fields.push(Parameter{name:unit.clone(),ty:Type{name:"bool".into(),arguments:Vec::new()}});
   defaults.push((unit,Some(Expr::Boolean(false))));
  }
  self.struct_defaults.insert(name.clone(),defaults);
  Ok(StructDecl{name,type_params,type_bounds,where_clause,fields,public})
 }
 fn enum_decl(&mut self,public:bool)->Result<EnumDecl,Diagnostic>{
  let name=self.declared_type_name()?;
  let (type_params,mut type_bounds)=self.generic_params()?;
  let where_clause=self.where_clause(&type_params,&mut type_bounds)?;
  let has_codec=self.eat("codec");
  if has_codec{self.push_codec_impl(&name,&type_params)?;}
  self.expect("{")?;
  let mut variants=Vec::new();let mut seen=HashSet::new();
  while !self.at("}")&&!self.eof(){
   let vname=self.name()?;
   if !seen.insert(vname.clone()){
    return self.fail(format!("duplicate enum variant: {vname}"));
   }
   let payload=if self.eat("("){
    let ty=if self.at(")"){None}else{Some(self.ty()?)};
    self.expect(")")?;ty
   }else{None};
   if self.eat("->"){
    let reply_ty=self.ty()?;
    self.call_reply_variants.push(proc_syntax::CallReplyVariantMeta{
     enum_name:name.clone(),
     variant_index:variants.len(),
     variant_name:vname.clone(),
     reply_ty,
    });
   }
   variants.push(EnumVariant{name:vname,payload});
   if !self.eat(","){break;}
  }
  self.expect("}")?;
  if variants.is_empty(){return self.fail("enum requires at least one variant");}
  Ok(EnumDecl{name,type_params,type_bounds,where_clause,variants,public})
 }
 fn integer(&mut self)->Result<u32,Diagnostic>{
  if let Kind::Integer(value)=self.current().kind{
   let n=u32::try_from(value).map_err(|_|Diagnostic{
    span:self.current().span.clone(),message:"expected non-negative u32".into()})?;
   self.advance();Ok(n)
  }else{self.fail("expected integer")}
 }
 /// Bounded recursion keeps malformed deeply nested type expressions
 /// from exhausting the compiler's call stack during parsing.
 fn ty(&mut self)->Result<Type,Diagnostic>{
  self.ty_bounded(0)
 }
 fn return_type(&mut self)->Result<Option<Type>,Diagnostic>{
  if !self.eat("->"){return Ok(None);}
  self.output_type()
 }
 fn output_type(&mut self)->Result<Option<Type>,Diagnostic>{
  let span=self.current().span.clone();
  let ty=self.ty()?;
  if ty.name!=VOID_TYPE{return Ok(Some(ty));}
  if !ty.arguments.is_empty(){
   return Err(Diagnostic{span,message:"void takes no type arguments".into()});
  }
  Ok(None)
 }
 fn array_length(&mut self)->Result<Type,Diagnostic>{
  let length=match &self.current().kind{
   Kind::Integer(length)=>Some(i128::from(*length)),
   Kind::UnsignedInteger(length)=>Some(i128::from(*length)),
   Kind::TypedInteger{value,..}=>i128::try_from(*value).ok(),
   Kind::Ident(name)=>self.constants.get(name).and_then(|function|match function.body.as_slice(){
    [Statement::Return(Some(value))]=>narrow::integer_literal(value),
    _=>None,
   }),
   _=>None,
  };
  let Some(length)=length.and_then(|value|usize::try_from(value).ok()).filter(|&n|n<=isize::MAX as usize)else{return self.fail("array length must be a nonnegative compile-time integer representable in the address space");};
  self.advance();Ok(Type{name:length.to_string(),arguments:Vec::new()})
 }
 fn ty_bounded(&mut self,depth:usize)->Result<Type,Diagnostic>{
  let max_type_depth=value_limits::max_type_depth().unwrap_or(value_limits::DEFAULT_MAX_TYPE_DEPTH);
  const MAX_TYPE_ARGUMENTS:usize=ast_budget::MAX_AST_NODES;
  if depth>=max_type_depth{
   return self.fail(format!("type nesting exceeds configured depth budget ({max_type_depth})"));
  }
  if self.eat("{"){return self.tuple_type(depth);}
  if self.eat("["){
   let element=self.ty_bounded(depth+1)?;
   let result=if self.eat(";"){
    Type{name:"Array".into(),arguments:vec![element,self.array_length()?]}
   }else{Type{name:"Slice".into(),arguments:vec![element]}};
   self.expect("]")?;
   return Ok(result);
  }
  let name=self.qualified_name()?;
  let name=if self.code_change&&name=="State"{CODE_CHANGE_STATE.into()}else{name};
  let mut arguments=Vec::new();
  if self.eat("<"){
   if name=="Array"{
    let element=self.ty_bounded(depth+1)?;
    self.expect(",")?;
    let length=self.array_length()?;
    self.type_close()?;
    return Ok(Type{name,arguments:vec![element,length]});
   }
   if self.at(">"){return self.fail("generic type requires at least one argument");}
   loop{
    if arguments.len()>=MAX_TYPE_ARGUMENTS{
     return self.fail("too many generic type arguments (maximum 32)");
    }
    arguments.push(self.ty_bounded(depth+1)?);
    if !self.eat(","){break;}
   }
   self.type_close()?;
  }
  Ok(Type{name,arguments})
 }
 fn params(&mut self)->Result<Vec<Parameter>,Diagnostic>{
  self.params_with_receiver(false)
 }
 fn params_with_receiver(&mut self,inherent:bool)->Result<Vec<Parameter>,Diagnostic>{
  let (params,_)=self.params_with_defaults(inherent,false)?;
  Ok(params)
 }
 fn params_with_defaults(&mut self,inherent:bool,allow_defaults:bool)->Result<(Vec<Parameter>,Vec<Option<Expr>>),Diagnostic>{
  self.expect("(")?;let mut out=Vec::new();let mut defaults=Vec::new();
  let mut seen=std::collections::HashSet::new();
  let mut seen_default=false;
  while !self.at(")"){
   let name=self.binding_name()?;
   if !seen.insert(name.clone()){
    return self.fail(format!("duplicate parameter name: {name}"));
   }
   
   let ty=if inherent&&out.is_empty()&&name=="self"&&!self.at(":"){
    Type{name:"Self".into(),arguments:vec![]}
   }else{self.expect(":")?;self.ty()?};
   let def=if allow_defaults&&self.eat("="){
    seen_default=true;
    Some(self.expression(0)?)
   }else{
    if seen_default{return self.fail("parameter without default cannot follow parameter with default");}
    None
   };
   out.push(Parameter{name,ty});defaults.push(def);
   if !self.eat(","){break;}
  }
  self.expect(")")?;Ok((out,defaults))
 }
 fn binding_name(&mut self)->Result<String,Diagnostic>{
  let name=self.name()?;
  self.check_binding_name(&name)?;
  Ok(name)
 }
 fn check_binding_name(&self,name:&str)->Result<(),Diagnostic>{
  if self.constants.contains_key(name){return self.fail(format!("binding {name} conflicts with a constant"));}
  Ok(())
 }
 pub(crate) fn is_migrating()->bool{
  MIGRATE_EDITS.with(|cell|cell.borrow().is_some())
 }
 pub(crate) fn record_migration_edit(&self,span:std::ops::Range<usize>,replacement:impl Into<String>){
  if self.macros.expanding()||self.macros.has_spellings()||span.start<self.macros.source_start{return;}
  if span.start>span.end||span.end>self.macros.source.len(){return;}
  let start=span.start-self.macros.source_start;
  let end=span.end.saturating_sub(self.macros.source_start);
  let rep=replacement.into();
  MIGRATE_EDITS.with(|cell|{
   if let Some(edits)=cell.borrow_mut().as_mut(){edits.push((start..end,rep));}
  });
 }
 pub(crate) fn eat_migrated_keyword(&mut self,kw:&str)->bool{
  if !Self::is_migrating()||!self.at(kw){return false;}
  let start=self.current().span.start;
  let mut end=self.current().span.end;
  self.advance();
  let bytes=self.macros.source.as_bytes();
  let limit=self.current().span.start.min(bytes.len());
  while end<limit&&matches!(bytes[end],b' '|b'\t'){end+=1;}
  self.record_migration_edit(start..end,"");
  true
 }
 fn token_matches(tok:&Token,s:&str)->bool{
  match &tok.kind{Kind::Ident(v)=>v==s,Kind::Keyword(v)|Kind::Symbol(v)=>*v==s,_=>false}
 }
 fn only_semis_before(&self,close:&str)->bool{
  let mut idx=self.pos;
  let mut saw=false;
  while let Some(tok)=self.tokens.get(idx){
   if matches!(tok.kind,Kind::Symbol(";")){saw=true;idx+=1;}
   else{return saw&&Self::token_matches(tok,close);}
  }
  false
 }
 pub(crate) fn eat_migrated_trailing_semi_before(&mut self,close:&str){
  if !Self::is_migrating()||!self.only_semis_before(close){return;}
  let start=self.current().span.start;
  let mut end=self.current().span.end;
  self.advance();
  while self.at(";"){
   end=self.current().span.end;
   self.advance();
  }
  self.record_migration_edit(start..end,"");
 }
 fn has_if_expression_suffix(&self)->bool{
  let dot_field=matches!(&self.tokens[self.pos..],[
   Token{kind:Kind::Symbol("."),span:dot},Token{kind:Kind::Ident(_),span:field},..
  ]if dot.end==field.start);
  dot_field||matches!(self.current().kind,Kind::Symbol(
   "?"|"??"|"("|"["|"="|"+="|"-="|"*="|"/="|"%="|"!"|"=="|"!="|"<"|"<="|">"|">="|"+"|"-"|"*"|"/"|"%"|"|>"|"|>>"
  )|Kind::Keyword("andalso"|"orelse"|"band"|"bor"|"bxor"|"bsl"|"bsr"))
 }
 fn parse_inline_return(&mut self)->Result<Statement,Diagnostic>{
  self.advance();
  let no_value=self.at(",")||self.at(";")||self.at("end")||self.at("after")||self.at("}")||self.at(".")||self.at(")");
  let value=if no_value{None}else{Some(self.expression(0)?)};
  Ok(match value{
   Some(Expr::Case{scrutinee,arms})=>Self::lower_case(*scrutinee,arms,true),
   other=>Statement::Return(other),
  })
 }
 pub(crate) fn comma_brace_block(&mut self)->Result<Vec<Statement>,Diagnostic>{
  self.comma_brace_block_tail(BlockTail::Discard)
 }
 pub(crate) fn comma_brace_block_tail(&mut self,tail:BlockTail)->Result<Vec<Statement>,Diagnostic>{
  if self.block_depth>=MAX_RECURSIVE_PARSE_DEPTH{return self.fail(format!("block nesting exceeds {MAX_RECURSIVE_PARSE_DEPTH}"));}
  self.expect("{")?;
  if self.eat("}"){return Ok(Vec::new());}
  self.block_depth+=1;
  let result=self.arrow_body("}",tail);
  self.block_depth-=1;
  result
 }
 pub(crate) fn migrating_brace_to_begin_block(&mut self,tail:BlockTail)->Result<Vec<Statement>,Diagnostic>{
  if self.block_depth>=MAX_RECURSIVE_PARSE_DEPTH{return self.fail(format!("block nesting exceeds {MAX_RECURSIVE_PARSE_DEPTH}"));}
  let open_span=self.current().span.clone();
  self.expect("{")?;
  if self.at("}"){
   let close_span=self.current().span.clone();
   self.advance();
   self.record_migration_edit(open_span,"begin");
   self.record_migration_edit(close_span," end");
   return Ok(Vec::new());
  }
  let need_trail_space=open_span.end==self.current().span.start;
  self.record_migration_edit(open_span,if need_trail_space{"begin "}else{"begin"});
  self.block_depth+=1;
  let res=self.arrow_body("}",tail);
  self.block_depth-=1;
  let body=res?;
  let close_end=self.prev_token_end(0);
  let close_span=(close_end-1)..close_end;
  let need_lead_space=close_span.start>self.macros.source_start&&!self.macros.source.as_bytes()[close_span.start-1].is_ascii_whitespace();
  self.record_migration_edit(close_span,if need_lead_space{" end"}else{"end"});
  Ok(body)
 }
 pub(crate) fn migrating_function_block_body(&mut self,tail:BlockTail,target_close:&str)->Result<Vec<Statement>,Diagnostic>{
  if self.at("begin"){
   return self.fail("function bodies use Erlang arrow syntax `name(args): Ret -> body.`");
  }
  if self.block_depth>=MAX_RECURSIVE_PARSE_DEPTH{return self.fail(format!("block nesting exceeds {MAX_RECURSIVE_PARSE_DEPTH}"));}
  let open_span=self.current().span.clone();
  self.expect("{")?;
  let need_lead_space=open_span.start>self.macros.source_start&&!self.macros.source.as_bytes()[open_span.start-1].is_ascii_whitespace();
  if self.at("}"){
   let close_span=self.current().span.clone();
   self.advance();
   self.record_migration_edit(open_span,if need_lead_space{" -> {"}else{"-> {"});
   self.record_migration_edit(close_span,if target_close=="end"{"} end"}else{"}."});
   return Ok(vec![Statement::Block(Vec::new())]);
  }
  let need_trail_space=open_span.end==self.current().span.start;
  let open_rep=match (need_lead_space,need_trail_space){
   (true,true)=>" -> ",
   (true,false)=>" ->",
   (false,true)=>"-> ",
   (false,false)=>"->",
  };
  self.record_migration_edit(open_span,open_rep);
  let res=self.arrow_body("}",tail);
  let body=res?;
  let close_end=self.prev_token_end(0);
  let close_span=(close_end-1)..close_end;
  if target_close=="end"{
   let need_end_space=close_span.start>self.macros.source_start&&!self.macros.source.as_bytes()[close_span.start-1].is_ascii_whitespace();
   self.record_migration_edit(close_span,if need_end_space{" end"}else{"end"});
  }else{
   self.record_migration_edit(close_span,".");
  }
  Ok(body)
 }
 fn loop_body(&mut self)->Result<Vec<Statement>,Diagnostic>{
  if self.at("begin"){self.block()}else{self.comma_brace_block()}
 }
 fn block(&mut self)->Result<Vec<Statement>,Diagnostic>{
  self.block_tail(BlockTail::Discard)
 }
 fn block_tail(&mut self,tail:BlockTail)->Result<Vec<Statement>,Diagnostic>{
  if self.block_depth>=MAX_RECURSIVE_PARSE_DEPTH{return self.fail(format!("block nesting exceeds {MAX_RECURSIVE_PARSE_DEPTH}"));}
  if self.eat("begin"){
   if self.eat("end"){return Ok(Vec::new());}
   self.block_depth+=1;
   let result=self.arrow_body("end",tail);
   self.block_depth-=1;
   return result;
  }
  if Self::is_migrating()&&self.at("{")&&!self.is_brace_statement_block_without_semis(self.pos){
   return self.migrating_brace_to_begin_block(tail);
  }
  self.comma_brace_block_tail(tail)
 }
 fn generic_params(&mut self)->Result<(Vec<String>,Vec<Option<String>>),Diagnostic>{
  let mut names=Vec::new();let mut bounds=Vec::new();
  if self.eat("<"){
   if self.at(">"){return self.fail("generic declaration requires type parameters");}
   loop{let name=self.name()?;if name=="Self"||names.contains(&name){return self.fail("duplicate or reserved generic type parameter");}
    names.push(name);bounds.push(if self.eat(":"){Some(self.trait_bounds()?)}else{None});
    if !self.eat(","){break;}
   }self.type_close()?;
  }Ok((names,bounds))
 }
 fn function(&mut self,public:bool,async_flag:bool,actor:Option<&str>)->Result<Function,Diagnostic>{
  self.function_with_receiver(public,async_flag,actor,false,actor.is_none())
 }
 fn function_with_receiver(&mut self,public:bool,async_flag:bool,actor:Option<&str>,inherent:bool,allow_defaults:bool)->Result<Function,Diagnostic>{
  let on=actor.is_some();
  if on&&self.at("@"){return self.fail("Actor Handler IDs are assigned by the compiler");}
  let named_source=self.current().span.start>=self.macros.source_start;
  let decl_span=self.current().span.clone();
  let decl_loc=self.source_span(decl_span.start,decl_span.end).unwrap_or_default();
  let name=self.name()?;
  let mut type_params=Vec::new();
  let mut type_bounds=Vec::new();
  if self.eat("<"){
   if on{return self.fail("generic Actor handlers are not yet supported");}
   if self.at(">") {return self.fail("generic declaration requires type parameters");}
   loop{
    let parameter=self.name()?;
    if parameter=="Self"{return self.fail("Self is reserved for trait methods");}
    if type_params.iter().any(|p|p==&parameter){
     return self.fail("duplicate generic type parameter");
    }
    type_params.push(parameter);
    let bound=if self.eat(":"){Some(self.trait_bounds()?)}else{None};
    type_bounds.push(bound);
    if !self.eat(","){break;}
   }
   self.expect(">")?;
  }
  if !on&&!inherent&&self.at("(")&&self.starts_clause_pattern(){
   let previous=self.type_scope.clone();
   self.type_scope.extend(type_params.iter().cloned().zip(type_bounds.iter().cloned()));
   let result=self.multi_clause_function(name,public,async_flag,named_source,decl_loc,(type_params,type_bounds));
   self.type_scope=previous;
   return result;
  }
  let (params,param_defaults)=if self.at("("){self.params_with_defaults(inherent,allow_defaults)?}else if on{(Vec::new(),Vec::new())}
   else{return self.fail("expected function parameters");};
  if allow_defaults&&param_defaults.iter().any(|d|d.is_some()){
   self.fn_defaults.insert((name.clone(),params.len()),param_defaults);
  }
  let sig_after_params_end=self.prev_token_end(decl_span.start);
  let colon=self.eat(":");
  let legacy_ret_arrow=!colon&&self.at("->")&&self.legacy_function_arrow();
  if !Self::is_migrating()&&!colon&&(legacy_ret_arrow||self.at("{")||self.at("begin")){
   return self.fail("function declarations use Erlang arrow syntax: `name(params): Ret -> body.`");
  }
  let arrow_body=colon||(self.at("->")&&!legacy_ret_arrow);
  let output=if colon{
   self.output_type()?
  }else if arrow_body{
   None
  }else if Self::is_migrating()&&self.at("->"){
   let arrow_span=self.current().span.clone();
   let out=self.return_type()?;
   self.record_migration_edit(sig_after_params_end..arrow_span.end,":");
   out
  }else{
   None
  };
  let where_clause=self.where_clause(&type_params,&mut type_bounds)?;
  let arrow_body=arrow_body||self.at("->");
  if !Self::is_migrating()&&!arrow_body{
   return self.fail("function declarations use Erlang arrow syntax: `name(params): Ret -> body.`");
  }
  let previous=self.type_scope.clone();
  if on&&!where_clause.is_empty(){return self.fail("Actor handlers inherit Actor where constraints");}
  self.type_scope.extend(type_params.iter().cloned().zip(type_bounds.iter().cloned()));
  let previous_where=self.where_scope.clone();self.where_scope.extend(where_clause.clone());
  let tail=if output.is_some(){BlockTail::Return}
   else if self.snippet&&!on{BlockTail::Value}
   else{BlockTail::Discard};
  let previous_function=std::mem::replace(&mut self.macros.function,named_source.then(||(name.clone(),params.len())));
  let previous_spans=self.current_spans.replace(FunctionSpans{
   file:self.macros.file.to_owned(),decl:decl_loc,calls:Vec::new(),statements:Vec::new(),body_statements:Vec::new(),
  });
  let body=if self.at("->"){
   self.expect("->").and_then(|()|self.arrow_body(".",tail))
  }else{
   self.migrating_function_block_body(tail,".")
  };
  let finished_spans=std::mem::replace(&mut self.current_spans,previous_spans);
  self.macros.function=previous_function;
  self.type_scope=previous;self.where_scope=previous_where;let body=body?;
  if let Some(spans)=finished_spans{
   if let Some(owner)=actor{self.function_spans.insert(actor_handler_span_key(owner,&name),spans);}
   else{
    self.function_spans.insert(format!("{}__cel_arity_{}",name,params.len()),spans.clone());
    self.function_spans.entry(name.clone()).or_insert(spans);
   }
  }
  Ok(Function{name,type_params,type_bounds,where_clause,is_async:async_flag,public,message_id:None,params,output,body})
 }
 fn legacy_function_arrow(&self)->bool{
  legacy_arrow_tail(&self.tokens[self.pos+1..])
 }
 /// Detect an Erlang-style function head whose first argument is a literal or
 /// wildcard pattern: `get(1) -> ...; get(100) -> ...; get(_) -> None.`
 fn starts_clause_pattern(&self)->bool{
  // AUD-10: Scan every top-level comma-separated parameter inside `(...)`, not just the first.
  let mut idx=self.pos+1;
  let mut depth=0usize;
  let mut at_param_start=true;
  let mut names=HashSet::new();
  let mut wildcard=false;
  while let Some(tok)=self.tokens.get(idx){
   if depth==0&&at_param_start{
    let is_pat=match &tok.kind{
     Kind::Integer(_)|Kind::UnsignedInteger(_)|Kind::WideInteger(_)|Kind::TypedInteger{..}|Kind::Atom(_)|Kind::Char(_)|Kind::String(_)=>true,
     Kind::Symbol(s) if *s=="-" => matches!(self.tokens.get(idx+1).map(|t|&t.kind),Some(Kind::Integer(_)|Kind::UnsignedInteger(_)|Kind::WideInteger(_)|Kind::TypedInteger{..})),
     Kind::Keyword(k) if *k=="true"||*k=="false" => true,
     Kind::Ident(id) if id=="_"=>{wildcard=true;false},
     Kind::Ident(id) if matches!(id.as_str(),"true"|"false"|"Some"|"None"|"Ok"|"Err") => true,
     Kind::Ident(n) => !names.insert(n.as_str())||matches!(self.tokens.get(idx+1).map(|t|&t.kind),Some(Kind::Symbol("::"|"{"|"@"))),
     Kind::Symbol("["|"{"|"#"|"<<"|"^")=>true,
     _=>false,
    };
    if is_pat{return true;}
    at_param_start=false;
   }
   match tok.kind{
    Kind::Symbol("(")|Kind::Symbol("[")|Kind::Symbol("{")|Kind::Symbol("<")=>{depth+=1;}
    Kind::Symbol(")") if depth==0=>{
     let colon=matches!(self.tokens.get(idx+1).map(|t|&t.kind),Some(Kind::Symbol(":")));
     for (offset,next) in self.tokens[idx+1..].iter().enumerate(){
      match &next.kind{
       Kind::Keyword("when")=>return true,
       Kind::Symbol("->")=>return wildcard&&(colon||!legacy_arrow_tail(&self.tokens[idx+offset+2..])),
       Kind::Symbol("{"|"."|";"|"=")|Kind::Keyword("begin")|Kind::Eof=>break,
       _=>{}
      }
     }
     break;
    }
    Kind::Symbol(">>")=>{depth=depth.saturating_sub(2);}
    Kind::Symbol(")")|Kind::Symbol("]")|Kind::Symbol("}")|Kind::Symbol(">")=>{
     if depth==0{break;}
     depth-=1;
    }
    Kind::Symbol(",") if depth==0=>{at_param_start=true;}
    Kind::Eof=>break,
    _=>{}
   }
   idx+=1;
  }
  false
 }
 fn clause_head_patterns(&mut self)->Result<Vec<ClauseHeadPattern>,Diagnostic>{
  use list_patterns::CasePattern;
  self.expect("(")?;
  let mut items=Vec::new();
  while !self.at(")"){
   
   let bare=matches!(&self.current().kind,Kind::Ident(n) if !matches!(n.as_str(),"true"|"false"|"Some"|"None"|"Ok"|"Err"))
    &&matches!(self.tokens.get(self.pos+1).map(|t|&t.kind),Some(Kind::Symbol(":"|")"|",")));
   let (mut patterns,binding,alias)=if bare{
    let name=self.binding_name()?;
    (vec![CasePattern::Ordinary(Pattern::Wildcard)],(name!="_").then_some(name),false)
   }else{
    let (pattern,binding)=self.case_pattern_with_alias()?;
    (vec![pattern],binding,true)
   };
   while self.eat("|"){
    patterns.push(self.case_pattern()?);
   }
   if patterns.len()>1{
    let expected=patterns[0].binding_names(binding.as_deref());
    if patterns.iter().skip(1).any(|p|p.binding_names(binding.as_deref())!=expected){
     return self.fail("function-head pattern alternatives must bind identical names");
    }
   }
   let ty=if self.eat(":"){Some(self.ty()?)}else{None};
   items.push(ClauseHeadPattern{patterns,binding,alias,ty});
   if !self.eat(","){break;}
  }
  self.expect(")")?;
  if items.is_empty(){return self.fail("multi-clause function requires at least one parameter");}
  Ok(items)
 }
 fn multi_clause_function(
  &mut self,name:String,public:bool,async_flag:bool,named_source:bool,decl_loc:SourceLoc,
  generics:(Vec<String>,Vec<Option<String>>),
 )->Result<Function,Diagnostic>{
  let (type_params,mut type_bounds)=generics;
  let mut where_clause=Vec::new();
  let previous_where=self.where_scope.clone();
  struct RawClause{
   patterns:Vec<(Pattern,Option<String>)>,
   heads:Vec<ClauseHeadPattern>,
   guard:Option<Expr>,
   body:Vec<Statement>,
  }
  let mut clauses:Vec<RawClause>=Vec::new();
  let mut output:Option<Option<Type>>=None;
  let mut param_tys:Vec<Option<Type>>=Vec::new();
  let mut arity:Option<usize>=None;
  let previous_function=std::mem::replace(&mut self.macros.function,named_source.then(||(name.clone(),1)));
  let previous_spans=self.current_spans.replace(FunctionSpans{
   file:self.macros.file.to_owned(),decl:decl_loc,calls:Vec::new(),statements:Vec::new(),body_statements:Vec::new(),
  });
  let res:Result<(),Diagnostic>=(||{
   loop{
    let mut head=self.clause_head_patterns()?;
    if let Some(expected)=arity{
     if head.len()!=expected{
      return self.fail("clause parameter count does not match earlier clause");
     }
    }else{
     arity=Some(head.len());
     param_tys.resize(head.len(),None);
    }
    if named_source{self.macros.function=Some((name.clone(),head.len()));}
    let mut patterns=Vec::with_capacity(head.len());
    for (idx,entry) in head.iter_mut().enumerate(){
     if let Some(t)=entry.ty.take(){
      if let Some(prev)=&param_tys[idx]{
       if prev!=&t{
        return self.fail("clause parameter type does not match earlier clause");
       }
      }else{
       param_tys[idx]=Some(t);
      }
     }
     let simple=entry.patterns.first().and_then(list_patterns::CasePattern::shallow_head).unwrap_or(Pattern::Wildcard);
     patterns.push((simple,entry.binding.clone()));
    }
    if self.eat(":"){
     let out=self.output_type()?;
     if let Some(prev)=&output{
      if prev!=&out{
       return self.fail("clause return type does not match earlier clause");
      }
     }else if !clauses.is_empty(){
      return self.fail("clause return type does not match earlier clause");
     }else{
      output=Some(out);
     }
    }
    if self.at("where"){
     if !clauses.is_empty(){return self.fail("declare function-head where constraints on the first clause");}
     where_clause=self.where_clause(&type_params,&mut type_bounds)?;
     for (name,bound) in type_params.iter().zip(&type_bounds){
      if let Some((_,slot))=self.type_scope.iter_mut().rev().find(|(n,_)|n==name){slot.clone_from(bound);}
     }
     self.where_scope.extend(where_clause.clone());
    }
    let guard=if self.eat("when"){Some(self.expression(0)?)}else{None};
    self.expect("->")?;
    let mut body=Vec::new();
    loop{
     if self.starts_pattern_assignment(){body.extend(self.pattern_bindings()?);}
     else if self.starts_defer_statement(){body.push(self.parse_defer_arrow()?);}
     else if self.starts_return_statement(){
      self.advance();
      let value=if self.at(",")||self.at(";")||self.at("."){None}else{Some(self.expression(0)?)};
      body.push(Statement::Return(value));
     }else if self.at("while")||self.at("for")||self.at("begin"){
      body.push(self.statement()?);
     }else if self.eat("break"){body.push(self.parse_loop_jump(true,false)?);}
     else if self.eat("continue"){body.push(self.parse_loop_jump(false,false)?);}
     else if self.at("if"){
      let conditional=self.conditional()?;
      if conditional.has_value(){body.push(Statement::Expr(self.expression_tail(conditional.into_value().unwrap(),0,false)?));}
      else{body.push(conditional.into_statement());}
     }else{body.push(Statement::Expr(self.expression(0)?));}
     if self.eat(","){
      if self.at(";")||self.at("."){
       return self.fail("unexpected trailing ',' at end of function clause");
      }
      continue;
     }
     break;
    }
    clauses.push(RawClause{patterns,heads:head,guard,body});
    if self.eat(";"){
     let next_name=self.name()?;
     if next_name!=name{
      return self.fail(format!("clause function name '{next_name}' does not match '{name}'"));
     }
     continue;
    }
    self.expect(".")?;
    break;
   }
   Ok(())
  })();
  let finished_spans=std::mem::replace(&mut self.current_spans,previous_spans);
  self.macros.function=previous_function;
  self.where_scope=previous_where;
  res?;
  let arity=arity.unwrap_or(1);
  let resolved_output=output.flatten();
  if resolved_output.is_some(){
   for clause in &mut clauses{
    if matches!(clause.body.last(),Some(Statement::Expr(_)))&&clause.body.last().is_some_and(|s|!Self::is_defer_marker(s)){
     let Some(Statement::Expr(value))=clause.body.pop()else{unreachable!()};
     clause.body.push(Statement::Return(Some(value)));
    }
   }
  }
  if let Some(spans)=finished_spans{self.function_spans.insert(format!("{name}__cel_arity_{arity}"),spans.clone());self.function_spans.entry(name.clone()).or_insert(spans);}
  let param_names:Vec<String>=if arity==1{
   vec![String::from("__cel_clause_arg")]
  }else{
   (0..arity).map(|i|format!("__cel_clause_arg_{i}")).collect()
  };
  let params:Vec<Parameter>=param_names.iter().enumerate().map(|(idx,pname)|{
   let ty=param_tys[idx].clone().unwrap_or_else(||{
    let first_kind=clauses.iter().find_map(|c|c.heads[idx].patterns.first().and_then(list_patterns::CasePattern::head_literal_type).or_else(||match &c.patterns[idx].0{
     Pattern::Integer(_)=>Some("i64"),
     Pattern::UnsignedInteger(_)=>Some("u64"),
     Pattern::Bool(_)=>Some("bool"),
     Pattern::Atom(_)=>Some("atom"),
     _=>None,
    })).unwrap_or("i64");
    Type{name:first_kind.into(),arguments:Vec::new()}
   });
   Parameter{name:pname.clone(),ty}
  }).collect();

  // Reuse the existing complete case-pattern compiler for structural heads,
  // alternatives, aliases and repeated cross-argument bindings. Retain the
  // scalar fast paths below for ordinary literal configuration tables.
  let complex=clauses.iter().any(|c|{
   let mut seen=HashSet::new();
   c.heads.iter().any(|h|{
    let repeated=h.binding.as_ref().is_some_and(|n|!seen.insert(n.as_str()));
    let nested=h.patterns.iter().any(|p|p.shallow_head().is_none());
    let variant=h.patterns.first().and_then(list_patterns::CasePattern::shallow_head).is_some_and(|p|matches!(p,Pattern::Variant{..}));
    repeated||nested||h.patterns.len()>1||(h.alias&&h.binding.is_some())||(variant&&(arity>1||c.guard.is_some()))
   })
  });
  if complex{
   use list_patterns::{CaseArm,CasePattern,FunctionRow};
   let id=self.binding_id();
   let mut arms=Vec::new();
   let mut rows=Vec::new();
   let preserve_subject=arity==1&&clauses.iter().any(|c|c.heads[0].binding.is_some());
   for clause in clauses{
    let count=clause.heads.iter().try_fold(1usize,|acc,head|acc.checked_mul(head.patterns.len()))
     .ok_or_else(||Diagnostic{span:0..0,message:"complex function clause expansion overflows".into()})?;
    self.charge_pattern_expansion(&clause.body,clause.guard.as_ref(),count)?;
    let mut combinations:Vec<Vec<CasePattern>>=Vec::with_capacity(count);
    combinations.push(Vec::new());
    for head in &clause.heads{
     let mut next=Vec::with_capacity(combinations.len()*head.patterns.len());
     for prefix in combinations{
      for p in &head.patterns{
       let mut row=prefix.clone();row.push(p.clone());next.push(row);
      }
     }
     combinations=next;
    }
    for row in combinations{
     if arity==1{
      let mut arm=CaseArm{pattern:row.into_iter().next().expect("one argument"),guard:clause.guard.clone(),body:clause.body.clone()};
      if let Some(binding)=&clause.heads[0].binding{arm.bind_reply(binding.clone(),&param_names[0]);}
      arms.push(arm);
     }else{
      rows.push(FunctionRow{
       patterns:row.into_iter().zip(&clause.heads).map(|(p,h)|p.head_element(if h.alias{None}else{h.binding.as_deref()})).collect(),
       aliases:clause.heads.iter().map(|h|if h.alias{h.binding.clone()}else{None}).collect(),
       guard:clause.guard.clone(),body:clause.body.clone(),
      });
     }
    }
   }
   let lowered=if arity==1{
    let subject=Expr::Variable(param_names[0].clone());
    let subject=if preserve_subject{Expr::Call{callee:Box::new(Expr::Variable("clone".into())),arguments:vec![subject]}}else{subject};
    self.lower_list_case(subject,arms,&id)?
   }else{
    self.lower_function_rows(&param_names,rows,&id)?
   };
   let Expr::Case{scrutinee,arms}=lowered else{return self.fail("invalid lowered function head");};
   let body=vec![Self::lower_case(*scrutinee,arms,resolved_output.is_some())];
   return Ok(Function{name,type_params,type_bounds,where_clause,
    is_async:async_flag,public,message_id:None,params,output:resolved_output,body});
  }

  // Check if all clauses are unguarded and only discriminate on a single column
  // (e.g. 1-arg multi-clause OR `damage('physical', atk, def)`). If so, emit a
  // direct Statement::Match to preserve O(1) const-table / BST dispatch!
  for clause in clauses.iter().take(clauses.len().saturating_sub(1)){
   if clause.guard.is_none()&&clause.patterns.iter().all(|(p,_)|matches!(p,Pattern::Wildcard)){
    return self.fail("unreachable clause after unconditional catch-all");
   }
  }
  let has_guards=clauses.iter().any(|c|c.guard.is_some());
  let discriminated_cols:Vec<usize>=(0..arity)
   .filter(|&col|clauses.iter().any(|c|!matches!(c.patterns[col].0,Pattern::Wildcard)))
   .collect();
  let body=if !has_guards&&discriminated_cols.len()<=1{
   let col=discriminated_cols.first().copied().unwrap_or(0);
   let arms:Vec<MatchArm>=clauses.into_iter().map(|mut clause|{
    let pat=clause.patterns[col].0.clone();
    let mut prefix=Vec::new();
    for (idx,(_,binding)) in clause.patterns.into_iter().enumerate(){
     if let Some(b)=binding{
      prefix.push(Statement::Let{name:b,ty:None,value:Expr::Variable(param_names[idx].clone())});
     }
    }
    prefix.append(&mut clause.body);
    MatchArm{pattern:pat,body:prefix}
   }).collect();
   vec![Statement::Match{scrutinee:Expr::Variable(param_names[col].clone()),arms}]
  }else{
   // Multi-column clauses may share a scalar dispatch column; other cases
   // keep ordered linear checks (never cloning subsequent clauses).
   fn pat_cond(var:&str,pat:&Pattern)->Option<Expr>{
    match pat{
     Pattern::Wildcard=>None,
     Pattern::Bool(v)=>Some(Expr::Binary{operator:"==".into(),left:Box::new(Expr::Variable(var.into())),right:Box::new(Expr::Boolean(*v))}),
     Pattern::Integer(v)=>Some(Expr::Binary{operator:"==".into(),left:Box::new(Expr::Variable(var.into())),right:Box::new(Expr::Integer(*v))}),
     Pattern::UnsignedInteger(v)=>Some(Expr::Binary{operator:"==".into(),left:Box::new(Expr::Variable(var.into())),right:Box::new(Expr::UnsignedInteger(*v))}),
     Pattern::Atom(v)=>Some(Expr::Binary{operator:"==".into(),left:Box::new(Expr::Variable(var.into())),right:Box::new(Expr::Atom(v.clone()))}),
     Pattern::Variant{name,binding}=>Some(Expr::Case{
      scrutinee:Box::new(Expr::Variable(var.into())),
      arms:vec![
       MatchArm{
        pattern:Pattern::Variant{name:name.clone(),binding:binding.as_ref().map(|_|"_".into())},
        body:vec![Statement::Expr(Expr::Boolean(true))],
       },
       MatchArm{
        pattern:Pattern::Wildcard,
        body:vec![Statement::Expr(Expr::Boolean(false))],
       },
      ],
     }),
    }
   }
   let lower_clause=|clause:RawClause,skip_col:Option<usize>|->Vec<Statement>{
    let mut conditions=Vec::new();
    let mut bindings=Vec::new();
    for (idx,(pat,binding)) in clause.patterns.iter().enumerate(){
     if let Some(c)=(skip_col!=Some(idx)).then(||pat_cond(&param_names[idx],pat)).flatten(){
      conditions.push(c);
     }
     if let Pattern::Variant{name:vname,binding:Some(vbind)}=pat{
      if vbind!="_"{
       bindings.push(Statement::Let{
        name:vbind.clone(),ty:None,
        value:Expr::Call{
         callee:Box::new(Expr::Variable(list_patterns::MATCH_UNWRAP.into())),
         arguments:vec![Expr::Variable(param_names[idx].clone()),Expr::String(vname.clone())],
        },
       });
      }
     }else if let Some(b)=binding{
      bindings.push(Statement::Let{name:b.clone(),ty:None,value:Expr::Variable(param_names[idx].clone())});
     }
    }
    fn conjunction(tests:&mut [Expr])->Expr{
     if tests.len()==1{return std::mem::replace(&mut tests[0],Expr::Boolean(true));}
     let (left,right)=tests.split_at_mut(tests.len()/2);
     Expr::Binary{operator:"&&".into(),left:Box::new(conjunction(left)),right:Box::new(conjunction(right))}
    }
    let cond=(!conditions.is_empty()).then(||conjunction(&mut conditions));
    let mut matched_body=clause.body;
    if resolved_output.is_none()&&!matches!(matched_body.last(),Some(Statement::Return(_))){
     matched_body.push(Statement::Return(None));
    }
    match (cond,clause.guard){
     (Some(c),Some(guard))=>{
      let mut inner=bindings;
      inner.push(Statement::If{condition:guard,then_body:matched_body,else_body:Vec::new()});
      vec![Statement::If{condition:c,then_body:inner,else_body:Vec::new()}]
     }
     (None,Some(guard))=>{
      let mut inner=bindings;
      inner.push(Statement::If{condition:guard,then_body:matched_body,else_body:Vec::new()});
      vec![Statement::Block(inner)]
     }
     (Some(c),None)=>{
      let mut inner=bindings;
      inner.extend(matched_body);
      vec![Statement::If{condition:c,then_body:inner,else_body:Vec::new()}]
     }
     (None,None)=>{
      let mut inner=bindings;
      inner.extend(matched_body);
      inner
     }
    }
   };
   // A column with only concrete scalar keys before a final unconditional
   // fallback is a safe discriminator. Clauses with the same key retain
   // their original order, including guard side effects. Wildcard/variant
   // overlap stays on the linear path. The fallback is emitted once.
   let dispatch_col=if clauses.len()>=9
    &&clauses.last().is_some_and(|c|c.guard.is_none()&&c.patterns.iter().all(|(p,_)|matches!(p,Pattern::Wildcard)))
    &&clauses.iter().all(|c|c.patterns.iter().all(|(p,_)|!matches!(p,Pattern::Variant{..}))){
    (0..arity).filter_map(|col|{
     let kind=params[col].ty.name.as_str();
     let mut keys=HashSet::new();
     for clause in &clauses[..clauses.len()-1]{
      let pattern=&clause.patterns[col].0;
      match (kind,pattern){
       ("i64",Pattern::Integer(_))|("u64",Pattern::UnsignedInteger(_))=>{},
       _=>return None,
      }
      keys.insert(pattern);
     }
     (keys.len()>=8).then_some((col,keys.len()))
    }).max_by_key(|&(_,size)|size).map(|(col,_)|col)
   }else{None};
   if let Some(col)=dispatch_col{
    let fallback=clauses.pop().expect("final catch-all");
    let mut arms:Vec<MatchArm>=Vec::new();
    let mut indexes:HashMap<Pattern,usize>=HashMap::new();
    for clause in clauses{
     let pattern=clause.patterns[col].0.clone();
     let index=*indexes.entry(pattern.clone()).or_insert_with(||{
      let index=arms.len();
      arms.push(MatchArm{pattern,body:Vec::new()});
      index
     });
     arms[index].body.extend(lower_clause(clause,Some(col)));
    }
    arms.push(MatchArm{pattern:Pattern::Wildcard,body:Vec::new()});
    let mut body=vec![Statement::Match{scrutinee:Expr::Variable(param_names[col].clone()),arms}];
    body.extend(lower_clause(fallback,None));
    body
   }else{
    clauses.into_iter().flat_map(|clause|lower_clause(clause,None)).collect()
   }
  };
  Ok(Function{name,type_params,type_bounds,where_clause,is_async:async_flag,public,message_id:None,params,output:resolved_output,body})
 }
 fn arrow_body(&mut self, close:&str, tail:BlockTail)->Result<Vec<Statement>,Diagnostic>{
  if self.snippet&&close=="."&&self.at("."){
   self.advance();
   return Ok(Vec::new());
  }
  let top_level=self.block_depth==0;
  let migrating_seq=matches!(close,"}"|"end")&&Self::is_migrating();
  let mut body=Vec::new();
  loop{
   let stmt_start=self.current().span.start;
   let before_len=body.len();
   let mut pushed_statement_span=false;
   if self.at("{")&&matches!(self.tokens.get(self.pos+1).map(|t|&t.kind),Some(Kind::Symbol("}")))&&!self.brace_has_expression_suffix(){
    self.advance();self.advance();
    body.push(Statement::Block(Vec::new()));
   }else if self.starts_pattern_assignment(){body.extend(self.pattern_bindings()?);}
   else if self.starts_defer_statement(){body.push(self.parse_defer_arrow()?);}
   else if self.starts_return_statement(){
    self.advance();
    let value=if self.at(",")||self.at(close)||(migrating_seq&&self.at(";")){None}else{Some(self.expression(0)?)};
    body.push(match value{
     Some(Expr::Case{scrutinee,arms})=>Self::lower_case(*scrutinee,arms,true),
     other=>Statement::Return(other),
    });
   }else if self.at("{")&&self.is_brace_statement_block()&&!self.brace_or_begin_has_expression_suffix(){
    let stmts=self.comma_brace_block_tail(BlockTail::Discard)?;
    let is_value_tail=matches!(tail,BlockTail::Return|BlockTail::Value)&&(self.at(close)||(migrating_seq&&self.only_semis_before(close)));
    if is_value_tail&&!stmts.is_empty(){
     body.push(Statement::Expr(Expr::Case{
      scrutinee:Box::new(Expr::Boolean(true)),
      arms:vec![MatchArm{pattern:Pattern::Wildcard,body:stmts}],
     }));
    }else{
     body.push(Statement::Block(stmts));
    }
   }else if self.at("while")||self.at("for")||(self.at("begin")&&!self.brace_or_begin_has_expression_suffix()){
    pushed_statement_span=true;
    body.push(self.statement()?);
   }else if self.eat("break"){body.push(self.parse_loop_jump(true,false)?);}
   else if self.eat("continue"){body.push(self.parse_loop_jump(false,false)?);}
   else{
    let branch=self.at("case")||self.at("if")||starts_receive_block(&self.tokens[self.pos..]);
    let statement=if self.at("if"){
     let conditional=self.conditional()?;
     if self.has_if_expression_suffix(){
      let value=conditional.into_value().ok_or_else(||Diagnostic{
       span:self.current().span.clone(),message:"an if expression requires a final _ branch or true condition".into(),
      })?;
      Statement::Expr(self.expression_tail(value,0,false)?)
     }else if (self.at(close)||(migrating_seq&&self.only_semis_before(close)))&&conditional.has_value(){
      Statement::Expr(conditional.into_value().unwrap())
     }else{conditional.into_statement()}
    }else{Statement::Expr(self.expression(0)?)};
    let at_close=self.at(close)||(migrating_seq&&self.only_semis_before(close));
    body.push(if branch{Self::branch_statement(statement,&tail,at_close)}else{statement});
   }
   let added=body.len().saturating_sub(before_len);
   let stmt_end=self.prev_token_end(stmt_start);
   if added>0{
    if let (Some(loc),Some(spans))=(self.source_span(stmt_start,stmt_end),&mut self.current_spans){
     for _ in 0..added{
      if !pushed_statement_span{spans.statements.push(loc);}
      if top_level{spans.body_statements.push(loc);}
     }
    }
   }
   if migrating_seq{
    if self.at(","){
     let comma_span=self.current().span.clone();
     self.advance();
     if self.at(close){
      self.record_migration_edit(comma_span,"");
      break;
     }
     continue;
    }
    if self.at(";"){
     let first_start=self.current().span.start;
     let mut last_end=self.current().span.end;
     self.advance();
     while self.at(";"){
      last_end=self.current().span.end;
      self.advance();
     }
     if self.at(close){
      self.record_migration_edit(first_start..last_end,"");
      break;
     }
     self.record_migration_edit(first_start..last_end,",");
     continue;
    }
    if self.at(close)||self.eof(){break;}
    let prev_ends_compound=self.pos>0&&matches!(self.tokens[self.pos-1].kind,Kind::Keyword("end")|Kind::Symbol("}"));
    if prev_ends_compound{
     self.record_migration_edit(stmt_end..stmt_end,",");
     continue;
    }
    break;
   }
   if self.eat(","){
    if self.at(close){
     return self.fail(format!("unexpected trailing ',' before '{close}'"));
    }
    continue;
   }
   if self.at(";"){
    return self.fail("sequential statements use ',' as separator (';' is reserved for clauses in case/if/receive/maybe)");
   }
   break;
  }
  self.expect(close)?;
  if self.snippet&&close=="."{let _=self.eat(".");}
  if matches!(tail,BlockTail::Return)&&matches!(body.last(),Some(Statement::Expr(_)))&&body.last().is_some_and(|s|!Self::is_defer_marker(s)){
   let Some(Statement::Expr(value))=body.pop()else{unreachable!()};
   body.push(Statement::Return(Some(value)));
  }
  Ok(body)
 }
 fn brace_or_begin_has_expression_suffix(&self)->bool{
  let mut closers:Vec<&'static str>=Vec::new();
  for (index,token) in self.tokens.iter().enumerate().skip(self.pos){
   if !syntax_boundaries::advance_word(&self.tokens,index,&mut closers){
    match token.kind{
     Kind::Symbol("{"|"#{")=>closers.push("}"),
     Kind::Symbol("(")=>closers.push(")"),
     Kind::Symbol("[")=>closers.push("]"),
     Kind::Symbol("<<")=>closers.push(">>"),
     Kind::Symbol(close @ ("}"|")"|"]"|">>"))|Kind::Keyword(close @ "end")
      if closers.last().is_some_and(|expected|syntax_boundaries::matches_close(expected,close))=>{
      closers.pop();
     }
     Kind::Eof=>return false,
     _=>{}
    }
   }
   if closers.is_empty()&&index>self.pos{
    let dot_field=matches!(&self.tokens[index+1..],[
     Token{kind:Kind::Symbol("."),span:dot},Token{kind:Kind::Ident(_),span:field},..
    ]if dot.end==field.start);
    return dot_field||matches!(self.tokens.get(index+1).map(|next|&next.kind),Some(
     Kind::Symbol("?"|"??"|"("|"["|"!"|"|>"|"|>>"|"=="|"!="|"<"|"<="|">"|">="|"+"|"-"|"*"|"/"|"%")|
     Kind::Keyword("andalso"|"orelse"|"band"|"bor"|"bxor"|"bsl"|"bsr")
    ));
   }
  }
  false
 }
 fn actor(&mut self)->Result<Actor,Diagnostic>{
  let name=self.name()?;
  let (type_params,mut type_bounds)=self.generic_params()?;
  let params=if self.at("("){self.params()?}else{Vec::new()};
  let where_clause=self.where_clause(&type_params,&mut type_bounds)?;
  let previous=self.type_scope.clone();self.type_scope.extend(type_params.iter().cloned().zip(type_bounds.iter().cloned()));
  let previous_where=self.where_scope.clone();self.where_scope.extend(where_clause.clone());
  let state_version=if self.eat("version"){
   let version=self.integer()?;
   if version==0{return self.fail("Actor version must be positive");}
   Some(version)
  }else{None};
  self.expect("{")?;
  let mut field_id = 0u32;
  let mut state=Vec::new();let mut handlers=Vec::new();let mut upgrades=Vec::new();
  while !self.at("}")&&!self.eof(){
   if self.eat("state"){
    self.expect("{")?;
    while !self.at("}")&&!self.eof(){
     if self.at("@"){return self.fail("Actor state field IDs are assigned by the compiler");}
     let Some(id) = field_id.checked_add(1) else { return self.fail("too many Actor state fields"); };
     field_id = id;
     let name=self.name()?;
     // A standalone reserved slot preserves subsequent wire IDs across native builds.
     if name != "reserved" || self.at(":") {
      self.expect(":")?;let ty=self.ty()?;
      self.expect("=")?;let initial=self.expression(0)?;
      state.push(StateField{id:Some(field_id),name,ty,initial});
     } else if !self.at(",") && !self.at(";") && !self.at("}") {
      return self.fail("expected a separator after reserved Actor state slot");
     }
     if self.eat(","){continue;}
     if self.at(";"){
      if Self::is_migrating(){
       let semi=self.current().span.clone();
       self.advance();
       self.record_migration_edit(semi,if self.at("}"){""}else{","});
       continue;
      }
      return self.fail("Actor state fields are separated by ',', not ';'");
     }
     if !self.at("}"){
      if Self::is_migrating(){
       let field_end=self.prev_token_end(0);
       self.record_migration_edit(field_end..field_end,",");
       continue;
      }
      return self.fail("expected ',' or '}' after Actor state field");
     }
    }
    self.expect("}")?;
   }else if self.eat("async"){
    if self.at("on"){
     if Self::is_migrating(){self.eat_migrated_keyword("on");}
     else{return self.fail("Actor handlers use Erlang arrow syntax `Name(params): Ret -> body.` without `on`");}
    }
    if self.at("fn"){
     if Self::is_migrating(){self.eat_migrated_keyword("fn");}
     else{return self.fail("Actor handlers use Erlang arrow syntax `Name(params): Ret -> body.` without `fn`");}
    }
    handlers.push(self.function(false,true,Some(&name))?);
   }else if self.eat("code_change"){
    self.expect("(")?;
    let from=self.integer()?;
    self.expect(",")?;
    let old_parameter=self.binding_name()?;
    self.expect(")")?;
    if self.eat(":"){
     let result=self.ty()?;
     let valid=result.name=="Result"&&result.arguments.iter().map(|ty|(ty.name.as_str(),ty.arguments.is_empty())).eq([("State",true),("String",true)]);
     if !valid{return self.fail("code_change must return Result<State, String>");}
    }
    self.expect("->")?;
    let previous_function=self.macros.function.replace(("code_change".into(),2));
    self.code_change=true;
    let body=self.arrow_body(".",BlockTail::Return);
    self.code_change=false;
    self.macros.function=previous_function;
    let body=body?;
    upgrades.push(UpgradeDecl{from,to:0,old_parameter,body});
   }else if self.at("upgrade")&&matches!(self.tokens.get(self.pos+1).map(|t|&t.kind),Some(Kind::Ident(word)) if word=="from"){
    return self.fail("use code_change(old_version, old) -> ... . for Actor state migration");
   }else{
    if self.at("on"){
     if Self::is_migrating(){self.eat_migrated_keyword("on");}
     else{return self.fail("Actor handlers use Erlang arrow syntax `Name(params): Ret -> body.` without `on`");}
    }
    if self.at("fn"){
     if Self::is_migrating(){self.eat_migrated_keyword("fn");}
     else{return self.fail("Actor handlers use Erlang arrow syntax `Name(params): Ret -> body.` without `fn`");}
    }
    handlers.push(self.function(false,false,Some(&name))?);
   }
  }
  self.expect("}")?;
  for (index,handler) in handlers.iter_mut().enumerate(){handler.message_id=Some(index as u32+1);}
  self.type_scope=previous;
  self.where_scope=previous_where;
  Ok(Actor{name,type_params,type_bounds,where_clause,state_version,params,state,handlers,upgrades})
 }
 fn match_pattern(&mut self)->Result<Pattern,Diagnostic>{
  if self.eat("_"){return Ok(Pattern::Wildcard);}
  if let Kind::Atom(name)=&self.current().kind{
   let name=name.clone();self.advance();return Ok(Pattern::Atom(name));
  }
  if self.eat("true"){return Ok(Pattern::Bool(true));}
  if self.eat("false"){return Ok(Pattern::Bool(false));}
  let negative=self.eat("-");
  if let Kind::Ident(name)=&self.current().kind{
   if let Some(constant)=self.constants.get(name).cloned(){
    if let [Statement::Return(Some(value))]=constant.body.as_slice(){
     let resolved=match value{
      Expr::Integer(n)=>if negative{
       n.checked_neg().map(Pattern::Integer).ok_or_else(||Diagnostic{span:self.current().span.clone(),message:"pattern integer overflow".into()})?
      }else{Pattern::Integer(*n)},
      Expr::UnsignedInteger(n)=>if negative{
       if *n==i64::MAX as u64+1{Pattern::Integer(i64::MIN)}
       else{return self.fail("negative pattern overflows i64");}
      }else{Pattern::UnsignedInteger(*n)},
      Expr::Boolean(b) if !negative=>Pattern::Bool(*b),
      Expr::Atom(a) if !negative=>Pattern::Atom(a.clone()),
      _=>return self.fail("constant in pattern must be a bool, integer, or atom"),
     };
     self.advance();
     return Ok(resolved);
    }
   }
  }
  match self.current().kind{
   Kind::Integer(value)=>{
    self.advance();
    let literal=if negative{value.checked_neg().ok_or_else(||
     Diagnostic{span:self.current().span.clone(),message:"pattern integer overflow".into()}
    )?}else{value};
    Ok(Pattern::Integer(literal))
   }
   Kind::UnsignedInteger(value)=>{
    self.advance();
    if negative{
     if value==i64::MAX as u64+1{
      Ok(Pattern::Integer(i64::MIN))
     }else{self.fail("negative pattern overflows i64")}
    }else{Ok(Pattern::UnsignedInteger(value))}
   }
   Kind::TypedInteger{value,suffix}=>{
    let span=self.current().span.clone();
    self.advance();
    Self::typed_integer_pattern(value,suffix,negative,span)
   }
   _=>self.fail("expected bool, integer, atom, or _ pattern"),
  }
 }
 fn case_pattern_with_alias(&mut self)->Result<(list_patterns::CasePattern,Option<String>),Diagnostic>{
  let alias=if matches!(
   (&self.current().kind,self.tokens.get(self.pos+1).map(|t|&t.kind)),
   (Kind::Ident(_),Some(Kind::Symbol("@")))
  ){
   let name=self.binding_name()?;
   self.expect("@")?;
   Some(name)
  }else{None};
  Ok((self.case_pattern()?,alias))
 }
 fn charge_pattern_expansion(&mut self,body:&[Statement],guard:Option<&Expr>,copies:usize)->Result<(),Diagnostic>{
  if copies==0{return Ok(());}
  let cost=ast_budget::block_cost(body)?.saturating_add(match guard{Some(g)=>ast_budget::expr_cost(g)?,None=>0});
  self.charge_pattern_cost(cost.saturating_mul(copies))
 }
 fn charge_pattern_cost(&mut self,cost:usize)->Result<(),Diagnostic>{
  self.pattern_cloned_nodes=self.pattern_cloned_nodes.saturating_add(cost);
  if self.pattern_cloned_nodes>ast_budget::MAX_PATTERN_CLONED_NODES{return self.fail("pattern alternative expansion budget exceeded");}
  Ok(())
 }
 fn build_or_binding_type_check(
  &mut self,
  scrutinee_var: &str,
  id: &str,
  check_idx: usize,
  alternatives: Vec<(list_patterns::CasePattern, Option<String>)>,
  bindings: &[String],
 ) -> Result<Statement, Diagnostic> {
  fn clone_var(name: &str) -> Expr {
   Expr::Call {
    callee: Box::new(Expr::Variable("clone".into())),
    arguments: vec![Expr::Variable(name.to_owned())],
   }
  }
  fn pack_bindings(bindings: &[String]) -> Expr {
   if bindings.len() == 1 {
    Expr::Variable(bindings[0].clone())
   } else {
    let arity = bindings.len();
    Expr::Record {
     name: TUPLE_TYPE.into(),
     fields: bindings
      .iter()
      .enumerate()
      .map(|(i, b)| (tuple_field(arity, i), Expr::Variable(b.clone())))
      .collect(),
    }
   }
  }
  let mut selector_arms = Vec::with_capacity(alternatives.len() + 1);
  for (alt_idx, (pat, alias)) in alternatives.into_iter().enumerate() {
   let is_catch_all = matches!(
    pat,
    list_patterns::CasePattern::Ordinary(Pattern::Wildcard)
   );
   let mut arm = list_patterns::CaseArm {
    pattern: pat,
    guard: None,
    body: vec![Statement::Expr(pack_bindings(bindings))],
   };
   if let Some(a) = alias {
    arm.bind_reply(a, scrutinee_var);
   }
   let mut inner_arms = vec![arm];
   if !is_catch_all {
    inner_arms.push(list_patterns::CaseArm {
     pattern: list_patterns::CasePattern::Ordinary(Pattern::Wildcard),
     guard: None,
     body: vec![Statement::Break],
    });
   }
   let sub_id = format!("{id}_ortype_{check_idx}_{alt_idx}");
   let inner = self.lower_list_case(clone_var(scrutinee_var), inner_arms, &sub_id)?;
   selector_arms.push(MatchArm {
    pattern: Pattern::Integer(alt_idx as i64),
    body: vec![Statement::Expr(inner)],
   });
  }
  selector_arms.push(MatchArm {
   pattern: Pattern::Wildcard,
   body: vec![Statement::Break],
  });
  let unified = Expr::Case {
   scrutinee: Box::new(Expr::Integer(0)),
   arms: selector_arms,
  };
  let tmp = format!("__cel_or_unify_{id}_{check_idx}");
  // Enclosed in `while false` so type checking enforces identical binding types
  // across all or-pattern alternatives with zero runtime cost after CFG folding.
  Ok(Statement::While {
   condition: Expr::Boolean(false),
   body: vec![
    Statement::Let {
     name: tmp,
     ty: None,
     value: unified,
    },
    Statement::Break,
   ],
  })
 }

 fn expr_block_body_until(&mut self,stops:&[&str])->Result<Vec<Statement>,Diagnostic>{
  let mut statements=Vec::new();
  let at_stop=|p:&Self|stops.iter().any(|s|p.at(s));
  while !at_stop(self)&&!self.eof(){
   let stmt_start=self.current().span.start;
   let mut compound=false;
   if self.at("{")&&matches!(self.tokens.get(self.pos+1).map(|t|&t.kind),Some(Kind::Symbol("}")))&&!self.brace_has_expression_suffix(){
    self.advance();self.advance();
    statements.push(Statement::Block(Vec::new()));
    compound=true;
   }else if self.starts_defer_statement(){
    statements.push(self.parse_defer_arrow()?);
    compound=self.pos>0&&matches!(self.tokens[self.pos-1].kind,Kind::Keyword("end")|Kind::Symbol("}"));
   }else if self.at("while")||self.at("for"){
    statements.push(self.statement()?);
    compound=true;
   }else if self.starts_return_statement(){
    statements.push(self.parse_inline_return()?);
   }else if self.eat("break"){
    statements.push(self.parse_loop_jump(true,false)?);
   }else if self.eat("continue"){
    statements.push(self.parse_loop_jump(false,false)?);
   }else if self.starts_pattern_assignment(){
    statements.extend(self.pattern_bindings()?);
   }else{
    statements.push(Statement::Expr(self.expression(0)?));
    compound=self.pos>0&&matches!(self.tokens[self.pos-1].kind,Kind::Keyword("end")|Kind::Symbol("}"));
   }
   if self.at(","){
    let comma=self.current().span.clone();
    self.advance();
    if at_stop(self){
     if Self::is_migrating(){self.record_migration_edit(comma,"");break;}
     return self.fail("unexpected trailing ',' before try section keyword");
    }
    continue;
   }
   if self.at(";"){
    if Self::is_migrating(){
     let start=self.current().span.start;
     let mut end=self.current().span.end;
     self.advance();
     while self.at(";"){end=self.current().span.end;self.advance();}
     self.record_migration_edit(start..end,if at_stop(self){""}else{","});
     continue;
    }
    return self.fail("sequential blocks use ',' as separator, not ';'");
   }
   if at_stop(self){break;}
   let stmt_end=self.prev_token_end(stmt_start);
   if Self::is_migrating()&&compound{self.record_migration_edit(stmt_end..stmt_end,",");continue;}
   return self.fail("expected ',' or try section keyword ('of', 'catch', 'after', 'end')");
  }
  Ok(statements)
 }
 fn parse_catch_pattern_triple(&mut self,has_trace:&mut bool)->Result<(list_patterns::ListElement,list_patterns::ListElement,Option<list_patterns::ListElement>),Diagnostic>{
  let cls=self.list_element_pattern(0)?;
  if !self.eat(":"){
   if matches!(&cls,list_patterns::ListElement::Binding(name) if name=="_"){
    return Ok((list_patterns::ListElement::Binding("_".into()),list_patterns::ListElement::Binding("_".into()),None));
   }
   return self.fail("E_PARSE: specify exception class in catch pattern, e.g. 'error':'badarith' or _:'badarith'");
  }
  if let list_patterns::ListElement::Literal(Pattern::Atom(c))=&cls{
   if !matches!(c.as_str(),"error"|"exit"|"throw"){
    return self.fail(format!("invalid exception class '{c}' in catch pattern; expected 'error', 'exit', or 'throw'"));
   }
  }
  let reason=self.list_element_pattern(0)?;
  let stack=if self.eat(":"){
   let st=self.list_element_pattern(0)?;
   if !matches!(&st,list_patterns::ListElement::Binding(name) if name=="_"){
    *has_trace=true;
   }
   Some(st)
  }else{None};
  Ok((cls,reason,stack))
 }
 fn try_expression(&mut self)->Result<Expr,Diagnostic>{
  let id=self.binding_id();
  self.expect("try")?;
  let body=self.expr_block_body_until(&["of","catch","after","end"])?;
  if body.is_empty(){return self.fail("try body requires at least one expression");}
  let of_matcher=if self.eat("of"){
   let of_id=format!("{id}_of");
   let scrutinee_var=format!("__cel_try_of_{id}");
   let whole_var=format!("__cel_try_of_whole_{id}");
   let mut has_alias=false;
   let mut arms=Vec::new();
   type OrPatternTypeCheck=(Vec<(list_patterns::CasePattern,Option<String>)>,Vec<String>);
   let mut or_type_checks:Vec<OrPatternTypeCheck>=Vec::new();
   let mut has_or_guard=false;
   let mut or_guard_counter:usize=0;
   let at_of_end=|p:&Self|p.at("catch")||p.at("after")||p.at("end");
   if at_of_end(self){return self.fail("try 'of' requires at least one pattern clause");}
   loop{
    let first=self.mailbox_receive_pattern()?;
    let mut alternatives=vec![first];
    while self.eat("|"){alternatives.push(self.mailbox_receive_pattern()?);}
    let mut binding_list:Vec<String>=Vec::new();
    if alternatives.len()>1{
     let expected=alternatives[0].0.binding_names(alternatives[0].1.as_deref());
     if alternatives.iter().skip(1).any(|(p,a)|p.binding_names(a.as_deref())!=expected){
      return self.fail("try 'of' pattern alternatives must bind identical names");
     }
     binding_list=expected.into_iter().collect();
     binding_list.sort();
    }
    let alt_count=alternatives.len();
    let alt_snapshot=if alt_count>1&&!binding_list.is_empty(){Some(alternatives.clone())}else{None};
    let mut iter=alternatives.into_iter();
    let (first_pat,first_alias)=iter.next().expect("at least one of pattern");
    let mut first_arm=self.pattern_branch(first_pat,true)?;
    if let Some(alts)=alt_snapshot{or_type_checks.push((alts,binding_list));}
    self.charge_pattern_expansion(&first_arm.body,first_arm.guard.as_ref(),iter.len())?;
    let guard_template=if iter.len()>0{first_arm.guard.clone()}else{None};
    let body_template=if iter.len()>0{first_arm.body.clone()}else{Vec::new()};
    let mut prior_patterns:Vec<list_patterns::CasePattern>=Vec::new();
    if alt_count>1&&guard_template.is_some(){has_or_guard=true;prior_patterns.push(first_arm.pattern.clone());}
    if let Some(alias)=first_alias{has_alias=true;first_arm.bind_reply(alias,&whole_var);}
    arms.push(first_arm);
    for (extra_pat,extra_alias) in iter{
     let extra_guard=if let Some(ref orig_guard)=guard_template{
      let mut prior_arms=Vec::with_capacity(prior_patterns.len()+1);
      for pp in &prior_patterns{
       prior_arms.push(list_patterns::CaseArm{pattern:pp.clone(),guard:None,body:vec![Statement::Expr(Expr::Boolean(true))]});
      }
      prior_arms.push(list_patterns::CaseArm{pattern:list_patterns::CasePattern::Ordinary(Pattern::Wildcard),guard:None,body:vec![Statement::Expr(Expr::Boolean(false))]});
      let sub_id=format!("{of_id}_orguard_{or_guard_counter}");
      or_guard_counter+=1;
      let probe=Expr::Call{callee:Box::new(Expr::Variable("clone".into())),arguments:vec![Expr::Variable(whole_var.clone())]};
      let prior_matched=self.lower_list_case(probe,prior_arms,&sub_id)?;
      prior_patterns.push(extra_pat.clone());
      Some(Expr::Binary{operator:"&&".into(),left:Box::new(Expr::Unary{operator:"!".into(),operand:Box::new(prior_matched)}),right:Box::new(orig_guard.clone())})
     }else{None};
     let mut extra_arm=list_patterns::CaseArm{pattern:extra_pat,guard:extra_guard,body:body_template.clone()};
     if let Some(alias)=extra_alias{has_alias=true;extra_arm.bind_reply(alias,&whole_var);}
     arms.push(extra_arm);
    }
    for kw in ["catch","after","end"]{self.eat_migrated_trailing_semi_before(kw);}
    if at_of_end(self){break;}
    self.expect(";")?;
    if at_of_end(self){return self.fail("unexpected trailing ';' at end of try 'of' clauses");}
   }
   let has_bool_complete=arms.iter().any(|a|a.guard.is_none()&&matches!(a.pattern,list_patterns::CasePattern::Ordinary(Pattern::Bool(true))))
    &&arms.iter().any(|a|a.guard.is_none()&&matches!(a.pattern,list_patterns::CasePattern::Ordinary(Pattern::Bool(false))));
   let has_opt_complete=arms.iter().any(|a|a.guard.is_none()&&matches!(&a.pattern,list_patterns::CasePattern::Ordinary(Pattern::Variant{name,..}) if name=="Some"))
    &&arms.iter().any(|a|a.guard.is_none()&&matches!(&a.pattern,list_patterns::CasePattern::Ordinary(Pattern::Variant{name,..}) if name=="None"));
   let has_res_complete=arms.iter().any(|a|a.guard.is_none()&&matches!(&a.pattern,list_patterns::CasePattern::Ordinary(Pattern::Variant{name,..}) if name=="Ok"))
    &&arms.iter().any(|a|a.guard.is_none()&&matches!(&a.pattern,list_patterns::CasePattern::Ordinary(Pattern::Variant{name,..}) if name=="Err"));
   if !arms.iter().any(|a|a.is_exhaustive_single())&&!has_bool_complete&&!has_opt_complete&&!has_res_complete{
    arms.push(list_patterns::CaseArm{
     pattern:list_patterns::CasePattern::Ordinary(Pattern::Wildcard),
     guard:None,
     body:vec![Statement::Expr(Expr::Call{callee:Box::new(Expr::Variable(TRY_CLAUSE_INTRINSIC.into())),arguments:Vec::new()})],
    });
   }
   let needs_whole=has_alias||!or_type_checks.is_empty()||has_or_guard;
   let mut prefix_stmts:Vec<Statement>=Vec::new();
   if needs_whole{
    prefix_stmts.push(Statement::Let{name:whole_var.clone(),ty:None,value:Expr::Variable(scrutinee_var.clone())});
   }
   for (check_idx,(alts,bindings)) in or_type_checks.into_iter().enumerate(){
    prefix_stmts.push(self.build_or_binding_type_check(&whole_var,&of_id,check_idx,alts,&bindings)?);
   }
   let of_expr=if !prefix_stmts.is_empty(){
    let subject=if has_alias{
     Expr::Call{callee:Box::new(Expr::Variable("clone".into())),arguments:vec![Expr::Variable(whole_var)]}
    }else{Expr::Variable(whole_var)};
    let inner=self.lower_list_case(subject,arms,&of_id)?;
    prefix_stmts.push(Statement::Expr(inner));
    Expr::Case{scrutinee:Box::new(Expr::Boolean(true)),arms:vec![MatchArm{pattern:Pattern::Wildcard,body:prefix_stmts}]}
   }else{
    self.lower_list_case(Expr::Variable(scrutinee_var.clone()),arms,&of_id)?
   };
   Some((scrutinee_var,Box::new(of_expr)))
  }else{None};
  let catch_matcher=if self.eat("catch"){
   let catch_id=format!("{id}_catch");
   let catch_var=format!("__cel_try_catch_{id}");
   let mut has_trace=false;
   type RawCatchTriple=(list_patterns::ListElement,list_patterns::ListElement,Option<list_patterns::ListElement>);
   type RawCatchClause=(Vec<RawCatchTriple>,Option<Expr>,Vec<Statement>);
   let mut raw_clauses:Vec<RawCatchClause>=Vec::new();
   let at_catch_end=|p:&Self|p.at("after")||p.at("end");
   if at_catch_end(self){return self.fail("try 'catch' requires at least one exception clause");}
   loop{
    let first_triple=self.parse_catch_pattern_triple(&mut has_trace)?;
    let mut triples=vec![first_triple];
    while self.eat("|"){triples.push(self.parse_catch_pattern_triple(&mut has_trace)?);}
    let guard=if self.eat("when"){Some(self.expression(0)?)}else{None};
    self.expect("->")?;
    let arm_body=self.branch_body(true)?;
    self.charge_pattern_expansion(&arm_body,guard.as_ref(),triples.len().saturating_sub(1))?;
    raw_clauses.push((triples,guard,arm_body));
    for kw in ["after","end"]{self.eat_migrated_trailing_semi_before(kw);}
    if at_catch_end(self){break;}
    self.expect(";")?;
    if at_catch_end(self){return self.fail("unexpected trailing ';' at end of try 'catch' clauses");}
   }
   let arity=if has_trace{3}else{2};
   let build_pat=|p:&mut Self,cls:list_patterns::ListElement,reason:list_patterns::ListElement,stack:Option<list_patterns::ListElement>|->list_patterns::CasePattern{
    let all_wild=matches!(&cls,list_patterns::ListElement::Binding(n) if n=="_")
     &&matches!(&reason,list_patterns::ListElement::Binding(n) if n=="_")
     &&stack.as_ref().is_none_or(|s|matches!(s,list_patterns::ListElement::Binding(n) if n=="_"));
    if all_wild{
     return list_patterns::CasePattern::Ordinary(Pattern::Wildcard);
    }
    let mut fields=vec![(tuple_field(arity,0),cls),(tuple_field(arity,1),reason)];
    if arity==3{
     fields.push((tuple_field(3,2),stack.unwrap_or_else(||list_patterns::ListElement::Binding("_".into()))));
    }
    list_patterns::CasePattern::Aggregate(list_patterns::ListElement::Record(list_patterns::RecordPattern{
     name:TUPLE_TYPE.into(),fields,id:p.binding_id(),
    }))
   };
   let mut catch_arms:Vec<list_patterns::CaseArm>=Vec::new();
   let mut or_guard_counter:usize=0;
   for (triples,guard,arm_body) in raw_clauses{
    let pats:Vec<list_patterns::CasePattern>=triples.into_iter().map(|(c,r,s)|build_pat(self,c,r,s)).collect();
    if pats.len()>1{
     let expected=pats[0].binding_names(None);
     if pats.iter().skip(1).any(|p|p.binding_names(None)!=expected){
      return self.fail("catch pattern alternatives must bind identical names");
     }
    }
    let mut prior_patterns:Vec<list_patterns::CasePattern>=Vec::new();
    let alt_count=pats.len();
    let mut iter=pats.into_iter();
    let first_pat=iter.next().unwrap();
    if alt_count>1&&guard.is_some(){prior_patterns.push(first_pat.clone());}
    catch_arms.push(list_patterns::CaseArm{pattern:first_pat,guard:guard.clone(),body:arm_body.clone()});
    for extra_pat in iter{
     let extra_guard=if let Some(ref orig_guard)=guard{
      let mut prior_arms=Vec::with_capacity(prior_patterns.len()+1);
      for pp in &prior_patterns{
       prior_arms.push(list_patterns::CaseArm{pattern:pp.clone(),guard:None,body:vec![Statement::Expr(Expr::Boolean(true))]});
      }
      prior_arms.push(list_patterns::CaseArm{pattern:list_patterns::CasePattern::Ordinary(Pattern::Wildcard),guard:None,body:vec![Statement::Expr(Expr::Boolean(false))]});
      let sub_id=format!("{catch_id}_orguard_{or_guard_counter}");
      or_guard_counter+=1;
      let prior_matched=self.lower_list_case(Expr::Variable(catch_var.clone()),prior_arms,&sub_id)?;
      prior_patterns.push(extra_pat.clone());
      Some(Expr::Binary{operator:"&&".into(),left:Box::new(Expr::Unary{operator:"!".into(),operand:Box::new(prior_matched)}),right:Box::new(orig_guard.clone())})
     }else{None};
     catch_arms.push(list_patterns::CaseArm{pattern:extra_pat,guard:extra_guard,body:arm_body.clone()});
    }
   }
   if !catch_arms.iter().any(|a|a.is_exhaustive_single()){
    catch_arms.push(list_patterns::CaseArm{
     pattern:list_patterns::CasePattern::Ordinary(Pattern::Wildcard),
     guard:None,
     body:vec![Statement::Expr(Expr::Call{callee:Box::new(Expr::Variable(RETHROW_INTRINSIC.into())),arguments:Vec::new()})],
    });
   }
   let catch_expr=self.lower_list_case(Expr::Variable(catch_var.clone()),catch_arms,&catch_id)?;
   Some((catch_var,has_trace,Box::new(catch_expr)))
  }else{None};
  let (has_after,mut after_body)=if self.eat("after"){
   let b=self.expr_block_body("end")?;
   if b.is_empty(){return self.fail("try 'after' block requires at least one expression");}
   (true,b)
  }else{
   self.expect("end")?;
   (false,Vec::new())
  };
  if catch_matcher.is_none()&&!has_after{
   return self.fail("try expression requires at least a 'catch' or 'after' section");
  }
  if !after_body.is_empty(){
   ast_budget::block_cost(&after_body)?;
   if Self::cleanup_escapes(&mut after_body,0){
    return self.fail("after cleanup cannot return, propagate ?, or exit an outer loop");
   }
  }
  Ok(Expr::Try(Box::new(TryCatchExpr{body,of_matcher,catch_matcher,after_body})))
 }
 fn case_expression(&mut self)->Result<Expr,Diagnostic>{
  let id=self.binding_id();
  self.expect("case")?;
  let scrutinee=self.expression(0)?;
  self.expect("of")?;
  let scrutinee_var=format!("__cel_case_whole_{id}");
  let mut has_alias=false;
  let mut arms=Vec::new();
  type OrPatternTypeCheck=(Vec<(list_patterns::CasePattern,Option<String>)>,Vec<String>);
  let mut or_type_checks:Vec<OrPatternTypeCheck>=Vec::new();
  let mut has_or_guard=false;
  let mut or_guard_counter:usize=0;
  loop{
   let first=self.case_pattern_with_alias()?;
   let mut alternatives=vec![first];
   while self.eat("|"){
    alternatives.push(self.case_pattern_with_alias()?);
   }
   let mut binding_list:Vec<String>=Vec::new();
   if alternatives.len()>1{
    let expected=alternatives[0].0.binding_names(alternatives[0].1.as_deref());
    if alternatives.iter().skip(1).any(|(p,a)|p.binding_names(a.as_deref())!=expected){
     return self.fail("case pattern alternatives must bind identical names");
    }
    binding_list=expected.into_iter().collect();
    binding_list.sort();
   }
   let alt_count=alternatives.len();
   let alt_snapshot=if alt_count>1&&!binding_list.is_empty(){Some(alternatives.clone())}else{None};
   let mut iter=alternatives.into_iter();
   let (first_pat,first_alias)=iter.next().expect("at least one case pattern");
   let mut first_arm=self.pattern_branch(first_pat,true)?;
   if let Some(alts)=alt_snapshot{
    or_type_checks.push((alts,binding_list));
   }
   self.charge_pattern_expansion(&first_arm.body,first_arm.guard.as_ref(),iter.len())?;
   let guard_template=if iter.len()>0{first_arm.guard.clone()}else{None};
   let body_template=if iter.len()>0{first_arm.body.clone()}else{Vec::new()};
   let mut prior_patterns:Vec<list_patterns::CasePattern>=Vec::new();
   if alt_count>1&&guard_template.is_some(){
    has_or_guard=true;
    prior_patterns.push(first_arm.pattern.clone());
   }
   if let Some(alias)=first_alias{
    has_alias=true;
    first_arm.bind_reply(alias,&scrutinee_var);
   }
   arms.push(first_arm);
   for (extra_pat,extra_alias) in iter{
    let extra_guard=if let Some(ref orig_guard)=guard_template{
     // Purely functional overlap guard: skip re-evaluating the same source guard
     // if an earlier alternative in this or-pattern already matched the subject.
     let mut prior_arms=Vec::with_capacity(prior_patterns.len()+1);
     for pp in &prior_patterns{
      prior_arms.push(list_patterns::CaseArm{
       pattern:pp.clone(),
       guard:None,
       body:vec![Statement::Expr(Expr::Boolean(true))],
      });
     }
     prior_arms.push(list_patterns::CaseArm{
      pattern:list_patterns::CasePattern::Ordinary(Pattern::Wildcard),
      guard:None,
      body:vec![Statement::Expr(Expr::Boolean(false))],
     });
     let sub_id=format!("{id}_orguard_{or_guard_counter}");
     or_guard_counter+=1;
     let probe=Expr::Call{
      callee:Box::new(Expr::Variable("clone".into())),
      arguments:vec![Expr::Variable(scrutinee_var.clone())],
     };
     let prior_matched=self.lower_list_case(probe,prior_arms,&sub_id)?;
     prior_patterns.push(extra_pat.clone());
     Some(Expr::Binary{
      operator:"&&".into(),
      left:Box::new(Expr::Unary{
       operator:"!".into(),
       operand:Box::new(prior_matched),
      }),
      right:Box::new(orig_guard.clone()),
     })
    }else{
     None
    };
    let mut extra_arm=list_patterns::CaseArm{
     pattern:extra_pat,
     guard:extra_guard,
     body:body_template.clone(),
    };
    if let Some(alias)=extra_alias{
     has_alias=true;
     extra_arm.bind_reply(alias,&scrutinee_var);
    }
    arms.push(extra_arm);
   }
   self.eat_migrated_trailing_semi_before("end");
   if self.eat("end"){break;}
   self.expect(";")?;
   if self.at("end"){return self.fail("unexpected trailing ';' before 'end'");}
  }
  let needs_whole=has_alias||!or_type_checks.is_empty()||has_or_guard;
  let mut prefix_stmts:Vec<Statement>=Vec::new();
  if needs_whole{
   prefix_stmts.push(Statement::Let{name:scrutinee_var.clone(),ty:None,value:scrutinee.clone()});
  }
  for (check_idx,(alts,bindings)) in or_type_checks.into_iter().enumerate(){
   prefix_stmts.push(self.build_or_binding_type_check(&scrutinee_var,&id,check_idx,alts,&bindings)?);
  }
  if !prefix_stmts.is_empty(){
   let subject=if needs_whole{
    if has_alias{
     // Alias arms retain the original owned subject. Match a probe clone,
     // not the value that the selected arm is about to consume.
     Expr::Call{callee:Box::new(Expr::Variable("clone".into())),arguments:vec![Expr::Variable(scrutinee_var.clone())]}
    }else{
     Expr::Variable(scrutinee_var.clone())
    }
   }else{
    scrutinee
   };
   let inner=self.lower_list_case(subject,arms,&id)?;
   prefix_stmts.push(Statement::Expr(inner));
   Ok(Expr::Case{
    scrutinee:Box::new(Expr::Boolean(true)),
    arms:vec![MatchArm{
     pattern:Pattern::Wildcard,
     body:prefix_stmts,
    }],
   })
  }else{
   self.lower_list_case(scrutinee,arms,&id)
  }
 }
 fn receive_expression(&mut self)->Result<Expr,Diagnostic>{
  if !proc_syntax::is_legacy_ref_receive(&self.tokens[self.pos+1..]){
   return self.mailbox_receive_expression();
  }
  let position=self.current().span.start;
  let id=self.binding_id();
  self.expect("receive")?;
  let reference=self.expression(0)?;
  let selector=if self.eat(","){Some(self.expression(0)?)}else{None};
  self.expect("of")?;
  let reply=format!("{RECEIVE_BINDING_PREFIX}{position}");
  let mut has_alias=false;
  let mut arms=Vec::new();
  let on_error=loop{
   let (pattern,alias)=self.receive_reply_pattern()?;
   let mut arm=self.pattern_branch(pattern,false)?;
   let handles_reply=arm.is_catch_all();
   if let Some(alias)=alias{
    arm.bind_reply(alias,&reply);
    has_alias=true;
   }
   arms.push(arm);
   self.eat_migrated_trailing_semi_before("after");
   if self.at("after"){break None;}
   if !self.eat(";"){return self.fail("expected ; or an after clause following receive reply branch");}
   if self.at("after"){return self.fail("unexpected trailing ';' before 'after'");}
   // A final Err after an unconditional binding handles request failure.
   // In the reply clauses themselves Err can match a Result payload.
   if handles_reply&&self.at("Err"){
    let pattern=self.shallow_variant_pattern()?;
    self.expect("->")?;
    let body=self.branch_body(false)?;
    self.eat_migrated_trailing_semi_before("after");
    if self.at(";"){return self.fail("unexpected trailing ';' before 'after'");}
    break Some(MatchArm{pattern,body});
   }
  };
  self.expect("after")?;
  let timeout=self.expression(0)?;
  self.expect("->")?;
  let on_timeout=self.branch_body(false)?;
  self.eat_migrated_trailing_semi_before("end");
  if self.at(";"){return self.fail("unexpected trailing ';' before 'end'");}
  self.expect("end")?;
  let call=if let Some(selector)=selector{
   Expr::Call{callee:Box::new(Expr::Variable("receive".into())),arguments:vec![reference,selector,timeout]}
  }else{
   self.inferred_receives=true;
   receive_selectors::unresolved(position,reference,timeout)
  };
  let on_reply=if arms.len()==1&&arms[0].is_catch_all(){
   arms.pop().expect("one receive reply arm").body
  }else{
   let mut subject=Expr::Variable(reply.clone());
   if has_alias{subject=Expr::Call{callee:Box::new(Expr::Variable("clone".into())),arguments:vec![subject]};}
   vec![Statement::Expr(self.lower_list_case(subject,arms,&id)?)]
  };
  let match_reply=|scrutinee| Expr::Case{scrutinee:Box::new(scrutinee),arms:vec![
   MatchArm{pattern:Pattern::Variant{name:"Some".into(),binding:Some(reply)},body:on_reply},
   MatchArm{pattern:Pattern::Variant{name:"None".into(),binding:None},body:on_timeout},
  ]};
  if let Some(error)=on_error{
   let binding=format!("{RECEIVE_BINDING_PREFIX}{position}_option");
   Ok(Expr::Case{scrutinee:Box::new(call),arms:vec![
    MatchArm{pattern:Pattern::Variant{name:"Ok".into(),binding:Some(binding.clone())},
     body:vec![Statement::Expr(match_reply(Expr::Variable(binding)))]},
    error,
   ]})
  }else{
   Ok(match_reply(Expr::Unary{operator:"try".into(),operand:Box::new(call)}))
  }
 }
 fn pattern_branch(&mut self,pattern:list_patterns::CasePattern,braces:bool)->Result<list_patterns::CaseArm,Diagnostic>{
  let guard=if self.eat("when"){Some(self.expression(0)?)}else{None};
  self.expect("->")?;
  let body=self.branch_body(braces)?;
  Ok(list_patterns::CaseArm{pattern,guard,body})
 }
 fn branch_body(&mut self,braces:bool)->Result<Vec<Statement>,Diagnostic>{
  if braces&&self.at("{")&&!self.starts_tuple_statement()&&!self.starts_pattern_assignment()||self.at("begin"){
   return self.block_tail(BlockTail::Value);
  }
  let mut expressions=Vec::new();
  loop{
   if self.at("while")||self.at("for"){
    expressions.push(self.statement()?);
   }else if self.starts_defer_statement(){
    expressions.push(self.parse_defer_arrow()?);
   }else if self.starts_return_statement(){
    expressions.push(self.parse_inline_return()?);
    break;
   }else if self.eat("break"){
    expressions.push(self.parse_loop_jump(true,false)?);
    break;
   }else if self.eat("continue"){
    expressions.push(self.parse_loop_jump(false,false)?);
    break;
   }else if self.starts_pattern_assignment(){
    expressions.extend(self.pattern_bindings()?);
   }else if self.at("if"){
    let conditional=self.conditional()?;
    if self.has_if_expression_suffix(){
     let value=conditional.into_value().ok_or_else(||Diagnostic{
      span:self.current().span.clone(),message:"an if expression requires a final _ branch or true condition".into(),
     })?;
     expressions.push(Statement::Expr(self.expression_tail(value,0,false)?));
    }else if !self.at(",")&&conditional.has_value(){
     expressions.push(Statement::Expr(conditional.into_value().unwrap()));
    }else{
     expressions.push(conditional.into_statement());
    }
   }else{
    expressions.push(Statement::Expr(self.expression(0)?));
   }
   if self.eat(","){
    if self.at(";")||self.at("end")||self.at("after")||self.at("catch"){
     if Self::is_migrating(){
      let comma=self.tokens[self.pos-1].span.clone();
      self.record_migration_edit(comma,"");
      break;
     }
     return self.fail("unexpected trailing ',' at end of branch");
    }
    continue;
   }
   break;
  }
  Ok(expressions)
 }
 fn branch_statement(statement:Statement,tail:&BlockTail,last:bool)->Statement{
  match statement{
   Statement::Expr(Expr::Case{scrutinee,arms}) if !(last&&matches!(tail,BlockTail::Value))=>
    Self::lower_case(*scrutinee,arms,last&&matches!(tail,BlockTail::Return)),
   other=>other,
  }
 }
 fn lower_case(scrutinee:Expr,mut arms:Vec<MatchArm>,returns_value:bool)->Statement{
  for arm in &mut arms{
   if let Some(tail)=arm.body.pop(){
    arm.body.push(match tail{
     Statement::Expr(Expr::Case{scrutinee,arms})=>Self::lower_case(*scrutinee,arms,returns_value),
     Statement::Expr(value) if returns_value&&!Self::is_defer_expr(&value)=>Statement::Return(Some(value)),
     statement=>statement,
    });
   }
  }
  Statement::Match{scrutinee,arms}
 }
 fn conditional(&mut self)->Result<Conditional,Diagnostic>{
  self.expect("if")?;
  let mut tests=Vec::new();
  loop {
   let condition=if self.eat("_"){None}else{Some(self.expression(0)?)};
   self.expect("->")?;
   let body=self.branch_body(false)?;
   self.eat_migrated_trailing_semi_before("end");
   let finished=self.eat("end");
   match condition {
    None if !finished=>return self.fail("the _ branch must be last in if"),
    None if finished=>return Ok(Conditional{tests,fallback:Some(body)}),
    Some(condition)=>tests.push((condition,body)),
    None=>unreachable!(),
   }
   if finished{return Ok(Conditional{tests,fallback:None});}
   self.expect(";")?;
   if self.at("end"){return self.fail("unexpected trailing ';' before 'end'");}
  }
 }
 fn if_value(condition:Expr,then_body:Vec<Statement>,else_body:Vec<Statement>)->Expr{
  Expr::Case{scrutinee:Box::new(condition),arms:vec![
   MatchArm{pattern:Pattern::Bool(true),body:then_body},
   MatchArm{pattern:Pattern::Bool(false),body:else_body},
  ]}
 }
 fn statement(&mut self)->Result<Statement,Diagnostic>{
  let stmt_start=self.current().span.start;
  let span_idx=if let (Some(loc),Some(spans))=(self.source_loc(stmt_start),&mut self.current_spans){
   let idx=spans.statements.len();
   spans.statements.push(loc);
   Some(idx)
  }else{None};
  let result=self.statement_inner();
  if let Some(idx)=span_idx{
   let stmt_end=self.prev_token_end(stmt_start);
   if let (Some(loc),Some(spans))=(self.source_span(stmt_start,stmt_end),&mut self.current_spans){
    if let Some(slot)=spans.statements.get_mut(idx){*slot=loc;}
   }
  }
  result
 }
 fn statement_inner(&mut self)->Result<Statement,Diagnostic>{
  if self.at("case")||starts_receive_block(&self.tokens[self.pos..]){
   let case=self.expression(0)?;
   self.eat(";");
   return Ok(Statement::Expr(case));
  }
  if self.starts_return_statement(){
   self.advance();
   if self.eat(";"){return Ok(Statement::Return(None));}
   let value=self.expression(0)?;self.expect(";")?;
   if let Expr::Case{scrutinee,arms}=value{return Ok(Self::lower_case(*scrutinee,arms,true));}
   return Ok(Statement::Return(Some(value)));
  }
  if self.at("if"){
   let conditional=self.conditional()?;
   let suffix=matches!(self.current().kind,Kind::Symbol(
    "?"|"??"|"("|"."|"["|"="|"+="|"-="|"*="|"/="|"%="|"=="|"!="|"<"|"<="|">"|">="|"+"|"-"|"*"|"/"|"%"|"|>"|"|>>")|Kind::Keyword("andalso"|"orelse"|"band"|"bor"|"bxor"|"bsl"|"bsr"));
   if suffix {
    let value=conditional.into_value().ok_or_else(||Diagnostic{
     span:self.current().span.clone(),message:"an if expression requires a final _ branch or true condition".into(),
    })?;
    let expression=self.expression_tail(value,0,false)?;
    if !self.eat(";")&&!self.at("}")&&!self.at("end"){return self.fail("expected semicolon");}
    return Ok(Statement::Expr(expression));
   }
   self.eat(";");
   if (self.at("}")||self.at("end"))&&conditional.has_value(){
    return Ok(Statement::Expr(conditional.into_value().expect("value has a fallback")));
   }
   return Ok(conditional.into_statement());
  }
  if self.eat("while"){
   let label=self.eat_loop_label(false)?;
   let condition=self.expression_context(0,true)?;
   self.push_loop_frame(label)?;
   let body=self.loop_body();
   let frame=self.loop_stack.pop().unwrap();
   let body=body?;
   return Ok(self.wrap_loop_frame(Statement::While{condition,body},frame));
  }
  if self.eat("for"){
   let label=self.eat_loop_label(true)?;
   let name=self.binding_name()?;
   self.expect("in")?;
   let (start,moved_tmp)=self.parse_traversal_iterable(true)?;
   if moved_tmp.is_none(){
    let inclusive=if self.eat("..="){Some(true)}else if self.eat(".."){Some(false)}else{None};
    if let Some(inclusive)=inclusive{
     let end=self.expression_context(0,true)?;
     let step=if self.eat("by"){Some(self.expression_context(0,true)?)}else{None};
     self.push_loop_frame(label)?;
     let body=self.loop_body();
     let frame=self.loop_stack.pop().unwrap();
     let body=body?;
     let loop_stmt=if let Some(step)=step{
      self.desugar_stepped_range_for(name,start,end,step,inclusive,body)
     }else{self.desugar_range_for(name,start,end,inclusive,body)};
     return Ok(self.wrap_loop_frame(loop_stmt,frame));
    }
   }
   self.push_loop_frame(label)?;
   let body=self.loop_body();
   let frame=self.loop_stack.pop().unwrap();
   let body=body?;
   let loop_stmt=if let Some(tmp)=moved_tmp{
    Statement::Block(vec![
     Statement::Let{name:tmp.clone(),ty:None,value:start},
     Statement::For{name,iterable:Expr::Variable(tmp),body},
    ])
   }else{Statement::For{name,iterable:start,body}};
   return Ok(self.wrap_loop_frame(loop_stmt,frame));
  }
  if self.starts_defer_statement(){return self.parse_defer_statement();}
  if self.eat("break"){return self.parse_loop_jump(true,true);}
  if self.eat("continue"){return self.parse_loop_jump(false,true);}
  if self.at("{")&&!self.starts_tuple_statement()||self.at("begin"){return Ok(Statement::Block(self.block()?));}
  let expression=self.expression(0)?;
  Ok(Statement::Expr(expression))
 }
 fn eat_loop_label(&mut self,is_for:bool)->Result<Option<String>,Diagnostic>{
  let Some(Token{kind:Kind::Ident(name),..})=self.tokens.get(self.pos) else{return Ok(None);};
  let Some(Token{kind:Kind::Symbol(":"),span:colon_span})=self.tokens.get(self.pos+1) else{return Ok(None);};
  if !is_for{
   // Distinguish `while mod:func()` (tight colon before a call) from `while outer: cond`.
   let tight_call=matches!(
    (self.tokens.get(self.pos+2),self.tokens.get(self.pos+3)),
    (Some(Token{kind:Kind::Ident(_),span:next_span}),Some(Token{kind:Kind::Symbol("("),..}))
     if colon_span.end==next_span.start
   );
   if tight_call{return Ok(None);}
  }
  let label=name.clone();
  self.pos+=2;
  Ok(Some(label))
 }
 fn push_loop_frame(&mut self,label:Option<String>)->Result<(),Diagnostic>{
  if let Some(ref lbl)=label{
   if self.loop_stack.iter().any(|f|f.label.as_deref()==Some(lbl.as_str())){
    return self.fail(format!("duplicate active loop label `{lbl}`"));
   }
  }
  let flag_var=label.as_ref().map(|_|{let id=self.next_sugar_id();format!("__cel_lbl_{id}")});
  self.loop_stack.push(LoopFrame{label,flag_var,flag_used:false,used_outer:Vec::new()});
  Ok(())
 }
 fn parse_loop_jump(&mut self,is_break:bool,require_semi:bool)->Result<Statement,Diagnostic>{
  let label=if let Kind::Ident(name)=&self.current().kind{
   let is_receive_after=matches!(name.as_str(),"after"|"catch")&&!self.loop_stack.iter().any(|f|f.label.as_deref()==Some(name.as_str()));
   if is_receive_after{None}else{let lbl=name.clone();self.advance();Some(lbl)}
  }else{None};
  if require_semi{self.expect(";")?;}
  let Some(lbl)=label else{
   return Ok(if is_break{Statement::Break}else{Statement::Continue});
  };
  let Some(idx)=self.loop_stack.iter().rposition(|f|f.label.as_deref()==Some(lbl.as_str())) else{
   return self.fail(format!("unknown loop label `{lbl}`"));
  };
  if idx+1==self.loop_stack.len(){
   return Ok(if is_break{Statement::Break}else{Statement::Continue});
  }
  let flag=self.loop_stack[idx].flag_var.clone().expect("labeled loop has flag_var");
  self.loop_stack[idx].flag_used=true;
  for frame in &mut self.loop_stack[idx+1..]{
   if !frame.used_outer.contains(&flag){frame.used_outer.push(flag.clone());}
  }
  Ok(Statement::Block(vec![
   Statement::Expr(Expr::Binary{
    operator:"=".into(),
    left:Box::new(Expr::Variable(flag)),
    right:Box::new(Expr::Integer(if is_break{1}else{2})),
   }),
   Statement::Break,
  ]))
 }
 fn wrap_loop_frame(&self,loop_stmt:Statement,frame:LoopFrame)->Statement{
  let mut stmts=Vec::new();
  if frame.flag_used{
   stmts.push(Statement::Let{
    name:frame.flag_var.expect("labeled loop has flag_var"),
    ty:Some(Type{name:"i64".into(),arguments:Vec::new()}),
    value:Expr::Integer(0),
   });
  }
  stmts.push(loop_stmt);
  let parent_flag=self.loop_stack.last().and_then(|f|f.flag_var.as_deref());
  for outer_flag in frame.used_outer{
   if parent_flag==Some(outer_flag.as_str()){
    stmts.push(Statement::If{
     condition:Expr::Binary{operator:"==".into(),left:Box::new(Expr::Variable(outer_flag.clone())),right:Box::new(Expr::Integer(1))},
     then_body:vec![Statement::Break],
     else_body:vec![Statement::If{
      condition:Expr::Binary{operator:"==".into(),left:Box::new(Expr::Variable(outer_flag.clone())),right:Box::new(Expr::Integer(2))},
      then_body:vec![
       Statement::Expr(Expr::Binary{operator:"=".into(),left:Box::new(Expr::Variable(outer_flag)),right:Box::new(Expr::Integer(0))}),
       Statement::Continue,
      ],
      else_body:Vec::new(),
     }],
    });
   }else{
    stmts.push(Statement::If{
     condition:Expr::Binary{operator:"!=".into(),left:Box::new(Expr::Variable(outer_flag)),right:Box::new(Expr::Integer(0))},
     then_body:vec![Statement::Break],
     else_body:Vec::new(),
    });
   }
  }
  if stmts.len()==1{stmts.pop().unwrap()}else{Statement::Block(stmts)}
 }

 fn list_expression(&mut self)->Result<Expr,Diagnostic>{
  if self.eat("]"){return Ok(Expr::Array(Vec::new()));}
  let first=self.expression(0)?;
  if self.eat("||"){
   return self.lower_list_comprehension(first);
  }
  if self.eat(";"){
   let count=match self.current().kind{
    Kind::Integer(n)=>usize::try_from(n).ok(),
    Kind::UnsignedInteger(n)=>usize::try_from(n).ok(),
    Kind::TypedInteger{value,..}=>usize::try_from(value).ok(),
    _=>None,
   }.ok_or_else(||Diagnostic{span:self.current().span.clone(),message:"repeat array length must be a nonnegative representable integer".into()})?;
   self.advance();self.expect("]")?;
   // Charge expanded nodes/bytes before allocating or cloning. All repeat
   // expressions (including nested repeats) share this compiler budget.
   let (nodes,bytes)=ast_budget::expr_usage(&first)?;
   let nodes=nodes.checked_mul(count).and_then(|n|self.repeat_nodes.checked_add(n))
    .ok_or_else(||Diagnostic{span:self.current().span.clone(),message:"repeat array AST node budget exceeded".into()})?;
   let bytes=bytes.checked_mul(count).and_then(|n|self.repeat_bytes.checked_add(n))
    .ok_or_else(||Diagnostic{span:self.current().span.clone(),message:"repeat array AST byte budget exceeded".into()})?;
   if nodes>ast_budget::MAX_AST_NODES||bytes>ast_budget::MAX_AST_BYTES{return self.fail("repeat array AST expansion budget exceeded");}
   self.repeat_nodes=nodes;self.repeat_bytes=bytes;
   let mut values=Vec::new();
   values.try_reserve_exact(count).map_err(|_|Diagnostic{span:self.current().span.clone(),message:"repeat array allocation failed".into()})?;
   if count>0{
    values.extend(std::iter::repeat_with(||first.clone()).take(count-1));
    values.push(first);
   }
   return Ok(Expr::Array(values));
  }
  let mut values=vec![first];
  while self.eat(",")&&!self.at("]"){
   
   values.push(self.expression(0)?);
  }
  if self.eat("|"){
   if values.len()>ast_budget::MAX_AST_DEPTH/2{return self.fail("list tail construction exceeds AST depth budget");}
   let tail=self.expression(0)?;
   self.expect("]")?;
   return Ok(values.into_iter().rev().fold(tail,|tail,head|
    list_patterns::prepend(list_patterns::CONSTRUCT,head,tail)));
  }
  self.expect("]")?;Ok(Expr::Array(values))
 }
 fn struct_field_index_expression(&mut self)->Result<Expr,Diagnostic>{
  let name=self.qualified_name()?;
  self.expect(".")?;
  let field=self.name()?;
  Ok(Expr::Call{
   callee:Box::new(Expr::Variable(FIELD_INDEX_MARKER.into())),
   arguments:vec![Expr::Record{name,fields:vec![(field,Expr::UnsignedInteger(0))]}],
  })
 }
 fn map_expression(&mut self)->Result<Expr,Diagnostic>{
  self.expect("{")?;
  if self.eat("}"){return Ok(Expr::MapLiteral(Vec::new()));}
  let key=self.expression(0)?;self.expect("=>")?;let value=self.expression(0)?;
  if self.eat("||"){
   return self.lower_map_comprehension(key,value);
  }
  let mut values=vec![(key,value)];
  while self.eat(",")&&!self.at("}"){
   let key=self.expression(0)?;self.expect("=>")?;let value=self.expression(0)?;values.push((key,value));
  }
  self.expect("}")?;Ok(Expr::MapLiteral(values))
 }
 fn binary_expression(&mut self)->Result<Expr,Diagnostic>{
  let mut segments:Vec<(Expr,list_patterns::seg_spec::SegSpec,bool)>=Vec::new();
  let mut has_segmented=false;
  loop{
   if self.eat(">>"){
    if !has_segmented{
     return Ok(Expr::BinaryLiteral(segments.into_iter().map(|(e,_,_)|e).collect()));
    }
    return self.lower_segmented_binary(segments);
   }
   if self.eat("||"){
    return self.lower_binary_comprehension(segments,has_segmented);
   }
   let value=self.binary_segment_value()?;
   let is_str=matches!(value,Expr::String(_));
   let is_zero=Self::try_const_int_expr(&value)==Some(0);
   let (spec,saw_spec)=self.parse_binary_seg_spec_ext(is_str,is_zero)?;
   if spec.kind==list_patterns::seg_spec::SegKind::Float
    && spec.fixed_bit_width()==Some(32)
    && list_patterns::seg_spec::is_float_literal_expr(&value)
    && float::literal_value(float::FloatKind::F32,&value).is_none()
   {
    return self.fail("32-bit /float binary literal out of range");
   }
   if saw_spec||is_str||!spec.is_plain_u8(){has_segmented=true;}
   if is_zero && spec.kind==list_patterns::seg_spec::SegKind::Integer {
    if let Some(bits)=spec.fixed_bit_width().filter(|&b|b>64) {
     let mut rem=bits;
     while rem>0 {
      let chunk=rem.min(64);
      segments.push((
       Expr::UnsignedInteger(0),
       list_patterns::seg_spec::SegSpec{
        kind:list_patterns::seg_spec::SegKind::Integer,
        size:Some(list_patterns::seg_spec::SegSize::Const(chunk)),
        signed:false,
        little:false,
        unit:1,
       },
       true,
      ));
      rem-=chunk;
     }
     if self.eat(","){continue;}
     if !self.at("||")&&!self.at(">>"){return self.fail("expected comma, || or >> in binary");}
     continue;
    }
   }
   segments.push((value,spec,saw_spec));
   if self.eat(","){continue;}
   if !self.at("||")&&!self.at(">>"){return self.fail("expected comma, || or >> in binary");}
  }
 }
 fn expression_inner_paren(&mut self)->Result<Expr,Diagnostic>{
  let synthetic=self.synthetic_macro_group();
  self.advance();
  let bare_assign=matches!(self.current().kind,Kind::Ident(_))
   && matches!(self.tokens.get(self.pos+1).map(|t|&t.kind),Some(Kind::Symbol(s)) if *s=="=");
  if !synthetic&&((self.starts_pattern_assignment()&&!bare_assign)||self.at("while")||self.at("for")){
   let stmts=self.expr_block_body(")")?;
   Ok(Self::wrap_expr_block(stmts))
  }else{
   let first=self.expression(0)?;
   let sep_comma=!synthetic&&self.eat(",");
   let sep_semi=!synthetic&&!sep_comma&&self.at(";");
   if sep_semi&&!Self::is_migrating(){
    return self.fail("expression blocks `(stmt1, stmt2)` use ',' as separator, not ';'");
   }
   if sep_semi{
    let semi=self.current().span.clone();
    self.advance();
    self.record_migration_edit(semi,if self.at(")"){""}else{","});
   }
   if sep_comma&&self.at(")"){
    if Self::is_migrating(){
     let comma=self.tokens[self.pos-1].span.clone();
     self.record_migration_edit(comma,"");
    }else{
     return self.fail("unexpected trailing ',' before ')'");
    }
   }
   if sep_comma||sep_semi{
    let first_stmt=match first{
     Expr::Binary{operator,left,right} if operator=="=" && matches!(left.as_ref(),Expr::Variable(_))=>{
      let Expr::Variable(name)=*left else{unreachable!()};
      Statement::Let{
       name,
       ty:None,
       value:Expr::Call{
        callee:Box::new(Expr::Variable(list_patterns::MATCH_BIND.into())),
        arguments:vec![*right],
       },
      }
     }
     other=>Statement::Expr(other),
    };
    let mut stmts=vec![first_stmt];
    stmts.extend(self.expr_block_body(")")?);
    Ok(Self::wrap_expr_block(stmts))
   }else{
    self.expect(")")?;
    Ok(if synthetic{first}else{Expr::Group(Box::new(first))})
   }
  }
 }
 fn expression(&mut self,min_power:u8)->Result<Expr,Diagnostic>{
  self.expression_context(min_power,false)
 }
 fn expression_context(&mut self,min_power:u8,followed_by_block:bool)->Result<Expr,Diagnostic>{
  if self.expression_depth>=MAX_RECURSIVE_PARSE_DEPTH{return self.fail(format!("expression nesting exceeds {MAX_RECURSIVE_PARSE_DEPTH}"));}
  let expanding=self.macros.expanding();
  if expanding&&self.macros.expression_depth>=MAX_RECURSIVE_PARSE_DEPTH{return self.fail(format!("macro expression nesting exceeds {MAX_RECURSIVE_PARSE_DEPTH}"));}
  self.expression_depth+=1;
  if expanding{self.macros.expression_depth+=1;}
  let result=self.expression_inner(min_power,followed_by_block);
  if expanding{self.macros.expression_depth-=1;}
  self.expression_depth-=1;
  result
 }
 fn typed_integer_expr(value:u128,suffix:&'static str,negative:bool,span:Range<usize>)->Result<Expr,Diagnostic>{
  if negative&&suffix.starts_with('u'){
   return Err(Diagnostic{span,message:format!("cannot apply unary '-' to unsigned integer literal `{suffix}`")});
  }
  let inner=match suffix{
   "u8"|"u16"|"u32"=>Expr::Integer(value as i64),
   "u64"=>Expr::UnsignedInteger(value as u64),
   "u128"=>Expr::WideInteger(value),
   "i8"|"i16"|"i32"|"i64"=>{
    let bits:u32=match suffix{"i8"=>8,"i16"=>16,"i32"=>32,_=>64};
    let min_mag=1u128<<(bits-1);
    if (!negative&&value>=min_mag)||(negative&&value>min_mag){
     return Err(Diagnostic{span,message:format!("integer literal out of range for {suffix}")});
    }
    let signed=if negative{
     if value==(1u128<<63){i64::MIN}else{-(value as i64)}
    }else{value as i64};
    Expr::Integer(signed)
   }
   "i128"=>{
    let min_mag=1u128<<127;
    if (!negative&&value>=min_mag)||(negative&&value>min_mag){
     return Err(Diagnostic{span,message:"integer literal out of range for i128".into()});
    }
    if negative&&value>0{
     Expr::Unary{operator:"-".into(),operand:Box::new(Expr::WideInteger(value))}
    }else{
     Expr::WideInteger(value)
    }
   }
   _=>unreachable!(),
  };
  Ok(Expr::Unary{operator:format!("lit:{suffix}"),operand:Box::new(inner)})
 }
 fn typed_integer_pattern(value:u128,suffix:&'static str,negative:bool,span:Range<usize>)->Result<Pattern,Diagnostic>{
  if negative&&suffix.starts_with('u'){
   return Err(Diagnostic{span,message:format!("cannot apply unary '-' to unsigned integer pattern `{suffix}`")});
  }
  match suffix{
   "u64"=>Ok(Pattern::UnsignedInteger(value as u64)),
   "u8"|"u16"|"u32"=>Ok(Pattern::Integer(value as i64)),
   "i8"|"i16"|"i32"|"i64"=>{
    let bits:u32=match suffix{"i8"=>8,"i16"=>16,"i32"=>32,_=>64};
    let min_mag=1u128<<(bits-1);
    if (!negative&&value>=min_mag)||(negative&&value>min_mag){
     return Err(Diagnostic{span,message:format!("integer pattern out of range for {suffix}")});
    }
    let signed=if negative{
     if value==(1u128<<63){i64::MIN}else{-(value as i64)}
    }else{value as i64};
    Ok(Pattern::Integer(signed))
   }
   "i128"|"u128"=>Err(Diagnostic{span,message:format!("128-bit integer pattern `{suffix}` is not supported in match arms")}),
   _=>unreachable!(),
  }
 }
 fn wrap_expr_block(body:Vec<Statement>)->Expr{
  Expr::Case{
   scrutinee:Box::new(Expr::Boolean(true)),
   arms:vec![MatchArm{pattern:Pattern::Wildcard,body}],
  }
 }
 fn eat_expr_block_sep(&mut self,close:&str,stmt_end:usize,compound:bool)->Result<(),Diagnostic>{
  if self.at(","){
   let comma=self.current().span.clone();
   self.advance();
   if self.at(close){
    if Self::is_migrating(){
     self.record_migration_edit(comma,"");
     return Ok(());
    }
    return self.fail(format!("unexpected trailing ',' before '{close}'"));
   }
   return Ok(());
  }
  if self.at(";"){
   if Self::is_migrating(){
    let start=self.current().span.start;
    let mut end=self.current().span.end;
    self.advance();
    while self.at(";"){end=self.current().span.end;self.advance();}
    self.record_migration_edit(start..end,if self.at(close){""}else{","});
    return Ok(());
   }
   return self.fail("sequential blocks use ',' as separator, not ';'");
  }
  if self.at(close){return Ok(());}
  if Self::is_migrating()&&compound{
   self.record_migration_edit(stmt_end..stmt_end,",");
   return Ok(());
  }
  self.fail(format!("expected ',' or '{close}'"))
 }
 fn expr_block_body(&mut self,close:&str)->Result<Vec<Statement>,Diagnostic>{
  let mut statements=Vec::new();
  while !self.at(close)&&!self.eof(){
   let stmt_start=self.current().span.start;
   let mut compound=false;
   if self.at("{")&&matches!(self.tokens.get(self.pos+1).map(|t|&t.kind),Some(Kind::Symbol("}")))&&!self.brace_has_expression_suffix(){
    self.advance();self.advance();
    statements.push(Statement::Block(Vec::new()));
    compound=true;
   }else if self.starts_defer_statement(){
    statements.push(self.parse_defer_arrow()?);
    compound=self.pos>0&&matches!(self.tokens[self.pos-1].kind,Kind::Keyword("end")|Kind::Symbol("}"));
   }else if self.at("while")||self.at("for"){
    statements.push(self.statement()?);
    compound=true;
   }else if self.starts_return_statement(){
    statements.push(self.parse_inline_return()?);
   }else if self.eat("break"){
    statements.push(self.parse_loop_jump(true,false)?);
   }else if self.eat("continue"){
    statements.push(self.parse_loop_jump(false,false)?);
   }else if self.starts_pattern_assignment(){
    statements.extend(self.pattern_bindings()?);
   }else{
    statements.push(Statement::Expr(self.expression(0)?));
    compound=self.pos>0&&matches!(self.tokens[self.pos-1].kind,Kind::Keyword("end")|Kind::Symbol("}"));
   }
   let stmt_end=self.prev_token_end(stmt_start);
   self.eat_expr_block_sep(close,stmt_end,compound)?;
  }
  self.expect(close)?;
  Ok(statements)
 }
 fn expression_inner(&mut self,min_power:u8,followed_by_block:bool)->Result<Expr,Diagnostic>{
  let lhs=if self.at("?")||self.at("??"){self.macro_expression()?
  }else if self.at("case"){self.case_expression()?
  }else if self.eat("begin"){
   Self::wrap_expr_block(self.expr_block_body("end")?)
  }else if starts_receive_block(&self.tokens[self.pos..]){
   self.receive_expression()?
  }else if self.at("if"){
   let Some(value)=self.conditional()?.into_value() else{
    return self.fail("an if expression requires a final _ branch or true condition");
   };
   value
  }else if self.at("select"){
   if !matches!(self.tokens.get(self.pos+1).map(|token|&token.kind),Some(Kind::Symbol("("))){
    return self.fail("select is a reserved keyword; use select(...)");
   }
   self.advance();
   let arguments=self.call_arguments()?;
   Expr::Call{callee:Box::new(Expr::Variable("select".into())),arguments}
  }else if self.eat("fn"){self.anonymous()?
  }else if self.at("|"){self.short_lambda()?
  }else if self.eat("await"){
   Expr::Unary{operator:"await".into(),operand:Box::new(self.expression_context(25,followed_by_block)?)}
  }else if self.eat("&"){
   Expr::Unary{operator:"&".into(),operand:Box::new(self.expression_context(25,followed_by_block)?)}
  }else if self.eat("-"){
   // Only i64::MIN has a decimal magnitude beyond i64::MAX that
   // is representable after applying a leading minus.
   if matches!(self.current().kind,Kind::UnsignedInteger(n)
      if n==i64::MAX as u64+1){
    self.advance();
    Expr::Integer(i64::MIN)
   }else if let Kind::TypedInteger{value,suffix}=self.current().kind{
    let span=self.current().span.clone();
    self.advance();
    Self::typed_integer_expr(value,suffix,true,span)?
   }else{
    Expr::Unary{operator:"-".into(),operand:Box::new(self.expression_context(25,followed_by_block)?)}
   }
  }else if self.eat("not"){
   Expr::Unary{operator:"!".into(),operand:Box::new(self.expression_context(25,followed_by_block)?)}
  }else if self.eat("bnot"){
   Expr::Unary{operator:"bnot".into(),operand:Box::new(self.expression_context(25,followed_by_block)?)}
  }else if self.eat("["){self.list_expression()?
  }else if self.at("{")&&self.is_brace_statement_block(){
   let stmts=if Self::is_migrating()&&!self.is_brace_statement_block_without_semis(self.pos){
    self.migrating_brace_to_begin_block(BlockTail::Value)?
   }else{
    self.comma_brace_block_tail(BlockTail::Value)?
   };
   Self::wrap_expr_block(stmts)
  }else if self.eat("{"){self.tuple_literal()?
  }else if self.eat("#"){
   if self.at("{"){self.map_expression()?}else{self.struct_field_index_expression()?}
  }else if self.eat("<<"){self.binary_expression()?
  }else if let Some(actor_call)=self.try_actor_call_sugar()?{
   return self.expression_tail(actor_call,min_power,followed_by_block);
  }else if syntax_boundaries::starts_try_block(&self.tokens[self.pos..]){
   self.try_expression()?
  }else if self.starts_maybe_expression(){
   self.maybe_expression()?
  }else if self.at("("){
   self.expression_inner_paren()?
  }else{
   let token=self.current().clone();self.advance();
   match token.kind{
    Kind::Integer(value)=>Expr::Integer(value),
    Kind::UnsignedInteger(value)=>Expr::UnsignedInteger(value),
    Kind::WideInteger(value)=>Expr::WideInteger(value),
    Kind::TypedInteger{value,suffix}=>Self::typed_integer_expr(value,suffix,false,token.span)?,
    Kind::Float(value)=>Expr::Float(value),
    Kind::String(value)=>self.string_expression(value,token.span)?,
    Kind::Atom(value)=>Expr::Atom(value),
    Kind::Char(value)=>Expr::Char(value),
    Kind::Ident(name) if name=="true"=>Expr::Boolean(true),
    Kind::Ident(name) if name=="false"=>Expr::Boolean(false),
    Kind::Ident(name) if matches!(name.as_str(),"break"|"continue"|"for"|"in")=>
     return Err(Diagnostic{span:token.span,message:"reserved loop control keyword is not an identifier".into()}),
    Kind::Ident(mut name)=>{
     // Erlang-style cross-module call / constant: `mod:func(...)` or `mod:CONST`.
     // Built-in collection modules (`vec:`, `maps:`, `str:`, `binary:`) map directly
     // to their canonical runtime builtins so they work in single-file, JIT and AOT.
     if self.at(":")&&matches!(self.tokens.get(self.pos+1).map(|t|&t.kind),Some(Kind::Ident(_) | Kind::Keyword("select"))){
      self.advance();
      let member=if self.eat("select"){"select".to_owned()}else{self.name()?};

      let builtin_alias=match (name.as_str(), member.as_str()) {
       ("vec", "len") | ("maps", "len") | ("binary", "len") => Some("len".to_owned()),
       ("vec", "new" | "from" | "with_capacity" | "push" | "pop" | "insert" | "remove" |
        "clear" | "reverse" | "extend" | "truncate" | "swap" | "reserve" | "capacity" | "is_empty" | "clone") => Some(format!("vec_{member}")),
       ("maps", "new" | "get" | "at" | "put" | "has" | "remove" | "clear" | "is_empty") => Some(format!("map_{member}")),
       ("string", "len" | "eq" | "concat" | "slice" | "clone" | "push" | "insert" |
        "remove_range" | "replace_range" | "truncate" | "clear" |
        "contains" | "starts_with" | "ends_with" | "find" | "is_empty") => Some(format!("str_{member}")),
       ("binary", "new" | "push" | "extend" | "clear") => Some(format!("binary_{member}")),
       ("exception", "throw" | "raise") => Some(member.clone()),
       _ => None,
      };
      if let Some(target)=builtin_alias{
       Expr::Variable(target)
      }else if self.at("("){
       // A colon explicitly selects a module even if a local value has its name.
       Expr::Variable(format!("{name}::{member}"))
      }else{
       Expr::Field{base:Box::new(Expr::Variable(name)),name:member}
      }
     }else{
     let mut specialization=None;
     while self.eat("::"){
      if self.eat("<"){
       if specialization.is_some(){return self.fail("only one nominal specialization is allowed");}
       let mut arguments=Vec::new();
       loop{arguments.push(self.ty()?);if arguments.len()>8{return self.fail("too many nominal type arguments");}
if !self.eat(","){break;}}
       self.type_close()?;specialization=Some(Type{name:name.clone(),arguments});
      }else{name.push_str("::");name.push_str(&self.name()?);}
     }
     if name=="std::exception::throw"{name="throw".into();}
     else if name=="std::exception::raise"{name="raise".into();}
     // A typed binding can start with the same tokens as a record field
     // when a loop body directly follows an identifier.
     let next_state=self.code_change&&name=="State"&&specialization.is_none();
     if self.at("{")&&
        (next_state&&matches!(self.tokens.get(self.pos+1).map(|t|&t.kind),Some(Kind::Symbol("}")))||
         (!followed_by_block||self.brace_has_expression_suffix())&&
         (matches!(self.tokens.get(self.pos+1).map(|t|&t.kind),Some(Kind::Symbol("..")))||
          (matches!(self.tokens.get(self.pos+1).map(|t|&t.kind),Some(Kind::Symbol("}")))&&(self.struct_defaults.contains_key(&name)||name.contains("::")||specialization.is_some()||name.chars().next().is_some_and(char::is_uppercase)))||
          (matches!(self.tokens.get(self.pos+1).map(|t|&t.kind),Some(Kind::Ident(_)))&&
           matches!(self.tokens.get(self.pos+2).map(|t|&t.kind),Some(Kind::Symbol(":" | "," | "}")))))){
      self.advance();
      let mut fields=Vec::new();let mut seen=HashSet::new();
      while !self.at("}")&&!self.eof(){
       if self.eat(".."){
        let base_expr=self.expression(0)?;
        fields.push((lc_sugar::RECORD_BASE_FIELD.into(),base_expr));
        let _=self.eat(",");
        break;
       }
       
       let field=self.name()?;
       if !seen.insert(field.clone()){
        return self.fail(format!("duplicate record literal field: {field}"));
       }
       let value=if self.eat(":"){
        self.expression(0)?
       }else{
        Expr::Variable(field.clone())
       };
       fields.push((field,value));
       if !self.eat(","){break;}
      }
      self.expect("}")?;
      let name=if next_state{CODE_CHANGE_STATE.into()}else{name};
      let value=Expr::Record{name,fields};
      if let Some(ty)=specialization{Expr::Typed{ty,expression:Box::new(value)}}else{value}
     }else{
      let value=if let Some(constant)=self.constants.get(&name){
       Expr::Call{callee:Box::new(Expr::Variable(constant.name.clone())),arguments:vec![]}
      }else{Expr::Variable(name)};
      if let Some(ty)=specialization{Expr::Typed{ty,expression:Box::new(value)}}else{value}
     }
     }
    },
    _=>return Err(Diagnostic{span:token.span,message:"expected expression".into()}),
   }
  };
  self.expression_tail(lhs,min_power,followed_by_block)
 }
 fn brace_has_expression_suffix(&self)->bool{
  // A record in the header can contain an assignment as a field value.
  // A field access or an infix operator after its closing brace keeps
  // those braces in the expression, since neither starts a statement.
  let mut depth=1;
  for (index,token) in self.tokens.iter().enumerate().skip(self.pos+1){
   match token.kind{
    Kind::Symbol("{")=>depth+=1,
    Kind::Symbol("}")=>{
     depth-=1;
     if depth==0{
      let dot_field=matches!(&self.tokens[index+1..],[
       Token{kind:Kind::Symbol("."),span:dot},Token{kind:Kind::Ident(_),span:field},..
      ]if dot.end==field.start);
      return dot_field||matches!(self.tokens.get(index+1).map(|next|&next.kind),Some(
       Kind::Symbol("!"|"??"|"|>"|"|>>"|"=="|"!="|"<"|"<="|">"|">="|"+"|"*"|"/"|"%")|
       Kind::Keyword("andalso"|"orelse"|"band"|"bor"|"bxor"|"bsl"|"bsr")
      ));
     }
    }
    _=>{}
   }
  }
  false
 }
 fn call_arguments(&mut self)->Result<Vec<Expr>,Diagnostic>{
  self.expect("(")?;
  let mut arguments=Vec::new();
  while !self.at(")"){
   let is_adjacent_mod_call=self.tokens.get(self.pos+1).is_some_and(|colon|
    matches!(colon.kind,Kind::Symbol(":"))&&self.current().span.end==colon.span.start
     &&self.tokens.get(self.pos+2).is_some_and(|m|
      matches!(m.kind,Kind::Ident(_))&&colon.span.end==m.span.start
       &&matches!(self.tokens.get(self.pos+3).map(|t|&t.kind),Some(Kind::Symbol("(")))));
   let explicit_named=matches!(self.tokens.get(self.pos+1).map(|t|&t.kind),Some(Kind::Symbol("=>")));
   let legacy_colon_named=matches!(self.current().kind,Kind::Ident(_))
    &&matches!(self.tokens.get(self.pos+1).map(|t|&t.kind),Some(Kind::Symbol(":")))
    &&!is_adjacent_mod_call;
   if legacy_colon_named{
    return self.fail("named arguments use `=>` (e.g. f(name => value)), not `:`");
   }
   let is_named=matches!(self.current().kind,Kind::Ident(_))&&explicit_named;
   if is_named{
    let start=self.current().span.start;
    let param_name=self.name()?;
    self.expect("=>")?;
    let val=self.expression(0)?;
    let end=self.tokens[self.pos.saturating_sub(1)].span.end;
    arguments.push(Expr::Call{
     callee:Box::new(Expr::Variable(lc_sugar_ext::NAMED_ARG_MARKER.into())),
     arguments:vec![Expr::String(param_name),val,Expr::UnsignedInteger(start as u64),Expr::UnsignedInteger(end as u64),Expr::Boolean(true)],
    });
   }else{
    arguments.push(self.expression(0)?);
   }
   if !self.eat(","){break;}
  }
  self.expect(")")?;
  Ok(arguments)
 }
 fn expression_tail(&mut self,mut lhs:Expr,min_power:u8,followed_by_block:bool)->Result<Expr,Diagnostic>{
  let mut chain_depth=0usize;
  loop{
   if chain_depth>0&&self.expression_depth.saturating_add(chain_depth)>=ast_budget::MAX_AST_DEPTH{
    return self.fail(format!("AST nesting exceeds {}",ast_budget::MAX_AST_DEPTH));
   }
   chain_depth+=1;
   
   // Postfix propagation binds tighter than arithmetic and assignment.
   // It is represented as an explicit AST operator so that HIR can
   // validate its enclosing Option/Result return ABI before any
   // backend attempts a lowering.
   if self.at("?")&&30>=min_power{
    self.advance();
    lhs=Expr::Unary{operator:"try".into(),operand:Box::new(lhs)};
    continue;
   }
   if matches!(&self.current().kind,Kind::Ident(s) if s=="as")
    &&matches!(self.tokens.get(self.pos+1).map(|t|&t.kind),Some(Kind::Symbol("?")))
    &&20>=min_power
   {
    self.advance();self.advance();
    let target=self.name()?;
    lhs=self.desugar_checked_cast(lhs,&target)?;
    continue;
   }
   if self.at("(")&&30>=min_power{
    let call_offset=self.tokens[self.pos.saturating_sub(1)].span.start;
    let arguments=self.call_arguments()?;
    if arguments.is_empty(){
     if let Expr::Variable(name)=&mut lhs{
      if matches!(name.as_str(),"std::table::new"|"std::ordered_set_table::new"|"std::bag_table::new"|"std::duplicate_bag_table::new"){name.push_str("_unbounded");}
     }
    }
    if let Expr::Variable(name)=&lhs{
     let call_end=self.prev_token_end(call_offset);
     if let Some(loc)=self.source_span(call_offset,call_end){
      if let Some(spans)=&mut self.current_spans{spans.calls.push((name.clone(),loc));}
     }
    }
    lhs=Expr::Call{callee:Box::new(lhs),arguments};continue;
   }
   if self.at(".")&&30>=min_power&&self.tokens.get(self.pos+1).is_some_and(|next|
    matches!(next.kind,Kind::Ident(_))&&self.current().span.end==next.span.start){
    self.advance();let name=self.name()?;
    lhs=Expr::Field{base:Box::new(lhs),name};continue;
   }
   if self.at("[")&&30>=min_power{
    self.advance();
    let start=if self.at(".."){None}else{Some(Box::new(self.expression(0)?))};
    if self.eat(".."){
     let end=if self.at("]"){None}else{Some(Box::new(self.expression(0)?))};
     self.expect("]")?;
     lhs=Expr::Slice{base:Box::new(lhs),start,end};
    }else{
     self.expect("]")?;
     lhs=Expr::Index{base:Box::new(lhs),index:start.expect("index expression parsed")};
    }
    continue;
   }
   let (l,r,op)=match &self.current().kind{
    Kind::Symbol(op)=>match *op{
     "="|"+="|"-="|"*="|"/="|"%="=>(1,1,*op),
     "!"=>(2,2,*op),
     "??"=>(2,2,*op),
     "=="|"!="|"=:="| "=/="=>(6,7,*op),
     "<"|"<="|">"|">="=>(8,9,*op),
     "|>"|"|>>"=>(10,11,*op),
     "+"|"-"=>(12,13,*op),
     "*"|"/"|"%"=>(14,15,*op),
     _=>break,
    },
    // The existing AST operations also serve synthesized pattern guards.
    // Only the keyword spellings are accepted in ordinary source expressions.
    Kind::Keyword("orelse")=>(3,4,"||"),
    Kind::Keyword("andalso")=>(4,5,"&&"),
    Kind::Keyword(op@("bor"|"bxor"|"bsl"|"bsr"))=>(12,13,*op),
    Kind::Keyword(op@"band")=>(14,15,*op),
    _=>break,
   };
   if l<min_power{break;}
   if op=="??"{
    let binding=format!("{}{}",coalesce::PREFIX,self.next_sugar_id());
    self.advance();
    let fallback=self.expression_context(r,followed_by_block)?;
    lhs=self.fuse_coalesce_or_default(lhs,fallback,binding);
    continue;
   }
   self.advance();
   let rhs=self.expression_context(r,followed_by_block)?;
   lhs=if op=="|>"||op=="|>>"{self.pipe_call(lhs,rhs,op=="|>>")?}else if op=="!"{Expr::Call{callee:Box::new(Expr::Variable(proc_syntax::PROC_SEND_OP.into())),arguments:vec![lhs,rhs]}}else{Expr::Binary{operator:op.into(),left:Box::new(lhs),right:Box::new(rhs)}};
  }
  Ok(lhs)
 }
 fn pipe_expr_is_pure_literal(expr:&Expr)->bool{
  match expr{
   Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)|Expr::Float(_)
   |Expr::Boolean(_)|Expr::Atom(_)|Expr::Char(_)|Expr::String(_)=>true,
   Expr::Group(inner)=>Self::pipe_expr_is_pure_literal(inner),
   Expr::Unary{operator,operand} if matches!(operator.as_str(),"-"|"not"|"bnot")=>Self::pipe_expr_is_pure_literal(operand),
   _=>false,
  }
 }
 fn pipe_value_needs_direct_pass(value:&Expr)->bool{
  match value{
   Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)|Expr::Float(_)
   |Expr::Boolean(_)|Expr::Atom(_)|Expr::Char(_)|Expr::String(_)=>true,
   Expr::Array(elems)=>elems.iter().all(Self::pipe_expr_is_pure_literal),
   Expr::MapLiteral(entries)=>entries.iter().all(|(k,v)|Self::pipe_expr_is_pure_literal(k)&&Self::pipe_expr_is_pure_literal(v)),
   Expr::Variable(name)=>name=="None",
   Expr::Call{callee,..}=>matches!(callee.as_ref(),Expr::Variable(name) if matches!(name.as_str(),"Some"|"None"|"Ok"|"Err")),
   Expr::Unary{operator,..}=>operator=="&",
   Expr::Group(inner)=>Self::pipe_value_needs_direct_pass(inner),
   _=>false,
  }
 }
 fn pipe_call(&mut self,value:Expr,target:Expr,last:bool)->Result<Expr,Diagnostic>{
  self.pipe_call_inner(value,target,last,false)
 }
 fn pipe_call_inner(&mut self,value:Expr,target:Expr,last:bool,try_wrap:bool)->Result<Expr,Diagnostic>{
  let op=if last{"|>>"}else{"|>"};
  let wrap_try=|expr:Expr|if try_wrap{Expr::Unary{operator:"try".into(),operand:Box::new(expr)}}else{expr};
  match target{
   Expr::Call{callee,mut arguments}=>{
    if !last||arguments.is_empty()||arguments.iter().all(Self::pipe_expr_is_pure_literal)||Self::pipe_value_needs_direct_pass(&value){
     if last{arguments.push(value);}else{arguments.insert(0,value);}
     Ok(wrap_try(Expr::Call{callee,arguments}))
    }else{
     let binding=format!("__cel_pipe_{}",self.next_sugar_id());
     arguments.push(Expr::Variable(binding.clone()));
     Ok(Self::wrap_expr_block(vec![
      Statement::Let{name:binding,ty:None,value},
      Statement::Expr(wrap_try(Expr::Call{callee,arguments})),
     ]))
    }
   },
   callee @ (Expr::Variable(_)|Expr::Field{..})=>Ok(wrap_try(Expr::Call{callee:Box::new(callee),arguments:vec![value]})),
   Expr::Unary{operator,operand} if operator=="try"=>self.pipe_call_inner(value,*operand,last,true),
   Expr::Group(inner)=>Ok(Expr::Group(Box::new(self.pipe_call_inner(value,*inner,last,try_wrap)?))),
   _=>self.fail(format!("the right side of {op} must be a function call or callable name")),
  }
 }
 fn module_header(&mut self)->Result<Option<String>,Vec<Diagnostic>>{
  Ok(if self.eat("module"){
   let mut name=match self.name(){Ok(name)=>name,Err(e)=>return Err(vec![e])};
   while self.continues_dotted_module_path(){
    self.advance();
    let segment=match self.name(){Ok(n)=>n,Err(e)=>return Err(vec![e])};
    name.push('.');name.push_str(&segment);
   }
   if let Err(e)=self.expect_decl_period("module name"){return Err(vec![e]);}
   Some(name)
  }else{None})
 }
 fn program(&mut self)->Result<Program,Vec<Diagnostic>>{
  let module=self.module_header()?;
  self.macros.module=module.clone();
  let mut imports=Vec::new();
  let mut export_spec=exports::ExportSpec::default();
  loop{
   if starts_definition(&self.tokens[self.pos..]){
    if let Err(error)=self.macro_definition(){return Err(vec![error]);}
    continue;
   }
   if self.starts_export_directive(){
    if let Err(error)=self.parse_export_directive(&mut export_spec){return Err(vec![error]);}
    continue;
   }
   if self.starts_behaviour_directive(){
    match self.parse_behaviour_directive(){
     Ok(b)=>{if !self.behaviours.contains(&b){self.behaviours.push(b);}}
     Err(error)=>return Err(vec![error]),
    }
    continue;
   }
   if !self.eat("import"){break;}
   let path=(||->Result<String,Diagnostic>{
    let mut path=self.name()?;
    while self.continues_dotted_module_path(){
     self.advance();
     path.push('.');path.push_str(&self.name()?);
    }
    self.expect_decl_period("import path")?;
    Ok(path)
   })();
   let path=match path{Ok(name)=>name,Err(e)=>return Err(vec![e])};
   if imports.contains(&path){
    return Err(vec![Diagnostic{
     span:self.current().span.clone(),message:"duplicate module import".into()
    }]);
   }
   imports.push(path);
   if imports.len()>128{
    return Err(vec![Diagnostic{
     span:self.current().span.clone(),message:"too many module imports".into()
    }]);
   }
  }
  let mut items=Vec::new();let mut types=Vec::new();let mut traits=Vec::new();let mut impls=Vec::new();
  // Name uniqueness is per module, across functions, Actors and type
  // declarations. Keep an indexed set instead of rescanning every previous
  // declaration (quadratic on large generated source files).
  let mut item_names=HashSet::new();
  let mut non_fn_names:HashSet<String>=HashSet::new();
  let mut fn_arities:HashSet<(String,usize)>=HashSet::new();
  while !self.eof(){
   let start=self.pos;
   if starts_definition(&self.tokens[self.pos..]){
    if let Err(error)=self.macro_definition(){return Err(vec![error]);}
    continue;
   }
   if self.starts_export_directive(){
    if let Err(error)=self.parse_export_directive(&mut export_spec){return Err(vec![error]);}
    continue;
   }
   if self.starts_behaviour_directive(){
    match self.parse_behaviour_directive(){
     Ok(b)=>{if !self.behaviours.contains(&b){self.behaviours.push(b);}}
     Err(error)=>return Err(vec![error]),
    }
    continue;
   }
   let result=(||{
    if self.at("@"){return self.fail("declare the state version as actor Name version N");}
    if self.at("pub"){
     if Self::is_migrating(){self.eat_migrated_keyword("pub");}
     else{return self.fail("visibility is controlled by `export [...].` or `export_all.`, not `pub`");}
    }
    let async_flag=self.eat("async");
    if self.eat("const"){
     if async_flag{return self.fail("const cannot be async");}
     Ok(Declaration::Item(Item::Function(self.constant_decl()?)))
    }else if self.at("fn"){
     if Self::is_migrating(){
      self.eat_migrated_keyword("fn");
      Ok(Declaration::Item(Item::Function(self.function(true,async_flag,None)?)))
     }else{
      self.fail("function declarations do not use `fn`; write `name(params): Ret -> body.`")
     }
    }else if self.eat("trait"){
     if async_flag{return self.fail("trait cannot be async");}Ok(Declaration::Trait(self.trait_decl()?))
    }else if self.eat("impl"){
     if async_flag{return self.fail("impl cannot be async");}Ok(Declaration::Impl(self.impl_decl()?))
    }else if self.eat("struct"){
     if async_flag{return self.fail("struct cannot be async");}
     Ok(Declaration::Type(TypeDecl::Struct(self.struct_decl(true)?)))
    }else if self.eat("enum"){
     if async_flag{return self.fail("enum cannot be async");}
     Ok(Declaration::Type(TypeDecl::Enum(self.enum_decl(true)?)))
    }else if starts_type_alias(&self.tokens[self.pos..]){
     self.advance();
     if async_flag{return self.fail("type alias cannot be async");}
     let name=self.name()?;
     if name.starts_with("__cel_")||name=="Self"||type_aliases::builtin_type(&name){
      return self.fail(format!("reserved type alias name: {name}"));
     }
     let (type_params,bounds)=self.generic_params()?;
     if bounds.iter().any(Option::is_some){return self.fail("type alias parameters cannot have trait bounds");}
     self.expect("=")?;
     let target=self.ty()?;
     self.expect_decl_period("type alias")?;
     Ok(Declaration::Alias(TypeAlias{name,type_params,target,public:true}))
    }else if self.eat("actor"){
     if async_flag{return self.fail("actor cannot be async");}
     let mut actor=self.actor()?;
     let version=actor.state_version.unwrap_or(1);
     let mut sources=HashSet::new();
     for upgrade in &mut actor.upgrades{
      if upgrade.from==0||upgrade.from>=version||!sources.insert(upgrade.from){
       return self.fail(format!("code_change needs a distinct positive source version below {version}"));
      }
      upgrade.to=version;
     }
     Ok(Declaration::Item(Item::Actor(actor)))
    }else if matches!(self.current().kind,Kind::Ident(_)){
     Ok(Declaration::Item(Item::Function(self.function(true,async_flag,None)?)))
    }else{self.fail("expected function, actor, struct, enum or type alias")}
   })();
   match result{
    Ok(declaration)=>{
     // One source module must not publish two declarations under the
     // same name. Later lowering and project linking use name-keyed
     // symbol tables, so silently keeping both would be ambiguous.
     let (name,fn_arity)=match &declaration{
      Declaration::Item(Item::Function(function))=>{
       let raw=constant_name(&function.name);
       (raw.unwrap_or(&function.name), if raw.is_some(){None}else{Some(function.params.len())})
      }
      Declaration::Item(Item::Actor(actor))=>(actor.name.as_str(),None),
      Declaration::Type(TypeDecl::Struct(declaration))=>(declaration.name.as_str(),None),
      Declaration::Type(TypeDecl::Enum(declaration))=>(declaration.name.as_str(),None),
      Declaration::Alias(alias)=>(alias.name.as_str(),None),
      Declaration::Trait(t)=>(t.name.as_str(),None),
      Declaration::Impl(i)=>{impls.push(i.clone());continue;},
     };
     let is_duplicate=if let Some(arity)=fn_arity{
      // LC-05: Allow name/arity overloading among top-level non-main functions,
      // while rejecting duplicate (name, arity) or collision with types/actors.
      let collides_non_fn=non_fn_names.contains(name);
      let collides_main=name=="main"&&!item_names.insert(name.to_owned());
      let collides_same_arity=!fn_arities.insert((name.to_owned(),arity));
      item_names.insert(name.to_owned());
      collides_non_fn||collides_main||collides_same_arity
     }else{
      non_fn_names.insert(name.to_owned());
      !item_names.insert(name.to_owned())
     };
     if is_duplicate{
      self.diagnostics.push(Diagnostic{
       span:self.tokens[start].span.clone(),
       message:format!("duplicate top-level declaration: {name}"),
      });
     }else{
      match declaration{
       Declaration::Item(item)=>items.push(item),
       Declaration::Type(declaration)=>types.push(declaration),
       Declaration::Alias(alias)=>self.aliases.push(alias),
       Declaration::Trait(t)=>traits.push(t),Declaration::Impl(_)=>unreachable!(),
      }
     }
    },
    Err(err)=>{
     self.diagnostics.push(err);
     while !self.eof()&&!self.at("fn")&&!self.at("actor")&&
        !self.at("struct")&&!self.at("enum")&&!self.at("type")&&!self.at("trait")&&!self.at("impl"){self.advance();}
     if self.pos==start&&!self.eof(){self.advance();}
    }
   }
  }
  impls.extend(std::mem::take(&mut self.codec_impls));
  let behaviours=std::mem::take(&mut self.behaviours);
  if self.diagnostics.is_empty(){
   if let Err(err)=self.synthesize_proc_declarations(module.as_deref(),&mut imports,&mut items,&types,&behaviours){
    self.diagnostics.push(err);
   }
  }
  self.apply_exports(&export_spec,&mut items,&mut types);
  for item in &mut items{
   if let Item::Function(f)=item{
    if proc_syntax::is_gs_reply_meta(&f.name){f.public=true;}
   }
  }
  for function in std::mem::take(&mut self.lifted){
   if item_names.insert(function.name.clone()){items.push(Item::Function(function));}
   else if !items.iter().any(|i|matches!(i,Item::Function(existing)if *existing==function)){
    self.diagnostics.push(Diagnostic{span:0..0,message:"anonymous function identity collision".into()});
   }
  }
  if !self.diagnostics.is_empty(){return Err(std::mem::take(&mut self.diagnostics));}
  ast_budget::check_parts(&items,&types,&traits,&impls,&self.aliases).map_err(|e|vec![e])?;
  self.mangle_arity_declarations(&mut items);
  self.materialize_function_defaults(&mut items)?;
  record_lowering::materialize_defaults(&types,&mut self.struct_defaults,&mut items);
  if !self.diagnostics.is_empty(){return Err(std::mem::take(&mut self.diagnostics));}
  // Calls retain their source argument order until lexical/module resolution.
  // Finalization happens after module linking, alongside alias resolution.
  ast_budget::check_parts(&items,&types,&traits,&impls,&self.aliases).map_err(|e|vec![e])?;
  if self.diagnostics.is_empty(){Ok(Program{traits,impls,module,imports,types,items,aliases:std::mem::take(&mut self.aliases),spans:std::mem::take(&mut self.function_spans)})}
  else{Err(std::mem::take(&mut self.diagnostics))}
 }
}
/// Read a module declaration without expanding the body or needing its macro providers.
pub fn declared_module(source:&str)->Result<Option<String>,Vec<Diagnostic>>{
 let tokens=tokenize(source).map_err(|errors|errors.into_iter().map(|e|Diagnostic{span:e.span,message:e.message}).collect::<Vec<_>>())?;
 Parser::new(tokens).module_header()
}
pub fn parse(source:&str)->Result<Program,Vec<Diagnostic>>{
 parse_with_constants(source,false,&[])
}
/// Parse a synthetic snippet function while preserving its inferred tail value.
pub fn parse_snippet(source:&str)->Result<Program,Vec<Diagnostic>>{
 parse_with_constants(source,true,&[])
}
pub fn parse_with_constants(source:&str,snippet:bool,constants:&[Function])->Result<Program,Vec<Diagnostic>>{
 parse_source(source,SourceContext{file:"<source>",synthetic_prefix_bytes:0,snippet},constants,&MacroDefinitions::default()).map(|(program,_)|program)
}
pub fn parse_file(source:&str,path:&std::path::Path)->Result<Program,Vec<Diagnostic>>{
 parse_source(source,SourceContext{file:source_file_name(path),synthetic_prefix_bytes:0,snippet:false},&[],&MacroDefinitions::default()).map(|(program,_)|program)
}
/// Keep aliases available for a module linker to resolve in their declaring scope.
pub fn parse_module_file(source:&str,path:&std::path::Path)->Result<Program,Vec<Diagnostic>>{
 parse_module_file_with_macros(source,path,&MacroDefinitions::default()).map(|(program,_)|program)
}
/// Parse a module file with exported macros from already-loaded peer modules
/// available under `?module:MACRO`, returning both AST and this module's macros.
pub fn parse_module_file_with_macros(
 source:&str,path:&std::path::Path,external_macros:&MacroDefinitions,
)->Result<(Program,MacroDefinitions),Vec<Diagnostic>>{
 let context=SourceContext{file:source_file_name(path),synthetic_prefix_bytes:0,snippet:false};
 parse_shell_source(source,context,&[],external_macros,None,&ReplySelectors::new(),&[])
  .map(|(program,macros,_)|(program,macros))
}
pub fn parse_source(
 source:&str,context:SourceContext<'_>,constants:&[Function],macros:&MacroDefinitions,
)->Result<(Program,MacroDefinitions),Vec<Diagnostic>>{
 parse_source_with_parameters(source,context,constants,macros,None)
}
/// Parse source with the parameters supplied for a synthetic entry,
/// such as the retained locals of an interactive Shell submission.
pub fn parse_source_with_parameters(
 source:&str,context:SourceContext<'_>,constants:&[Function],macros:&MacroDefinitions,
 entry:Option<(&str,Vec<Parameter>)>,
)->Result<(Program,MacroDefinitions),Vec<Diagnostic>>{
 let tokens=lex_source(source)?;
 parse_source_tokens_with_parameters(source,context,constants,macros,entry,tokens)
}
/// Parse raw lexer tokens from this source when the caller has already
/// tokenized it for input validation. The usual parser budgets still apply.
pub fn parse_source_tokens(
 source:&str,context:SourceContext<'_>,tokens:Vec<Token>,
)->Result<(Program,MacroDefinitions),Vec<Diagnostic>>{
 parse_source_tokens_with_parameters(source,context,&[],&MacroDefinitions::default(),None,tokens)
}
fn parse_source_tokens_with_parameters(
 source:&str,context:SourceContext<'_>,constants:&[Function],macros:&MacroDefinitions,
 entry:Option<(&str,Vec<Parameter>)>,tokens:Vec<Token>,
)->Result<(Program,MacroDefinitions),Vec<Diagnostic>>{
 let env=ShellParseEnv{constants,macros,selectors:&ReplySelectors::new(),aliases:&[]};
 let (mut program,macros,_)=parse_shell_tokens(source,context,&env,entry,tokens)?;
 if program.imports.is_empty(){
  call_lowering::finalize_calls_diagnostics(&mut program)?;
  type_aliases::expand_after_calls(&mut program,&mut ReplySelectors::new()).map_err(|message|vec![Diagnostic{span:0..0,message}])?;
 }
 Ok((program,macros))
}
/// Reject compiler-generated identifiers in all source token streams, including
/// expressions nested in string interpolation.
fn validate_source_tokens(tokens:&[Token])->Result<(),Vec<Diagnostic>>{
 validate_source_tokens_for_file(tokens,"<macro>")
}
fn validate_source_tokens_for_file(tokens:&[Token],file:&str)->Result<(),Vec<Diagnostic>>{
 let is_bundled_std=(matches!(file,"process.cer"|"gen_server.cer"|"timer.cer"|"pg.cer")||file.starts_with("std/")||file.starts_with("std\\"))&&matches!(tokens.get(0..3),Some([Token{kind:Kind::Ident(m),..},Token{kind:Kind::Ident(mod_name),..},Token{kind:Kind::Symbol("."|";"),..}])if m=="module"&&matches!(mod_name.as_str(),"process"|"gen_server"|"timer"|"pg"));
 if let Some(token)=tokens.iter().find(|t|matches!(&t.kind,Kind::Ident(n)if is_anonymous_name(n)||is_inferred_lambda_type(n)||n.starts_with("__cel_heap_")||n.starts_with("__cel_trait_impl_")||call_lowering::is_default_helper(n)||n.contains(call_lowering::NAMED_ORDER_MARKER)||n.starts_with(record_lowering::UPDATE_PREFIX)||n.contains(DEFAULT_ARITY_MARKER)||n.contains("__cel_arity_")||n==lc_sugar_ext::NAMED_ARG_MARKER||n==lc_sugar_ext::DEFER_MARKER)){return Err(vec![Diagnostic{span:token.span.clone(),message:"anonymous compiler identifiers are reserved".into()}]);}
 if let Some(token)=tokens.iter().find(|t|matches!(&t.kind,Kind::Ident(n)if n.starts_with(RECEIVE_BINDING_PREFIX)||n.starts_with(receive_selectors::PREFIX)||(!is_bundled_std&&proc_syntax::is_proc_intrinsic(n))||proc_syntax::is_gs_reply_meta(n))){
  return Err(vec![Diagnostic{span:token.span.clone(),message:"receive compiler identifiers are reserved".into()}]);
 }
 if let Some(token)=tokens.iter().find(|t|matches!(&t.kind,Kind::Ident(n)if n.starts_with(TUPLE_TYPE)||n.starts_with(CONSTANT_PREFIX))){
  return Err(vec![Diagnostic{span:token.span.clone(),message:"tuple and constant compiler identifiers are reserved".into()}]);
 }
 if let Some(token)=tokens.iter().find(|t|matches!(&t.kind,Kind::Ident(n)if n.starts_with(list_patterns::PREFIX))){
  return Err(vec![Diagnostic{span:token.span.clone(),message:"list pattern compiler identifiers are reserved".into()}]);
 }
 if let Some(token)=tokens.iter().find(|t|matches!(&t.kind,Kind::Ident(n)if n.starts_with(coalesce::PREFIX))){
  return Err(vec![Diagnostic{span:token.span.clone(),message:"coalescing compiler identifiers are reserved".into()}]);
 }
 Ok(())
}
/// Parse a Shell entry and carry direct request selectors with its retained locals.
pub fn parse_shell_source(
 source:&str,context:SourceContext<'_>,constants:&[Function],macros:&MacroDefinitions,
 entry:Option<(&str,Vec<Parameter>)>,selectors:&ReplySelectors,aliases:&[TypeAlias],
)->Result<(Program,MacroDefinitions,ReplySelectors),Vec<Diagnostic>>{
 let tokens=lex_source(source)?;
 let env=ShellParseEnv{constants,macros,selectors,aliases};
 parse_shell_tokens(source,context,&env,entry,tokens)
}
fn lex_source(source:&str)->Result<Vec<Token>,Vec<Diagnostic>>{
 tokenize(source).map_err(|errors|errors.into_iter()
    .map(|e|Diagnostic{span:e.span,message:e.message}).collect())
}
struct ShellParseEnv<'a>{
 constants:&'a [Function],
 macros:&'a MacroDefinitions,
 selectors:&'a ReplySelectors,
 aliases:&'a [TypeAlias],
}
fn parse_shell_tokens(
 source:&str,context:SourceContext<'_>,env:&ShellParseEnv<'_>,
 entry:Option<(&str,Vec<Parameter>)>,tokens:Vec<Token>,
)->Result<(Program,MacroDefinitions,ReplySelectors),Vec<Diagnostic>>{
 let ShellParseEnv{constants,macros,selectors,aliases}=*env;
 if tokens.len()>ast_budget::MAX_SOURCE_TOKENS{return Err(vec![Diagnostic{span:0..source.len(),message:"source token budget exceeded".into()}]);}
 let tokens=match select_conditionals(&tokens,macros,context.synthetic_prefix_bytes)
    .map_err(|error|vec![error.diagnostic])?{
  std::borrow::Cow::Borrowed(_)=>tokens,
  std::borrow::Cow::Owned(selected)=>selected,
 };
 validate_source_tokens_for_file(&tokens,context.file)?;
 let mut parser=Parser::new(tokens);
 parser.snippet=context.snippet;
 parser.macros.source=source;
 parser.macros.file=context.file;
 parser.macros.source_start=context.synthetic_prefix_bytes;
 parser.macros.definitions=macros.clone();
 parser.prior_aliases=aliases;
 let start=context.synthetic_prefix_bytes;
 let input=source.get(start..).ok_or_else(||vec![Diagnostic{span:0..0,message:"invalid synthetic source prefix".into()}])?;
 parser.macros.line_starts.push(start);
 parser.macros.line_starts.extend(input.match_indices('\n').map(|(offset,_)|start+offset+1));
 parser.constants=constants.iter().filter_map(|function|constant_name(&function.name)
  .map(|name|(name.to_owned(),function.clone()))).collect();
 let mut program=parser.program()?;
 let entry_name=entry.as_ref().map(|(name,_)|*name);
 if let Some((name,parameters))=entry{
  if let Some(function)=program.items.iter_mut().find_map(|item|match item{
   Item::Function(function) if function.name==name=>Some(function),
   _=>None,
  }){
   function.params=parameters;
  }
 }
 ast_budget::validate_program(&program).map_err(|e|vec![e])?;
 bindings::resolve(&mut program);
 ast_budget::validate_program(&program).map_err(|e|vec![e])?;
 let selectors=if parser.inferred_receives||entry_name.is_some(){
  receive_selectors::resolve(&mut program,entry_name.map(|name|(name,selectors)))?
 }else{ReplySelectors::new()};
 Ok((program,parser.macros.definitions,selectors))
}
pub type MigrationEdit = (std::ops::Range<usize>, String);
std::thread_local!{
 static MIGRATE_EDITS:std::cell::RefCell<Option<Vec<MigrationEdit>>>=const{std::cell::RefCell::new(None)};
}
fn apply_migration_edits(source:&str,mut edits:Vec<MigrationEdit>)->Option<String>{
 edits.retain(|(span,_)|span.start<=span.end&&span.end<=source.len());
 if edits.is_empty(){return None;}
 edits.sort_by(|a,b|a.0.start.cmp(&b.0.start).then_with(||a.0.end.cmp(&b.0.end)));
 edits.dedup();
 let mut deduped:Vec<MigrationEdit>=Vec::with_capacity(edits.len());
 for edit in edits{
  if let Some(prev)=deduped.last(){
   if edit.0.start<prev.0.end{continue;}
  }
  deduped.push(edit);
 }
 let mut out=source.to_owned();
 for (span,rep) in deduped.into_iter().rev(){
  out.replace_range(span,&rep);
 }
 (out!=source).then_some(out)
}
/// Migrate legacy declarations, function heads/bodies, and block/branch punctuation
/// to pure Erlang `, / ; / .` style, verifying AST equivalence under the strict parser.
pub fn migrate_block_and_branch_punctuation(source:&str)->Result<Option<String>,Vec<Diagnostic>>{
 migrate_with_wrapper(source,"<migrate>",0,false,"","")
}
pub fn migrate_source_for_file(source:&str,file:&str)->Result<Option<String>,Vec<Diagnostic>>{
 migrate_with_wrapper(source,file,0,false,"","")
}
/// Migrate either a full `.cer` module/program or a Shell/eval snippet.
pub fn collect_source_or_snippet_migration_edits(
 source:&str,
)->Result<Vec<MigrationEdit>,Vec<Diagnostic>>{
 if let Ok((_,edits))=migrate_edits_with_wrapper(source,"<migrate>",0,false,"",""){
  return Ok(edits);
 }
 let actor_prefix="actor __CelMigrateActor {\n";
 if let Ok((_,edits))=migrate_edits_with_wrapper(source,"<migrate>",actor_prefix.len(),false,actor_prefix,"\n}"){
  return Ok(edits);
 }
 let ends_dot=tokenize(source).ok().is_some_and(|t|matches!(
  t.as_slice(),[..,Token{kind:Kind::Symbol("."),..},Token{kind:Kind::Eof,..}]
 ));
 if ends_dot{
  let prefix="__cel_migrate_entry() ->\n";
  if let Ok((_,edits))=migrate_edits_with_wrapper(source,"<migrate>",prefix.len(),true,prefix,""){
   return Ok(edits);
  }
 }
 let prefix="__cel_migrate_entry() -> {\n";
 migrate_edits_with_wrapper(source,"<migrate>",prefix.len(),true,prefix,"\n}.").map(|(_,edits)|edits)
}
pub fn migrate_source_or_snippet_punctuation(source:&str)->Result<Option<String>,Vec<Diagnostic>>{
 if let Ok((res,_))=migrate_edits_with_wrapper(source,"<migrate>",0,false,"",""){
  return Ok(res);
 }
 let actor_prefix="actor __CelMigrateActor {\n";
 if let Ok((res,_))=migrate_edits_with_wrapper(source,"<migrate>",actor_prefix.len(),false,actor_prefix,"\n}"){
  return Ok(res);
 }
 let ends_dot=tokenize(source).ok().is_some_and(|t|matches!(
  t.as_slice(),[..,Token{kind:Kind::Symbol("."),..},Token{kind:Kind::Eof,..}]
 ));
 if ends_dot{
  let prefix="__cel_migrate_entry() ->\n";
  if let Ok((res,_))=migrate_edits_with_wrapper(source,"<migrate>",prefix.len(),true,prefix,""){
   return Ok(res);
  }
 }
 let prefix="__cel_migrate_entry() -> {\n";
 migrate_edits_with_wrapper(source,"<migrate>",prefix.len(),true,prefix,"\n}.").map(|(res,_)|res)
}
fn strip_span_temp_ids(debug_repr:&str)->String{
 let bytes=debug_repr.as_bytes();
 let mut out=String::with_capacity(debug_repr.len());
 let mut i=0usize;
 while i<bytes.len(){
  if debug_repr[i..].starts_with("__cel_"){
   let start=i;
   i+=6;
   while i<bytes.len()&&(bytes[i].is_ascii_alphanumeric()||bytes[i]==b'_'){
    i+=1;
   }
   let ident=&debug_repr[start..i];
   if ident.starts_with("__cel_lambda_"){
    out.push_str("__cel_lambda_#");
   }else{
    let mut clean=String::with_capacity(ident.len());
    for (idx,seg) in ident.split('_').enumerate(){
     if idx>0{clean.push('_');}
     if !seg.is_empty()&&seg.bytes().all(|b|b.is_ascii_digit()){
      clean.push('#');
     }else{
      clean.push_str(seg);
     }
    }
    out.push_str(&clean);
   }
  }else{
   let ch=debug_repr[i..].chars().next().unwrap();
   out.push(ch);
   i+=ch.len_utf8();
  }
 }
 out
}
fn normalize_migration_edits(
 source:&str,mut edits:Vec<MigrationEdit>,
)->Vec<MigrationEdit>{
 edits.retain(|(span,_)|span.start<=span.end&&span.end<=source.len());
 edits.sort_by(|a,b|a.0.start.cmp(&b.0.start).then_with(||a.0.end.cmp(&b.0.end)));
 edits.dedup();
 let mut deduped:Vec<MigrationEdit>=Vec::with_capacity(edits.len());
 for edit in edits{
  if let Some(prev)=deduped.last(){
   if edit.0.start<prev.0.end{continue;}
  }
  deduped.push(edit);
 }
 deduped
}
fn normalize_expr_for_migration_eq(e:&mut Expr){
 if let Expr::Call{callee,arguments}=e{
  if let Expr::Variable(name)=callee.as_ref(){
   if name==proc_syntax::PROC_RECV_TRY_PEEK&&arguments.len()==2{
    if let Expr::String(k)=&mut arguments[1]{
     if let Some((_,arm_idx))=k.rsplit_once('_'){*k=format!("#_{arm_idx}");}
    }
   }else if name==proc_syntax::PROC_RECV_TAKE&&arguments.len()==1{
    if let Expr::String(k)=&mut arguments[0]{
     if let Some((_,arm_idx))=k.rsplit_once('_'){*k=format!("#_{arm_idx}");}
    }
   }else if name==lc_sugar_ext::NAMED_ARG_MARKER&&arguments.len()>=4{
    arguments[2]=Expr::UnsignedInteger(0);
    arguments[3]=Expr::UnsignedInteger(0);
   }
  }
 }
 ast_walk::children(e,&mut normalize_expr_for_migration_eq);
}
fn normalize_fn_for_migration_eq(f:&mut Function){
 if f.body.is_empty(){
  f.body.push(Statement::Block(Vec::new()));
 }
 if f.output.is_some()&&matches!(f.body.last(),Some(Statement::Expr(_)))&&f.body.last().is_some_and(|s|!Parser::is_defer_marker(s)){
  if let Some(Statement::Expr(v))=f.body.pop(){
   f.body.push(Statement::Return(Some(v)));
  }
 }
 ast_walk::block(&mut f.body,&mut normalize_expr_for_migration_eq);
}
fn normalize_program_for_migration_eq(p:&mut Program){
 p.spans.clear();
 for item in &mut p.items{
  match item{
   Item::Function(f)=>normalize_fn_for_migration_eq(f),
   Item::Actor(a)=>{
    for h in &mut a.handlers{normalize_fn_for_migration_eq(h);}
   }
  }
 }
 for t in &mut p.traits{
  for m in &mut t.methods{
   if m.has_default{normalize_fn_for_migration_eq(&mut m.function);}
  }
 }
 for i in &mut p.impls{
  for m in &mut i.methods{normalize_fn_for_migration_eq(m);}
 }
}
fn migrate_with_wrapper(
 source:&str,file:&str,offset:usize,snippet:bool,prefix:&str,suffix:&str,
)->Result<Option<String>,Vec<Diagnostic>>{
 migrate_edits_with_wrapper(source,file,offset,snippet,prefix,suffix).map(|(res,_)|res)
}
fn migrate_edits_with_wrapper(
 source:&str,file:&str,offset:usize,snippet:bool,prefix:&str,suffix:&str,
)->Result<(Option<String>,Vec<MigrationEdit>),Vec<Diagnostic>>{
 let wrapped=if prefix.is_empty()&&suffix.is_empty(){
  std::borrow::Cow::Borrowed(source)
 }else{
  std::borrow::Cow::Owned(format!("{prefix}{source}{suffix}"))
 };
 struct ResetGuard;
 impl Drop for ResetGuard{
  fn drop(&mut self){MIGRATE_EDITS.with(|c|*c.borrow_mut()=None);}
 }
 let _guard=ResetGuard;
 MIGRATE_EDITS.with(|c|*c.borrow_mut()=Some(Vec::new()));
 let ctx=SourceContext{file,synthetic_prefix_bytes:offset,snippet};
 let (old_ast,_)=parse_source(&wrapped,ctx,&[],&MacroDefinitions::default())?;
 let raw_edits=MIGRATE_EDITS.with(|c|c.borrow_mut().take()).unwrap_or_default();
 let edits=normalize_migration_edits(source,raw_edits);
 let Some(migrated)=apply_migration_edits(source,edits.clone())else{
  return Ok((None,Vec::new()));
 };
 let rewrapped=if prefix.is_empty()&&suffix.is_empty(){
  std::borrow::Cow::Borrowed(migrated.as_str())
 }else{
  std::borrow::Cow::Owned(format!("{prefix}{migrated}{suffix}"))
 };
 let strict_ctx=SourceContext{file,synthetic_prefix_bytes:offset,snippet};
 let (mut new_ast,_)=parse_source(&rewrapped,strict_ctx,&[],&MacroDefinitions::default())?;
 let mut old_clean=old_ast;
 normalize_program_for_migration_eq(&mut old_clean);
 normalize_program_for_migration_eq(&mut new_ast);
 if old_clean!=new_ast{
  let a=strip_span_temp_ids(&format!("{old_clean:?}"));
  let b=strip_span_temp_ids(&format!("{new_ast:?}"));
  if a!=b{
   return Err(vec![Diagnostic{span:0..source.len(),message:"migrated AST diverged from pre-migration AST".into()}]);
  }
 }
 Ok((Some(migrated),edits))
}
/// Bounded standalone type selector for concrete Actor entry points.
pub fn parse_type(source:&str)->Result<Type,Vec<Diagnostic>>{
 let tokens=tokenize(source).map_err(|errors|errors.into_iter().map(|e|Diagnostic{span:e.span,message:e.message}).collect::<Vec<_>>())?;
 let mut parser=Parser::new(tokens);
 let ty=parser.ty().map_err(|e|vec![e])?;
 if !parser.eof(){return Err(vec![Diagnostic{span:parser.current().span.clone(),message:"unexpected input after type selector".into()}]);}
 Ok(ty)
}
#[cfg(test)]
mod tests{
 use super::*;

 #[test]
 fn case_tail_returns_and_non_tail_case_joins() {
  let program = parse("pick(n:i64):i64 ->
   case n of 0 -> print_i64(n); _ -> print_i64(1) end,
   case n of 0 -> 42; _ -> begin doubled=n*2, doubled end end
  .").unwrap();
  let Item::Function(function) = &program.items[0] else { panic!("expected function") };
  let Statement::Match { arms, .. } = &function.body[0] else { panic!("expected case") };
  assert!(matches!(arms[0].body.last(), Some(Statement::Expr(_))));
  let Statement::Match { arms, .. } = &function.body[1] else { panic!("expected case") };
  assert!(arms.iter().all(|arm| matches!(arm.body.last(), Some(Statement::Return(Some(_))))));
 }

 #[test]
 fn block_and_case_keywords_are_reserved() {
  for keyword in ["begin", "end", "case", "of"] {
   assert!(parse(&format!("f() -> {keyword}=1.")).is_err(), "{keyword}");
   assert!(parse(&format!("{keyword}() {{}}")).is_err(), "{keyword}");
  }
  assert!(parse("f()->i64 { case 0 of 0 -> 42; _ -> 0 }").is_err());
  assert!(parse("f()->i64 { case 0 of 0 -> 42 _ -> 0 end }").is_err());
 }

 #[test]
 fn array_and_slice_type_syntax_has_one_canonical_ast(){
  let canonical=parse("value(input:[u64;32],view:[bool]):[u64;0] -> [].").unwrap();
  for source in [
   "value(input:Array<u64,32>,view:Slice<bool>):Array<u64,0> -> [].",
   "value(input:[u64;0x20],view:[bool]):[u64;0b0] -> [].",
   "value(input:Array<u64,0b100000>,view:Slice<bool>):Array<u64,0o0> -> [].",
  ]{assert_eq!(parse(source).unwrap(),canonical,"type spelling: {source}");}
  let Item::Function(function)=&canonical.items[0] else{panic!("function")};
  assert_eq!(function.params[0].ty,Type{name:"Array".into(),arguments:vec![
   Type{name:"u64".into(),arguments:vec![]},
   Type{name:"32".into(),arguments:vec![]},
  ]});
  assert_eq!(function.params[1].ty,Type{name:"Slice".into(),arguments:vec![
   Type{name:"bool".into(),arguments:vec![]},
  ]});
  assert_eq!(function.body,vec![Statement::Return(Some(Expr::Array(vec![])))]);
  // The existing >= split applies when an Array type ends immediately
  // before an assignment, without turning expression >= into two tokens.
  assert_eq!(parse("main() -> a:Array<u64,0>=[].").unwrap(),
   parse("main() -> a:Array<u64,0> = [].").unwrap());
 }
 #[test]
 fn array_literals_keep_nested_values_and_expression_precedence(){
  let ast=parse("values() -> items=[[1+2,3],[4,5,],],empty:[i64;0]=[].").unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!("function")};
  let Statement::Let{value:Expr::Array(rows),..}=&function.body[0] else{panic!("nested array")};
  assert_eq!(rows.len(),2);
  let Expr::Array(first)=&rows[0] else{panic!("row array")};
  assert!(matches!(&first[0],Expr::Binary{operator,left,right}
   if operator=="+"&&left.as_ref()==&Expr::Integer(1)&&right.as_ref()==&Expr::Integer(2)));
  assert_eq!(first[1],Expr::Integer(3));
  assert!(matches!(&function.body[1],Statement::Let{value:Expr::Array(values),..} if values.is_empty()));
 }
 #[test]
 fn indexing_and_all_half_open_slice_forms_preserve_optional_bounds(){
  let ast=parse(r#"
   values() ->
    full=a[..],tail=a[start..],head=a[..stop],
    part=a[start..stop],item=a[index+1],text="中文"[..]
   .
  "#).unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!("function")};
  for (index,has_start,has_end) in [(0,false,false),(1,true,false),(2,false,true),(3,true,true)]{
   let Statement::Let{value:Expr::Slice{base,start,end},..}=&function.body[index] else{panic!("slice")};
   assert_eq!(base.as_ref(),&Expr::Variable("a".into()));
   assert_eq!(start.as_ref().map(|e|e.as_ref()),has_start.then(||Expr::Variable("start".into())).as_ref());
   assert_eq!(end.as_ref().map(|e|e.as_ref()),has_end.then(||Expr::Variable("stop".into())).as_ref());
  }
  assert!(matches!(&function.body[4],Statement::Let{value:Expr::Index{index,..},..}
   if matches!(index.as_ref(),Expr::Binary{operator,..} if operator=="+")));
  assert!(matches!(&function.body[5],Statement::Let{value:Expr::Slice{base,start:None,end:None},..}
   if matches!(base.as_ref(),Expr::String(text) if text=="中文")));
 }
 #[test]
 fn indexing_and_slicing_chain_with_existing_postfix_operators(){
  let ast=parse("value():i64 -> make()[1..limit][0].value.").unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!("function")};
  let Statement::Return(Some(Expr::Field{base,name}))=&function.body[0] else{panic!("field")};
  assert_eq!(name,"value");
  let Expr::Index{base,index}=base.as_ref() else{panic!("index")};
  assert_eq!(index.as_ref(),&Expr::Integer(0));
  let Expr::Slice{base,start:Some(start),end:Some(end)}=base.as_ref() else{panic!("slice")};
  assert_eq!(start.as_ref(),&Expr::Integer(1));
  assert_eq!(end.as_ref(),&Expr::Variable("limit".into()));
  assert!(matches!(base.as_ref(),Expr::Call{..}));
 }
 #[test]
 fn fixed_array_lengths_are_not_limited_to_32(){
  for count in [0usize,32,33,1024]{
   let values=(0..count).map(|i|i.to_string()).collect::<Vec<_>>().join(",");
   assert!(parse(&format!("main() -> values=[{values}].")).is_ok());
   for ty in [format!("[u64;{count}]"),format!("Array<u64,{count}>")]{
    assert!(parse(&format!("main(input:{ty}) -> {{}}.")).is_ok());
   }
  }
  for source in [
   "fn main(input:[i64;-1]){}","fn main(input:[i64;18446744073709551615]){}",
   "fn main(input:[i64;N]){}","fn main(input:[i64;1+1]){}",
   "fn main(input:Array<i64,-1>){}","fn main(input:Array<i64,2,3>){}",
  ]{assert!(parse(source).is_err(),"invalid fixed length accepted: {source}");}
 }
 #[test]
 fn array_syntax_rejects_repeat_inclusive_ranges_and_empty_indices(){
  for source in [
   "fn main(){value=a[];}",
   "fn main(){value=a[1,2];}","fn main(){value=a[..=2];}",
   "fn main(){value=a[1..=2];}","fn main(){value=a[1..2..3];}",
   "fn main(){values=[1,,2];}","fn main(input:[i64;]){}",
  ]{assert!(parse(source).is_err(),"unsupported array syntax accepted: {source}");}
 }
 #[test]
 fn struct_enum_declarations_and_qualified_variants_preserve_ast(){
  let ast=parse(r#"
   module shapes.
   struct Point{x:i64,y:u64,}
   enum Choice{Empty,Value(Point),}
   build():Choice ->
    point:Point=Point{x:1,y:2},
    return Choice::Value(point)
   .
   empty():Choice -> Choice::Empty.
   read(choice:Choice):i64 ->
    case choice of
     Choice::Empty -> begin return 0 end;
     Choice::Value(point) -> begin return point.x end
    end
   .
  "#).unwrap();
  assert_eq!(ast.module.as_deref(),Some("shapes"));
  assert_eq!(ast.types.len(),2);
  let TypeDecl::Struct(point)=&ast.types[0] else{panic!("Point struct")};
  assert_eq!(point.name,"Point");assert!(point.public);
  assert_eq!(point.fields,vec![
   Parameter{name:"x".into(),ty:Type{name:"i64".into(),arguments:vec![]}},
   Parameter{name:"y".into(),ty:Type{name:"u64".into(),arguments:vec![]}},
  ]);
  let TypeDecl::Enum(choice)=&ast.types[1] else{panic!("Choice enum")};
  assert_eq!(choice.name,"Choice");assert!(choice.public);
  assert_eq!(choice.variants,vec![
   EnumVariant{name:"Empty".into(),payload:None},
   EnumVariant{name:"Value".into(),payload:Some(Type{name:"Point".into(),arguments:vec![]})},
  ]);
  let Item::Function(build)=&ast.items[0] else{panic!("build function")};
  assert!(matches!(&build.body[0],Statement::Let{value:Expr::Record{name,fields},..}
   if name=="Point"&&fields==&vec![("x".into(),Expr::Integer(1)),("y".into(),Expr::Integer(2))]));
  assert!(matches!(&build.body[1],Statement::Return(Some(Expr::Call{callee,arguments}))
   if matches!(callee.as_ref(),Expr::Variable(name) if name=="Choice::Value")&&
    arguments==&vec![Expr::Variable("point".into())]));
  let Item::Function(empty)=&ast.items[1] else{panic!("empty function")};
  assert_eq!(empty.body,vec![Statement::Return(Some(Expr::Variable("Choice::Empty".into())))]);
  let Item::Function(read)=&ast.items[2] else{panic!("read function")};
  let Statement::Match{arms,..}=&read.body[0] else{panic!("match statement")};
  assert_eq!(arms[0].pattern,Pattern::Variant{name:"Choice::Empty".into(),binding:None});
  assert_eq!(arms[1].pattern,Pattern::Variant{name:"Choice::Value".into(),binding:Some("point".into())});
 }
 #[test]
 fn record_literals_keep_nested_values_and_postfix_field_access(){
  let ast=parse(r#"
   struct Point{x:i64}
   struct Container{point:Point}
   make():Container -> Container{point:Point{x:7}}.
   get():i64 -> Point{x:9}.x.
  "#).unwrap();
  let Item::Function(make)=&ast.items[0] else{panic!("make function")};
  assert!(matches!(&make.body[0],Statement::Return(Some(Expr::Record{name,fields}))
   if name=="Container"&&matches!(&fields[0].1,Expr::Record{name,..} if name=="Point")));
  let Item::Function(get)=&ast.items[1] else{panic!("get function")};
  assert!(matches!(&get.body[0],Statement::Return(Some(Expr::Field{base,name}))
   if name=="x"&&matches!(base.as_ref(),Expr::Record{name,..} if name=="Point")));
 }
 #[test]
 fn record_lookahead_does_not_consume_control_flow_blocks(){
  let ast=parse(r#"
   run(flag:bool,value:Choice) ->
    if flag -> begin  end end,
    while flag{break},
    case value of Choice::Empty -> begin end; Choice::Value(point) -> begin end end
   .
   actor Worker{state{count:i64=0} Run() -> if true -> begin  end end,  return.}
  "#).unwrap();
  let Item::Function(run)=&ast.items[0] else{panic!("run function")};
  assert!(matches!(&run.body[0],Statement::If{condition:Expr::Variable(name),..} if name=="flag"));
  assert!(matches!(&run.body[1],Statement::While{condition:Expr::Variable(name),..} if name=="flag"));
  assert!(matches!(&run.body[2],Statement::Match{scrutinee:Expr::Variable(name),..} if name=="value"));
  assert!(matches!(&ast.items[1],Item::Actor(actor) if actor.handlers[0].message_id==Some(1)));
 }
 #[test]
 fn type_declarations_share_the_top_level_symbol_namespace(){
  for source in [
   "struct Point{x:i64} struct Point{y:u64}",
   "enum Choice{Empty} enum Choice{Value(i64)}",
   "struct Value{x:i64} enum Value{Empty}",
   "enum Value{Empty} struct Value{x:i64}",
   "Point() -> {}. struct Point{x:i64}",
   "struct Point{x:i64} Point() -> {}.",
   "actor Choice{} enum Choice{Empty}",
   "enum Choice{Empty} actor Choice{}",
  ]{
   let errors=parse(source).unwrap_err();
   assert!(errors.iter().any(|error|error.message.starts_with("duplicate top-level declaration:")),
    "missing declaration collision: {source}: {errors:?}");
  }
 }
 #[test]
 fn declarations_and_literals_reject_duplicate_or_implicit_members(){
  for source in [
   "struct Point{x:i64,x:u64}",
   "enum Choice{Empty,Empty}",
   "fn main(){p=Point{x:1,x:2};}",
   "enum Choice{}",
   
   "enum Choice{Value(i64,bool)}",
   "fn main(){p=Point{};}",
   "fn main(){case value of Choice::Value(left,right) -> begin end end}",
   "async struct Point{x:i64}",
   "async enum Choice{Empty}",
   "@state_version(1) struct Point{x:i64}",
   "@state_version(1) enum Choice{Empty}",
  ]{assert!(parse(source).is_err(),"invalid type syntax accepted: {source}");}
 }
 #[test]
 fn builtin_type_names_cannot_be_redeclared(){
  for name in ["i64","u64","bool","String","string","Text","unit",VOID_TYPE,"Option","Result","Array","Slice"]{
   for source in [format!("struct {name}{{x:i64}}"),format!("enum {name}{{Empty}}")]{
    let errors=parse(&source).unwrap_err();
    assert!(errors.iter().any(|error|error.message.contains("cannot redefine built-in type")),
     "missing builtin collision: {source}: {errors:?}");
   }
  }
 }
 #[test]
 fn struct_and_tuple_members_are_not_limited_to_64(){
  for count in [64usize,65,256]{
   let fields=(0..count).map(|i|format!("f{i}:i64")).collect::<Vec<_>>().join(",");
   let variants=(0..count).map(|i|format!("V{i}(i64)")).collect::<Vec<_>>().join(",");
   let values=(0..count).map(|i|format!("f{i}:{i}")).collect::<Vec<_>>().join(",");
   for source in [format!("struct Point{{{fields}}}"),format!("main() -> point=Point{{{values}}}.")]{
    assert!(parse(&source).is_ok(),"{source}");
   }
   assert!(parse(&format!("enum Choice{{{variants}}}")).is_ok());
   let ty=(0..count).map(|_|"i64").collect::<Vec<_>>().join(",");
   let tuple=(0..count).map(|n|n.to_string()).collect::<Vec<_>>().join(",");
   assert!(parse(&format!("f(x:{{{ty}}}) -> {{}}. g() -> x=({{{tuple}}}).")).is_ok());
  }
 }

 #[test]
 fn generic_type_closers_do_not_require_space_before_assignment(){
  for ty in ["Option<i64>","Option<Result<u64,bool>>"]{
   let compact=parse(&format!("main() -> value:{ty}=None().")).unwrap();
   let spaced=parse(&format!("main() -> value:{ty} = None().")).unwrap();
   assert_eq!(compact,spaced);
  }
  let compact=parse("actor A{state{x:Option<i64>=None()}}").unwrap();
  let spaced=parse("actor A{state{x:Option<i64> = None()}}").unwrap();
  assert_eq!(compact,spaced);
 }
 #[test]
 fn type_closer_splitting_preserves_comparison_operators(){
  let ast=parse("main(n:i64):bool -> x:Option<i64>=None(),return n>=2.").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!("function");};
  assert!(matches!(&f.body[1],Statement::Return(Some(Expr::Binary{operator,..})) if operator==">="));
 }
 #[test]
 fn type_closer_splitting_preserves_error_byte_spans(){
  let source="main() -> 值:Option<i64>=;";
  let errors=parse(source).unwrap_err();
  let start=source.find(';').unwrap();
  assert_eq!(errors[0].span,start..start+1);
 }
 #[test]
 fn dotted_utf8_module_names_are_parsed_as_full_paths(){
  let parsed=parse("module game.玩家.math. add(n:i64):i64 -> return n .").unwrap();
  assert_eq!(parsed.module,Some("game.玩家.math".into()));
  assert!(parse("module game.; fn main() {}").is_err());
 }
 #[test]
 fn function_precedence(){
  let p=parse("module m. main(): i64 -> x = 1 + 2 * 3, return x .").unwrap();
  assert_eq!(p.module,Some("m".into()));
  let Item::Function(f)=&p.items[0] else{panic!("function expected");};
  assert!(matches!(f.body[0],Statement::Let{..}));
 }
 #[test]
 fn arrow_and_legacy_bodies_lower_nested_branch_returns_consistently(){
  let branches="case v of Some(inner) -> begin case inner of Ok(n) -> return n; Err(_) -> return 1 end end; None -> return 0 end";
  let modern=parse(&format!("value(v:Option<Result<i64,bool>>): i64 -> {branches}.")).unwrap();
  let wrapped=parse(&format!("value(v:Option<Result<i64,bool>>): i64 -> begin {branches} end.")).unwrap();
  let (Item::Function(mf), Item::Function(wf)) = (&modern.items[0], &wrapped.items[0]) else { panic!() };
  assert_eq!(vec![Statement::Block(mf.body.clone())], wf.body);
 }
 #[test]
 fn actor_state_version_is_retained_and_unknown_attributes_fail_closed(){
  let ast=parse("actor User version 2 { state { count:u64=0 } code_change(1, old) -> Ok(State { count: old.count }). }").unwrap();
  let Item::Actor(actor)=&ast.items[0] else{panic!("actor");};
  assert_eq!(actor.state_version,Some(2));
  assert!(parse("@state_version(0) actor A {}").is_err());
  assert!(parse("@state_version(2) @state_version(3) actor A {}").is_err());
  assert!(parse("@unknown(1) actor A {}").is_err());
  assert!(parse("@state_version(2) fn main() {}").is_err());
  assert!(parse("actor A version 0 {}").is_err());
  assert!(parse("actor A { state { @id(1) x: i64 = 0 } }").is_err());
  assert!(parse("actor A { @id(1) Read() {} }").is_err());
  assert!(parse("actor A version 2 { upgrade from 1 {} }").is_err());
  assert!(parse("actor A version 2 { code_change(1, old, extra) -> Err(\"extra\"). }").is_err());
 }
 #[test]
 fn top_level_symbol_index_handles_large_unique_module(){
  let mut source=String::new();
  for n in 0..512{
   source.push_str(&format!("item_{n}() -> {{}}.\n"));
  }
  let parsed=parse(&source).unwrap();
  assert_eq!(parsed.items.len(),512);
  source.push_str("item_0() -> {}.");
  assert!(parse(&source).is_err());
 }
 #[test]
 fn top_level_symbol_names_are_unique_across_item_kinds(){
  assert!(parse("fn f(a:i64) {} fn f(b:i64) {}").is_err());
  assert!(parse("f() -> {}. f(x:i64) -> {}.").is_ok());
  assert!(parse("actor A {} actor A {}").is_err());
  assert!(parse("fn Same() {} actor Same {}").is_err());
  assert!(parse("actor Same {} fn Same() {}").is_err());
  let parsed=parse("a() -> {}. actor A {} b() -> {}.").unwrap();
  assert_eq!(parsed.items.len(),3);
 }
 #[test]
 fn large_u64_match_patterns_and_i64_minimum_are_parsed_exactly(){
  let ast=parse(
   "main(x:u64):u64 -> case x of 18446744073709551615 -> begin return 1 end; _ -> begin return 2 end end."
  ).unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!("function");};
  let Statement::Match{arms,..}=&f.body[0] else{panic!("match");};
  assert_eq!(arms[0].pattern,Pattern::UnsignedInteger(u64::MAX));
  let signed=parse("main():i64 -> return -9223372036854775808.").unwrap();
  let Item::Function(f)=&signed.items[0] else{panic!("function");};
  assert!(matches!(f.body[0],Statement::Return(Some(Expr::Integer(i64::MIN)))));
  assert!(parse("main():i64 -> return -18446744073709551615.").is_ok());
  // Parsing a negative u64 magnitude is syntactically possible;
  // semantic checking and lowering must reject its signed type.
  let pattern=parse("main(x:i64):i64 -> case x of -9223372036854775808 -> begin return 1 end; _ -> begin return 0 end end.").unwrap();
  let Item::Function(f)=&pattern.items[0] else{panic!("function");};
  let Statement::Match{arms,..}=&f.body[0] else{panic!("match");};
  assert_eq!(arms[0].pattern,Pattern::Integer(i64::MIN));
 }
 #[test]
 fn large_u64_literal_is_preserved_in_ast_without_signed_truncation(){
  let ast=parse("main():u64 -> return 18446744073709551615.").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!("function");};
  let Statement::Return(Some(Expr::UnsignedInteger(n)))=&f.body[0]
   else{panic!("u64 literal");};
  assert_eq!(*n,u64::MAX);
  let wide=parse("main():u128 -> return 18446744073709551616.").unwrap();
  assert!(matches!(&wide.items[0],Item::Function(f)
   if matches!(f.body[0],Statement::Return(Some(Expr::WideInteger(18446744073709551616))))));
  assert!(parse("fn main()->u128{return 340282366920938463463374607431768211456;}").is_err());
 }
 #[test]
 fn bounded_type_nesting_and_generic_arity(){
  let max_depth=value_limits::max_type_depth().unwrap();
  let nested=(0..max_depth-1).fold("i64".to_owned(),|inner,_|format!("Option<{inner}>"));
  assert!(parse(&format!("f(x:{nested}) -> return.")).is_ok());
  let excessive=format!("Option<{nested}>");
  assert!(parse(&format!("f(x:{excessive}) -> return.")).is_err());
  let args=(0..64).map(|_|"i64").collect::<Vec<_>>().join(",");
  assert!(parse(&format!("f(x:Tuple<{args}>) -> return.")).is_ok());
  assert!(parse("fn f(x:Option<>) { return; }").is_err());
  // Every parser type entrypoint must share the same depth bound.
  assert!(parse(&format!("fn f()->{excessive} {{ return; }}")).is_err());
  assert!(parse(&format!("actor A {{ state {{ x:{excessive}=0 }} }}")).is_err());
 }
 #[test]
 fn parameter_bindings_must_be_unique_in_every_callable(){
  assert!(parse("fn duplicate(x:i64,x:u64)->i64 { return 1; }").is_err());
  assert!(parse("actor A(x:i64,x:i64) {}").is_err());
  assert!(parse("actor A { on Ping(x:i64,x:i64) { return; } }").is_err());
  let accepted=parse("valid(x:i64,y:i64):i64 -> return x .").unwrap();
  let Item::Function(function)=&accepted.items[0] else{panic!("function");};
  assert_eq!(function.params.len(),2);
 }
 #[test]
 fn callable_parameter_count_is_bounded(){
  let arguments=(0..257).map(|i|format!("p{i}:i64"))
   .collect::<Vec<_>>().join(",");
  let oversized=format!("f({arguments}) -> return.");
  assert!(parse(&oversized).is_ok());
  let valid=(0..256).map(|i|format!("p{i}:i64"))
   .collect::<Vec<_>>().join(",");
  assert!(parse(&format!("f({valid}) -> return.")).is_ok());
 }
 #[test]
 fn actor_state_and_upgrade(){
  let p=parse("actor Player(id: u64) version 2 { state { gold: i64 = 0, energy: u64 = 100 } Deposit(amount: i64): i64 -> state.gold += amount, return state.gold . code_change(1, old) -> Ok(State { gold: old.gold, energy: 100 }). }").unwrap();
  let Item::Actor(actor)=&p.items[0] else{panic!("actor expected");};
  assert_eq!(actor.state.len(),2);
  assert_eq!(actor.handlers.len(),1);
  assert_eq!(actor.upgrades.len(),1);
 }
 #[test]
 fn match_literal_patterns_and_nested_arms_are_preserved(){
  let source="pick(n:i64):i64 -> case n of -5 -> begin return 1 end; 0 -> begin return 2 end; _ -> begin if true  -> begin  return 3  end;   _ -> begin  return 4  end end  end end .";
  let parsed=parse(source).unwrap();
  let Item::Function(function)=&parsed.items[0] else{panic!("function");};
  let Statement::Match{arms,..}=&function.body[0] else{panic!("match");};
  assert_eq!(arms.len(),3);
  assert_eq!(arms[0].pattern,Pattern::Integer(-5));
  assert_eq!(arms[1].pattern,Pattern::Integer(0));
  assert_eq!(arms[2].pattern,Pattern::Wildcard);
 }
 #[test]
 fn rejects_case_with_missing_arrow_or_bad_pattern(){
  assert!(parse("fn f(x:i64) { case x of 1 begin return; end end }").is_err());
  assert!(parse("fn f(x:i64) { case x of what -> begin return; end end }").is_err());
  assert!(parse("fn f(x:i64) { case x of end }").is_err());
 }
 #[test]
 fn rejects_legacy_match_statement(){
  assert!(parse("fn f(x:i64)->i64 { match x { 1 => { return 42; }, _ => { return 0; } } }").is_err());
 }
 #[test]
 fn unit_functions_discard_case_values_but_snippets_keep_them(){
  let source="entry() -> case true of true -> 42; false -> 0 end.";
  for (program,keeps_value) in [(parse(source).unwrap(),false),(parse_snippet(source).unwrap(),true)]{
   let Item::Function(entry)=&program.items[0] else{panic!("expected function")};
   assert_eq!(matches!(entry.body[0],Statement::Expr(Expr::Case{..})),keeps_value);
  }
 }
 #[test]
 fn dotted_imports_are_preserved_and_duplicate_imports_fail(){
  let ast=parse(
   "module app.main. import app.math. import app.strings. main():i64 -> return 1."
  ).unwrap();
  assert_eq!(ast.imports,vec!["app.math","app.strings"]);
  assert!(parse("module app.main; import app.math; import app.math; fn f() {}").is_err());
  assert!(parse("module app.main; import app.; fn f() {}").is_err());
 }
 #[test]
 fn postfix_propagation_parses_with_correct_precedence(){
  let ast=parse(
   "get():Result<i64,bool> -> return Ok(2).     run():Result<i64,bool> -> n:i64=get()?+3,return Ok(n)."
  ).unwrap();
  let Item::Function(f)=&ast.items[1] else{panic!("function");};
  let Statement::Let{value:Expr::Binary{left,..},..}=&f.body[0]
   else{panic!("expected plus expression");};
  assert!(matches!(left.as_ref(),
   Expr::Unary{operator,operand} if operator=="try"&&
    matches!(operand.as_ref(),Expr::Call{..})
  ));
  assert!(parse("fn broken()->i64{return ?; }").is_err());
 }
 #[test]
 fn bounded_builtin_generic_constraints_are_retained(){
  let ast=parse(
   "twice<T:Integer>(n:T):T -> n+n. id<A:Scalar,B:Bool>(a:A,b:B):A -> a."
  ).unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!("expected function");};
  assert_eq!(f.type_params,vec!["T"]);
  assert_eq!(f.type_bounds,vec![Some("Integer".into())]);
  let Item::Function(g)=&ast.items[1] else{panic!("expected function");};
  assert_eq!(g.type_bounds,vec![
   Some("Scalar".into()),Some("Bool".into())
  ]);
  assert!(parse("fn bad<T:>(n:T)->T{return n;}").is_err());
 }
 #[test]
 fn generic_function_parameters_are_preserved(){
  let ast=parse("identity<T>(value:T):T -> return value . pair<A,B>(a:A,b:B):A -> return a .").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!("function");};
  assert_eq!(f.type_params,vec!["T"]);
  assert_eq!(f.params[0].ty.name,"T");
  let Item::Function(pair)=&ast.items[1] else{panic!("function");};
  assert_eq!(pair.type_params,vec!["A","B"]);
  for invalid in [
   "fn id<T,T>(x:T)->T { return x; }",
   "fn id<>(x:i64)->i64 { return x; }",
   "actor A { on Run<T>(x:T) {} }",
  ]{
   assert!(parse(invalid).is_err(),"must reject: {invalid}");
  }
 }
 #[test]
 fn generic_nominal_declarations_keep_constraints_and_actor_lambda_scope(){
  let ast=parse("struct Entry<T:Integer>{value:T}enum Reply<T>{Value(T),Empty}actor Store<T>{Echo(value:T):Fn<T> -> return fn[value:T]():T -> return value end.}").unwrap();
  assert!(matches!(&ast.types[0],TypeDecl::Struct(s)if s.type_params==["T"]&&s.type_bounds==[Some("Integer".into())]));
  assert!(matches!(&ast.types[1],TypeDecl::Enum(e)if e.type_params==["T"]));
  assert!(matches!(&ast.items[0],Item::Actor(a)if a.type_params==["T"]&&a.handlers[0].type_params.is_empty()));
  assert!(ast.items.iter().any(|i|matches!(i,Item::Function(f)if is_anonymous_name(&f.name)&&f.type_params==["T"])));
 }
 #[test]
 fn generic_nominal_operands_are_structural_and_declaration_limits_reject(){
  let ast=parse("main() -> value:Box<Vec<String>>=Box::<Vec<String>>{value:vec_new()},spawn(Store::<u64>),request(value,Store::<u64>::Get()).").unwrap();
  let Item::Function(f)=&ast.items[0]else{panic!()};
  assert!(matches!(&f.body[0],Statement::Let{value:Expr::Typed{ty,..},..}if ty.name=="Box"&&ty.arguments[0].name=="Vec"));
  assert!(parse("actor A<A,B,C,D,E,F,G,H,I>{Ping() -> {}.}").is_ok());
  let many_params=(0..300).map(|i|format!("T{i}")).collect::<Vec<_>>().join(",");
  assert!(parse(&format!("actor A<{many_params}>{{Ping() -> {{}}.}}")).is_ok());
  for source in ["struct A<T,T>{value:T}","enum A<>{Empty}","actor A<T>{on Get<U>(value:U){}}"]{assert!(parse(source).is_err(),"{source}");}
 }
 #[test]
 fn bare_none_pattern_is_nullary_but_some_requires_payload(){
  let source="f(x:Option<i64>):Option<i64> -> case x of Some(n) -> begin return Some(n) end; None -> begin return None() end end.";
  let program=parse(source).unwrap();
  let Item::Function(f)=&program.items[0] else{panic!("function")};
  let Statement::Match{arms,..}=&f.body[0] else{panic!("match")};
  assert_eq!(arms[1].pattern,Pattern::Variant{name:"None".into(),binding:None});
  assert!(parse("fn f(x:Option<i64>){case x of Some -> begin end end}").is_err());
 }
 #[test]
 fn parses_sum_match_and_rejects_invalid_variant_arity(){
  let ast=parse("f(x:Option<i64>):Option<i64> -> case x of Some(value) -> begin return Some(value) end; None() -> begin return None() end end.").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!("function")};
  let Statement::Match{arms,..}=&f.body[0] else{panic!("match")};
  assert_eq!(arms[0].pattern,Pattern::Variant{name:"Some".into(),binding:Some("value".into())});
  assert_eq!(arms[1].pattern,Pattern::Variant{name:"None".into(),binding:None});
  for source in [
   "fn f(x:Option<i64>){case x of Some() -> begin end end}",
   "fn f(x:Option<i64>){case x of None(n) -> begin end end}",
   "fn f(x:Result<i64,bool>){case x of Err() -> begin end end}",
  ]{assert!(parse(source).is_err(),"invalid arity: {source}");}
 }
 #[test]
 fn parses_break_continue_as_explicit_control_flow_statements(){
  let parsed=parse(r#"
   main():i64 ->
    i:i64=0,
    while i<10{
     i+=1,
     if i==3 -> begin continue end end,
     if i==9 -> begin break end end
    },
    return i
   .
  "#).unwrap();
  let Item::Function(function)=&parsed.items[0] else{panic!("fn")};
  let Statement::While{body,..}=&function.body[1] else{panic!("while")};
  assert!(matches!(&body[1],Statement::If{then_body,..}
   if matches!(then_body.first(),Some(Statement::Continue))));
  assert!(matches!(&body[2],Statement::If{then_body,..}
   if matches!(then_body.first(),Some(Statement::Break))));
  assert!(parse("main() -> while true { break; }.").is_err());
  assert!(parse("main() -> while true { continue; }.").is_err());
  assert!(parse("fn break()->i64{return 1;}").is_err());
  assert!(parse("fn continue()->i64{return 1;}").is_err());
  assert!(parse("fn main()->i64{break:i64=2;return 1;}").is_err());
 }
 #[test]
 fn distinguishes_loop_bindings_from_record_fields(){
  let parsed=parse(r#"
   struct Gate { open: bool }
   main(): u64 ->
    while running { n: u64 = 0 },
    while i < limit { value: Option<Option<u64>>=Some(Some(42)) },
    while not ready { n: u64 = 0, break },
    for item in items { n: u64 = item },
    while Gate { open: ready = false }.open { n: u64 = 0 },
    42.
  "#).unwrap();
  let Item::Function(main)=&parsed.items[0] else{panic!("main")};
  assert!(matches!(&main.body[0],Statement::While{condition:Expr::Variable(name),body}
   if name=="running"&&matches!(&body[0],Statement::Let{name,..}if name=="n")));
  assert!(matches!(&main.body[1],Statement::While{condition:Expr::Binary{right,..},body}
   if matches!(right.as_ref(),Expr::Variable(name)if name=="limit")&&
    matches!(&body[0],Statement::Let{ty:Some(ty),..}if bounds::type_text(ty)=="Option<Option<u64>>")));
  assert!(matches!(&main.body[2],Statement::While{condition:Expr::Unary{..},..}));
  assert!(matches!(&main.body[3],Statement::For{iterable:Expr::Variable(name),..}if name=="items"));
  assert!(matches!(&main.body[4],Statement::While{condition:Expr::Field{base,..},..}
   if matches!(base.as_ref(),Expr::Record{name,..}if name=="Gate")));
 }
 #[test]
 fn select_is_reserved_for_builtin_calls(){
  for source in [
   "fn select(n:u64)->u64{return n;}",
   "select(n:u64):u64 -> n.",
   "main(select:u64):u64 -> 42.",
   "main():u64 -> select:u64=42, 42.",
   "main():u64 -> {select, n}={1, 42}, n.",
   "main():u64 -> select.",
  ]{
   assert!(parse(source).is_err(),"accepted {source}");
  }
  for source in [
   "main():u64 -> select(first(),second()).",
   "main():u64 -> select(refs,1000).",
   "main():atom -> 'select'.",
  ]{
   assert!(parse(source).is_ok(),"rejected {source}");
  }
 }
 #[test]
 fn expression_blocks_and_if_loops_parse_cleanly(){
  for source in [
   "f(xs: Vec<i64>): Vec<i64> -> [(a = o + 1, a + 2) || o <- xs].",
   "f(xs: Vec<i64>): Vec<i64> -> [begin a = o + 1, a + 2 end || o <- xs].",
   "f(m: Map<String, i64>): Map<String, i64> -> #{k => (a = v + 1, a * 2) || k := v <- m}.",
   "f(x: i64): i64 -> g((a = x + 1, a * 2)).",
   "f(n: i64): i64 -> out = 0, if n > 0 -> while out < n { out += 1 } end, out.",
   "f(n: i64): i64 -> if n > 0 -> a = n + 1, return a; _ -> 0 end.",
  ]{
   assert!(parse(source).is_ok(),"rejected {source}");
  }
 }
 #[test]
 fn catches_bad_syntax(){assert!(parse("fn a( {").is_err());}
 #[test]
 fn syn_rejects_deep_expressions_and_recursive_struct_defaults(){
  let nested=format!("fn main()->i64{{ {}1{} }}","(".repeat(180),")".repeat(180));
  assert!(parse(&nested).is_err());
  let recursive="struct Config { port: i64 = Config {}.port } fn main()->i64 { c = Config {}; c.port }";
  assert!(parse(recursive).is_err());
 }
 #[test]
 fn syn_boolean_and_guard_first_clause_parse(){
  assert!(parse("f(true: bool): i64 -> 1; f(false: bool): i64 -> 0.").is_ok());
  assert!(parse("f(n: i64): i64 when n > 0 -> n; f(_: i64): i64 -> 0.").is_ok());
 }
 #[test]
 fn review_wide_structural_function_head_and_generic_guard(){
  let rest=(0..35).map(|i|format!("p{i}: i64")).collect::<Vec<_>>().join(", ");
  let source=format!("choose(Some(v): Option<i64>, {rest}): i64 -> v; choose(_: Option<i64>, {rest}): i64 -> 0.");
  assert!(parse(&source).is_ok(),"wide head rejected");
  assert!(parse("choose<T>(x: T, true: bool): T -> x; choose(x: T, false: bool): T -> x.").is_ok());
 }
 #[test]
 fn alternative_binding_names_are_checked_before_branch_duplication(){
  let invalid=[
   "f(x: Option<i64>): i64 -> case x of Some(v) | None -> 0; _ -> 1 end.",
   "f(Some(v) | None: Option<i64>): i64 -> 0; f(_: Option<i64>): i64 -> 1.",
  ];
  for source in invalid{
   let errors=parse(source).expect_err("incompatible pattern bindings");
   assert!(errors.iter().any(|e|e.message.contains("identical names")),"{errors:?}");
  }
 }
 #[test]
 fn generic_multi_clause_retains_where_constraints(){
  let p=parse("choose<T>(true: bool, x: T): T where T: Integer -> x; choose(false: bool, x: T): T -> x.").unwrap();
  let Item::Function(f)=&p.items[0]else{panic!("expected function")};
  assert_eq!(f.type_bounds[0].as_deref(),Some("Integer"));
 }
 #[test]
 fn stepped_ranges_parse_without_changing_unit_stride(){
  for source in [
   "f(): i64 -> total = 0, for i in 0..10 by 2 { total += i }, total.",
   "f(start: i64, stop: i64, step: i64): i64 -> total = 0, for i in start..=stop by step { total += i }, total.",
   "f(): i64 -> total = 0, for i in 0..10 { total += i }, total.",
  ]{assert!(parse(source).is_ok(),"{source}");}
 }
 #[test]
 fn syn_export_resolves_before_overload_mangling(){
  assert!(parse("module test. export [f/1, f/2]. f(x: i64): i64 -> x. f(x: i64,y: i64): i64 -> x+y.").is_ok());
 }
 #[test]
 fn block_with_refutable_else_comma_and_top_level_range_assignment_parse(){
  let block="f(opt: Option<i64>): i64 -> Some(x) = opt else print(\"miss\"), return 0 end, return x .";
  assert!(parse(block).is_ok(),"refutable else block with comma should not parse as tuple");
  let range="g(x: i64): i64 -> 0..=10 = x else return -1 end, return x .";
  assert!(parse(range).is_ok(),"top-level range pattern assignment should parse");
  let wide="g(x: u64): u64 -> 18446744073709551614..=18446744073709551615 = x else return 0 end, return x .";
  assert!(parse(wide).is_ok(),"wide unsigned bounds must follow the same grammar");
 }
 #[test]
 fn maybe_expansion_limits_conditional_depth_before_lowering(){
  let chain=(0..150).map(|i|format!("Some(x{i}) ?= input")).collect::<Vec<_>>().join(", ");
  let source=format!("f(input: Option<i64>): i64 -> maybe {chain}, 0 else None -> 0 end.");
  assert!(parse(&source).is_ok());
  let straight=(0..2000).map(|i|format!("v{i} = {i}")).collect::<Vec<_>>().join(", ");
  let source=format!("f(): i64 -> maybe {straight}, v1999 end.");
  assert!(parse(&source).is_ok());
 }
 #[test]
 fn maybe_boundaries_are_shared_with_macros_and_conditionals(){
  let source=r#"
   -define(CHOOSE(v), maybe Some(n) ?= v, n else None -> 0 end).
   -ifdef(CHOOSE).
   f(x: Option<i64>): i64 -> ?CHOOSE(x).
   -else.
   f(x: Option<i64>): i64 -> 0.
   -endif.
   g(x: Option<i64>): i64 -> begin
       y = maybe Some(n) ?= x, n else None -> 0 end,
       y
   end.
  "#;
  assert!(parse(source).is_ok());
  let source="f(x: Option<i64>): i64 -> maybe Some(n) ?= x, n else None -> 0 end, return 1 .";
  assert!(parse(source).is_ok());
 }
 #[test]
 fn maybe_else_checks_alternative_bindings_and_keeps_alias(){
  let bad="f(x: Option<i64>): i64 -> maybe Some(a) ?= x, a else Some(v) | None -> 0 end.";
  let errors=parse(bad).expect_err("maybe else must reject mismatched alternative bindings");
  assert!(errors.iter().any(|e|e.message.contains("identical names")),"{errors:?}");
  let ok="f(x: Option<i64>): i64 -> return maybe Some(a) ?= x, a else whole @ None -> case whole of None -> 7; Some(_) -> 0 end end .";
  assert!(parse(ok).is_ok(),"maybe else alias pattern should parse");
 }
 #[test]
 fn pipe_last_parses_chaining_try_grouping_if_suffix_and_rejects_non_callable(){
  assert!(parse("f(xs: Vec<i64>): Vec<i64> -> xs |>> lists:filter(|x| x > 1) |>> lists:map(|x| x * 2).").is_ok());
  assert!(parse("f(x: i64): i64 -> x |> add(1) |>> sub(10).").is_ok());
  assert!(parse("f(x: i64): Result<i64, String> -> Ok(x |>> parse_ok(1)? |>> (double())).").is_ok());
  assert!(parse("f(c: bool): i64 -> if c -> 1; _ -> 2 end |>> sub(10).").is_ok());
  let err=parse("f(x: i64): i64 -> x |>> 2.").unwrap_err();
  assert!(err.iter().any(|d|d.message.contains("|>>")),"{err:?}");
 }
}

#[cfg(test)]
mod large_repeat_tests{
 use super::*;
 #[test]
 fn repeat_arrays_charge_expansion_before_allocating(){
  assert!(parse("f() -> a:[i64;1024]=[7;1024].").is_ok());
  assert!(parse("fn f(){a=[7;18446744073709551615];}").is_err());
  let count=ast_budget::MAX_AST_NODES+1;
  assert!(parse(&format!("fn f(){{a=[7;{count}];}}")).is_err());
 }
}

#[cfg(test)]
mod strict_block_and_branch_punctuation_tests {
 use super::*;

 #[test]
 fn comma_brace_blocks_enforce_commas_and_no_trailing_separator() {
  let valid = [
   "f(): i64 -> i = 0, total = 0, while i < 10 { i += 1, if i == 3 -> break end, total += i }, total.",
   "f(xs: Vec<i64>): i64 -> total = 0, for x in xs { y = x * 2, if y == 0 -> continue end, total += y }, total.",
   "f(): i64 -> acc = 0, for i in 0..=8 by 2 { acc += i }, acc.",
   "f(): void -> defer { _ = 1, _ = 2 }, _ = 3.",
   "f(): i64 -> i = 0, while i < 3 begin i += 1, _ = i end, i.",
   "f(xs: Vec<i64>): void -> while false {}, for _ in xs {}, defer {}.",
  ];
  for src in valid {
   assert!(parse(src).is_ok(), "expected valid syntax: {src}");
  }

  let invalid = [
   "f(): void -> i = 0, while i < 10 { i += 1; }.",
   "f(): void -> i = 0, while i < 10 { i += 1, }.",
   "f(): void -> i = 0, while i < 10 { i += 1; i += 2 }.",
   "f(xs: Vec<i64>): void -> total = 0, for x in xs { total += x; }.",
   "f(xs: Vec<i64>): void -> total = 0, for x in xs { total += x, }.",
   "f(): void -> total = 0, for i in 0..4 { total += i; }.",
   "f(): void -> total = 0, for i in 0..4 { total += i, }.",
   "f(): void -> defer { _ = 1; }.",
   "f(): void -> defer { _ = 1, }.",
   "f(): i64 -> i = 0, while i < 3 begin i += 1; end, i.",
   "f(): i64 -> begin a = 1; a + 2 end.",
  ];
  for src in invalid {
   assert!(parse(src).is_err(), "expected strict rejection: {src}");
  }
 }

 #[test]
 fn branch_bodies_reject_trailing_semicolon_even_on_jumps() {
  let valid = [
   "f(x: i64): i64 -> if x < 0 -> return -1; x > 0 -> return 1; _ -> 0 end.",
   "f(x: i64): void -> if x == 0 -> return end.",
   "f(): i64 -> i = 0, while i < 5 { i += 1, if i == 2 -> continue; i == 4 -> break end }, i.",
   "f(x: Option<i64>): i64 -> case x of Some(v) -> return v; None -> 0 end.",
   "f(x: Option<i64>): i64 -> case x of Some(v) -> v; None -> return 0 end.",
   "f(x: Option<i64>): i64 -> maybe Some(v) ?= x, v else None -> return -1 end.",
   "f(kind: u64) -> if kind == 0 -> print(\"ok\") end.",
  ];
  for src in valid {
   assert!(parse(src).is_ok(), "expected valid branch syntax: {src}");
  }

  let invalid = [
   "f(x: i64): i64 -> if x < 0 -> return -1; end, 0.",
   "f(): void -> while true { if true -> break; end }.",
   "f(): void -> while true { if true -> continue; end }.",
   "f(x: Option<i64>): i64 -> case x of Some(v) -> v; None -> return 0; end.",
   "f(x: Option<i64>): i64 -> maybe Some(v) ?= x, v else None -> return 0; end.",
   "f(x: i64): i64 -> if x > 0 -> 1; _ -> 0; end.",
  ];
  for src in invalid {
   assert!(parse(src).is_err(), "expected trailing ';' before end rejection: {src}");
  }
 }

 #[test]
 fn migrator_rewrites_legacy_loops_defers_and_branch_jumps_idempotently() {
  let legacy = "f(xs: Vec<i64>): i64 ->\n    defer { _ = 1; },\n    total = 0,\n    i = 0,\n    while i < 5 {\n        i += 1;\n        if i == 2 -> continue; end\n        total += i;\n    },\n    for x in xs {\n        if x < 0 -> return -1; end\n        total += x;\n    },\n    case Some(total) of\n        Some(v) -> v;\n        None -> return 0;\n    end.\n";
  let migrated = migrate_block_and_branch_punctuation(legacy)
   .expect("legacy source must migrate cleanly")
   .expect("legacy source must produce edits");
  assert!(parse(&migrated).is_ok(), "migrated source must parse strictly:\n{migrated}");
  assert_eq!(migrate_block_and_branch_punctuation(&migrated), Ok(None));
  assert!(migrated.contains("defer { _ = 1 },"));
  assert!(migrated.contains("if i == 2 -> continue end,"));
  assert!(migrated.contains("if x < 0 -> return -1 end,"));
  assert!(migrated.contains("None -> return 0\n    end."));
 }
}

#[cfg(test)]
mod c1m_proc_syntax_tests {
 use super::*;

 #[test]
 fn parses_pin_patterns_bang_send_and_unified_mailbox_receive_tiers() {
  let src = r#"
   module demo.
   wait_handshake(sock: u64, peer: Pid) ->
    peer ! {'hello', sock},
    receive
     {'tcp', ^sock, <<"AUTH:", token/binary>>} ->
      peer ! {'authed', token};
     {'tcp_closed', ^sock} ->
      'closed'
    after 5000 ->
     'timeout'
    end.

   poll_drain(tag: atom): atom ->
    receive
     {^tag, v} -> v
    after 0 ->
     'empty'
    end.

   wait_forever(req: Ref): i64 ->
    receive
     {^req, ans} -> ans
    after 'infinity' ->
     -1
    end.
  "#;
  let prog = parse_module_file(src, std::path::Path::new("demo.cer")).expect("valid C1M syntax");
  assert_eq!(prog.items.len(), 3);
  let forever_fn = prog.items.iter().find_map(|i| match i {
   Item::Function(f) if f.name == "wait_forever" => Some(f),
   _ => None,
  }).unwrap();
  let debug_str = format!("{forever_fn:?}");
  assert!(!debug_str.contains("Integer(-1)"), "literal 'infinity' timeout body must be DCE'd: {debug_str}");
  assert!(debug_str.contains(proc_syntax::PROC_MARK_REF), "common ^req pin must emit recv_marks bookmark probe");
 }

 #[test]
 fn synthesizes_behaviour_gen_server_and_call_reply_metadata() {
  let src = r#"
   module room_hub.
   behaviour(gen_server).
   struct State { count: u64 }
   enum Call {
    Join(Pid) -> Result<u64, String>,
    MemberCount -> u64
   }
   enum Cast {
    Bump(u64)
   }
   init(initial: u64): gen_server::Init<State> ->
    gen_server:init_ok(State { count: initial }).
   handle_call(req: Call, _from: gen_server::FromAny, s: State): gen_server::CallResult<State> ->
    case req of
     Call::Join(_p) -> gen_server:reply(Ok(s.count), s);
     Call::MemberCount -> gen_server:reply(s.count, s)
    end.
   handle_cast(msg: Cast, s: State): gen_server::CastResult<State> ->
    case msg of
     Cast::Bump(n) -> gen_server:noreply(State { count: s.count + n })
    end.
  "#;
  let prog = parse_module_file(src, std::path::Path::new("room_hub.cer")).expect("valid gen_server module");
  assert!(prog.imports.iter().any(|m| m == "process"));
  assert!(prog.imports.iter().any(|m| m == "gen_server"));
  let fn_names: Vec<&str> = prog.items.iter().filter_map(|i| match i {
   Item::Function(f) => Some(f.name.as_str()),
   _ => None,
  }).collect();
  assert!(fn_names.contains(&"start"), "{fn_names:?}");
  assert!(fn_names.contains(&"start_link"), "{fn_names:?}");
  assert!(fn_names.contains(&"start_monitor"), "{fn_names:?}");
  assert!(fn_names.contains(&"__cel_gs_loop"), "{fn_names:?}");
  assert!(fn_names.iter().filter(|n| proc_syntax::is_gs_reply_meta(n)).count() == 2, "{fn_names:?}");
 }

 #[test]
 fn parses_erlang_four_part_try_and_validates_catch_and_after_contracts() {
  let src = r#"
   demo(x: i64): i64 ->
    y = 0,
    res = try
     10 / x
    of
     0 -> 100;
     v when v > 0 -> v
    catch
     'error':'badarith' -> -1;
     'throw':tag -> if tag == 'zero' -> 0; _ -> -2 end;
     _ -> -9
    after
     y = y + 1
    end,
    res + y.
  "#;
  let prog = parse(src).expect("valid 4-part try");
  let empty_macros = MacroDefinitions::default();
  let (bytes, _) = ccm_codec::encode_ccm2(&ccm_codec::Ccm2EncodeInput {
   module_name: "demo",
   program: &prog,
   exported_macros: &empty_macros,
   macro_refs: &[],
   referenced_modules: &[],
   artifact_info_json: "{}",
   source_digest64: 0,
   deterministic: true,
   include_line_table: true,
   include_debug_locals: false,
   strip_private_symbols: false,
   embedded_source: None,
  });
  let decoded = ccm_codec::decode_ccm2(&bytes, Some("demo")).expect("decode ccm");
  assert_eq!(decoded.program.items.len(), 1);

  let bare_err = parse("f(): i64 -> try 1 catch 'badarith' -> 0 end.").unwrap_err();
  assert!(
   bare_err[0].message.contains("specify exception class in catch pattern"),
   "unexpected error: {}",
   bare_err[0].message
  );

  let missing_err = parse("f(): i64 -> try 1 of x -> x end.").unwrap_err();
  assert!(
   missing_err[0].message.contains("requires at least a 'catch' or 'after'"),
   "unexpected error: {}",
   missing_err[0].message
  );

  let escape_err = parse("f(): i64 -> try 1 after return 2 end.").unwrap_err();
  assert!(
   escape_err[0].message.contains("after cleanup cannot return"),
   "unexpected error: {}",
   escape_err[0].message
  );
 }
}
