//! Canonical Actor state snapshot bound to one exact release, schema
//! and type directory. Unlike a continuation checkpoint, this contains
//! a committed Actor state only, not an in-flight execution cursor.
//!
//! SHA-256 envelope verifies accidental corruption, not authenticity.
//! The storage/loader must verify the CodeImage signature and guard
//! against replay of an older revision after crashes.
use std::sync::Arc;
use cel_code_lifetime::CodeImage;
use cel_schema;
use crate::actor::{ActorPlan,ActorStore};
use crate::checkpoint::{seal,open,Reader};
use crate::Fault;

const STATE_SNAPSHOT_MAGIC:&[u8;8]=b"CELSS001";
fn bad(message:impl Into<String>)->Fault{
 Fault::InvalidPlan(message.into())
}
impl ActorStore{
 /// Serialize one complete, revisioned Actor state and current release.
 /// This operation never serializes or pauses in-flight Handler stacks.
 pub fn export_snapshot(&self,plan:&ActorPlan)->Result<Vec<u8>,Fault>{
  let (revision,state,image)=self.snapshot_release(plan.contract())?;
  let canonical=plan.contract().validate_state(&state)
   .map_err(|e|bad(e.0))?;
  let serialized=cel_schema::encode(&canonical)
   .map_err(|e|bad(format!("Actor state serialization: {e:?}")))?;
  let mut body=Vec::new();
  body.extend_from_slice(&plan.contract().actor_type_id.to_le_bytes());
  body.extend_from_slice(&plan.contract().version.to_le_bytes());
  body.extend_from_slice(&plan.contract().directory_hash);
  body.extend_from_slice(&revision.to_le_bytes());
  body.extend_from_slice(&image.version.to_le_bytes());
  body.extend_from_slice(&image.release_id);
  body.extend_from_slice(&image.state_schema.to_le_bytes());
  body.extend_from_slice(&(serialized.len() as u32).to_le_bytes());
  body.extend_from_slice(&serialized);
  seal(STATE_SNAPSHOT_MAGIC,&body)
 }
 /// Restore a previously COMMITTED canonical state against the exact
 /// trusted CodeImage and Actor schema. Callers must prove that this
 /// snapshot's revision is not stale relative to their durable journal.
 pub fn restore_snapshot(
  plan:&ActorPlan,image:Arc<CodeImage>,packet:&[u8]
 )->Result<Self,Fault>{
  let mut reader=Reader::new(open(STATE_SNAPSHOT_MAGIC,packet)?);
  let type_id=u128::from_le_bytes(reader.take(16)?.try_into()
   .map_err(|_|bad("Actor snapshot type ID width"))?);
  let version=reader.u32()?;
  let directory=reader.take(32)?;
  if type_id!=plan.contract().actor_type_id||
     version!=plan.contract().version||
     directory!=plan.contract().directory_hash{
   return Err(bad("Actor snapshot recursive contract mismatch"));
  }
  let revision=reader.u64()?;
  let code_version=reader.u64()?;
  let release=reader.take(32)?;
  let code_schema=reader.u32()?;
  if code_version!=image.version||
     release!=image.release_id.as_slice()||
     code_schema!=image.state_schema||
     image.state_schema!=plan.contract().version{
   return Err(bad("Actor snapshot belongs to another CodeImage"));
  }
  let len=reader.u32()? as usize;
  let stored=cel_schema::decode(reader.take(len)?)
   .map_err(|e|bad(format!("Actor snapshot invalid encoding: {e:?}")))?;
  reader.finish()?;
  let canonical=plan.contract().validate_state(&stored)
   .map_err(|e|bad(e.0))?;
  if canonical!=stored{
   return Err(bad("Actor snapshot cannot silently materialize missing state"));
  }
  ActorStore::new_pinned(plan,&canonical,revision,image)
 }
}

#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::parse;
 use celc_mir::sum_layout::Value;
 fn plan()->ActorPlan{
  ActorPlan::compile(&parse(r#"
   module app.state.
   actor State{
    state{
     count:u64=18446744073709551615,
     last:Option<Result<u64,bool>>=Some(Ok(7))
    }
    Read():Option<Result<u64,bool>> ->
     return state.last
    .
   }
  "#).unwrap(),"State",4).unwrap()
 }
 fn code()->Arc<CodeImage>{
  Arc::new(CodeImage::new(9,[21;32],4,()))
 }
 #[test]
 fn actor_snapshot_restores_full_u64_and_recursive_state_under_same_image(){
  let plan=plan();
  let store=ActorStore::new_pinned(
   &plan,&plan.contract().state_initial,31,code()
  ).unwrap();
  let packet=store.export_snapshot(&plan).unwrap();
  let restored=ActorStore::restore_snapshot(&plan,code(),&packet).unwrap();
  assert_eq!(restored.snapshot(),store.snapshot());
  assert_eq!(restored.snapshot().0,31);
  assert_eq!(plan.contract().read_state_field(&restored.snapshot().1,1).unwrap(),
   Value::U64(u64::MAX));
  assert_eq!(plan.contract().read_state_field(&restored.snapshot().1,2).unwrap(),
   Value::Some(Box::new(Value::Ok(Box::new(Value::U64(7)))))
  );
 }
 #[test]
 fn snapshot_rejects_corruption_different_release_and_wrong_schema(){
  let plan=plan();
  let store=ActorStore::new_pinned(
   &plan,&plan.contract().state_initial,17,code()
  ).unwrap();
  let snapshot=store.export_snapshot(&plan).unwrap();
  let mut altered=snapshot.clone();
  *altered.last_mut().unwrap()^=1;
  assert!(ActorStore::restore_snapshot(&plan,code(),&altered).is_err());
  assert!(ActorStore::restore_snapshot(
   &plan,Arc::new(CodeImage::new(9,[22;32],4,())),&snapshot
  ).is_err());
  assert!(ActorStore::restore_snapshot(
   &plan,Arc::new(CodeImage::new(9,[21;32],5,())),&snapshot
  ).is_err());
  assert!(ActorStore::restore_snapshot(&plan,code(),&snapshot[..15]).is_err());
 }
}
