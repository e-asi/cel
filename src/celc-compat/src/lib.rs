//! Conservative v1-to-v2 additive compatibility checks for generated Actors.
//! Incompatible changes require explicit migration/wire adapters; the current
//! bootstrap backend does not compile arbitrary migration closures.
use std::collections::{HashMap,HashSet};
use std::path::Path;
use celc_actor::{generate,GeneratedActor};
use celc_parser::{Actor,Function,Item,Program,Type};
use cel_schema::decode;

#[derive(Debug,Clone,PartialEq,Eq)]
pub struct Diagnostic{pub code:&'static str,pub message:String}
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct Compatibility{
 pub added_fields:Vec<(u32,String)>,
 pub added_handlers:Vec<String>,
 pub old_version:u32,
 pub new_version:u32,
}
fn diag(code:&'static str,message:impl Into<String>)->Diagnostic{
 Diagnostic{code,message:message.into()}
}
fn actor<'a>(p:&'a Program,name:&str)->Option<&'a Actor>{
 p.items.iter().find_map(|i|match i{
  Item::Actor(a) if a.name==name=>Some(a),_=>None,
 })
}
fn type_equal(a:&Type,b:&Type)->bool{a==b}
fn signature_equal(a:&Function,b:&Function)->bool{
 a.is_async==b.is_async&&a.output==b.output&&
 a.params.len()==b.params.len()&&
 a.params.iter().zip(&b.params).all(|(one,two)|type_equal(&one.ty,&two.ty))
}
fn check_handler_names(a:&Actor,b:&Actor,errors:&mut Vec<Diagnostic>)->Vec<String>{
 let mut before:HashMap<u32,&Function>=HashMap::new();
 let mut after:HashMap<u32,&Function>=HashMap::new();
 for handler in &a.handlers{
  match handler.message_id{
   Some(id) if id>0=>{
    if before.insert(id,handler).is_some(){
     errors.push(diag("DuplicateHandlerId",format!("old handler ID #{id} reused")));
    }
   }
   _=>errors.push(diag("MissingHandlerId",
    format!("old handler {} lacks a stable ID",handler.name))),
  }
 }
 for handler in &b.handlers{
  match handler.message_id{
   Some(id) if id>0=>{
    if after.insert(id,handler).is_some(){
     errors.push(diag("DuplicateHandlerId",format!("new handler ID #{id} reused")));
    }
   }
   _=>errors.push(diag("MissingHandlerId",
    format!("new handler {} lacks a stable ID",handler.name))),
  }
 }
 for (id,previous) in &before{
  match after.get(id){
   Some(next) if next.name!=previous.name=>{
    errors.push(diag("ReusedHandlerId",
     format!("handler ID #{id} changed from {} to {}",previous.name,next.name)));
   }
   Some(next) if !signature_equal(previous,next)=>{
    errors.push(diag("ChangedMessageSignature",
     format!("handler ID #{id} ({}) changed request/reply signature",previous.name)));
   }
   None=>errors.push(diag("RemovedHandler",
    format!("handler ID #{id} ({}) was removed",previous.name))),
   _=>{},
  }
 }
 let mut added=after.iter().filter(|(id,_)|!before.contains_key(id))
  .map(|(_,handler)|handler.name.clone()).collect::<Vec<_>>();
 added.sort();
 added
}
pub fn check(
 previous:&Program,next:&Program,name:&str,from:u32,to:u32,root:&Path
)->Result<Compatibility,Vec<Diagnostic>>{
 let mut problems=Vec::new();
 if from==0||to<=from{
  problems.push(diag("InvalidReleaseVersion","new schema version must be greater than previous"));
 }
 let old=actor(previous,name);
 let new=actor(next,name);
 if old.is_none()||new.is_none(){
  problems.push(diag("MissingActor",format!("Actor {name} missing in previous or next release")));
  return Err(problems);
 }
 let (old_actor,new_actor)=(old.expect("checked"),new.expect("checked"));
 let added_handlers=check_handler_names(old_actor,new_actor,&mut problems);
 let old_generated=generate(previous,name,from,root);
 let new_generated=generate(next,name,to,root);
 if let Err(error)=&old_generated{
  problems.push(diag("InvalidPreviousActor",error.0.clone()));
 }
 if let Err(error)=&new_generated{
  problems.push(diag("InvalidNextActor",error.0.clone()));
 }
 let (Ok(old_generated),Ok(new_generated))=(old_generated,new_generated) else{
  return Err(problems);
 };
 compare_schemas(&old_generated,&new_generated,&mut problems);
 if !problems.is_empty(){return Err(problems);}
 let old_fields:HashSet<_>=old_generated.schema.fields.iter().map(|f|f.id).collect();
 let mut added_fields=new_generated.schema.fields.iter()
  .filter(|f|!old_fields.contains(&f.id))
  .map(|f|(f.id,f.name.clone())).collect::<Vec<_>>();
 added_fields.sort_by_key(|f|f.0);
 Ok(Compatibility{old_version:from,new_version:to,added_fields,added_handlers})
}
fn compare_schemas(
 old:&GeneratedActor,new:&GeneratedActor,problems:&mut Vec<Diagnostic>
){
 if old.schema.type_id!=new.schema.type_id{
  problems.push(diag("WrongActorType","stable Actor type id changed"));
  return;
 }
 let before:HashMap<_,_>=old.schema.fields.iter().map(|f|(f.id,f)).collect();
 let after:HashMap<_,_>=new.schema.fields.iter().map(|f|(f.id,f)).collect();
 if before.len()!=old.schema.fields.len()||after.len()!=new.schema.fields.len(){
  problems.push(diag("DuplicateField","duplicate state field IDs"));
 }
 for (id,previous) in &before{
  match after.get(id){
   Some(next) if previous.name!=next.name||previous.kind!=next.kind=>{
    problems.push(diag("ReusedFieldId",
     format!("field #{id} changed identity/type from {} {:?} to {} {:?}",
      previous.name,previous.kind,next.name,next.kind)));
   }
   None=>{
    problems.push(diag("RemovedField",format!("field #{id} ({}) was removed",
     previous.name)));
   }
   _=>{},
  }
 }
 for field in &new.schema.fields{
  if !before.contains_key(&field.id)&&field.default.is_none(){
   problems.push(diag("MissingDefault",
    format!("new field #{} requires migration default",field.id)));
  }
 }
 if let Ok(canonical)=decode(&old.initial_state){
  if let Err(error)=old.schema.adapt(&new.schema,&canonical){
   problems.push(diag("StateMigration",format!("additive upgrade fails: {error:?}")));
  }
 }else{problems.push(diag("InvalidOldState","old initial state does not decode"));}
}
#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::parse;
 #[test]
 fn safe_additive_change(){
  let a=parse("module x. actor A { state { gold:i64=0 } Add(n:i64):i64 -> state.gold += n, return state.gold . }").unwrap();
  let b=parse("module x. actor A { state { gold:i64=0, energy:u64=100 } Add(n:i64):i64 -> state.gold += n, return state.gold . }").unwrap();
  let result=check(&a,&b,"A",1,2,Path::new("/tmp")).unwrap();
  assert_eq!(result.added_fields,vec![(2,"energy".into())]);
 }
 #[test]
 fn rejects_handler_id_reuse(){
  let a=parse("module x. actor A { state { gold:i64=0 } Add(n:i64):i64 -> return n . }").unwrap();
  let b=parse("module x. actor A { state { gold:i64=0 } Take(n:i64):i64 -> return n . }").unwrap();
  let errors=check(&a,&b,"A",1,2,Path::new("/tmp")).unwrap_err();
  assert!(errors.iter().any(|d|d.code=="ReusedHandlerId"));
 }
 #[test]
 fn rejects_old_field_id_reuse(){
  let a=parse("module x. actor A { state { gold:i64=0 } }").unwrap();
  let b=parse("module x. actor A { state { energy:i64=0 } }").unwrap();
  let errors=check(&a,&b,"A",1,2,Path::new("/tmp")).unwrap_err();
  assert!(errors.iter().any(|d|d.code=="ReusedFieldId"));
 }
}
