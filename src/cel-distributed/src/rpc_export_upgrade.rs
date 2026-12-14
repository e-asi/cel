//! Local directory cutover around a host's quiescent state/code transaction.
use super::*;
#[derive(Debug)]
pub enum ExportUpdateError<E>{Directory(Error),Apply(E)}
#[derive(Clone)]
pub struct ExportUpdate{pub expected:Binding,pub owner:u64,pub version:u32,pub directory:[u8;32],pub handlers:BTreeSet<u32>}
impl Handle{
 /// Administrative snapshot used to prepare a complete owner directory set.
 pub fn owned_exports(&self,owners:&BTreeSet<u64>)->Vec<(Binding,u64,BTreeSet<u32>)>{
  read_lock(&self.shared.exports).values().filter_map(|export|export.owner.filter(|owner|owners.contains(owner)).map(|owner|(export.binding.clone(),owner,export.handlers.clone()))).collect()
 }
 /// Keep address, owner, wake and group membership. The callback runs under
 /// the export lock and MUST NOT call node APIs. Returning Err leaves the
 /// directory unchanged; the host callback must likewise be transactional.
 pub fn update_export_with<T,E>(&self,expected:&Binding,owner:u64,version:u32,directory:[u8;32],handlers:BTreeSet<u32>,apply:impl FnOnce()->Result<T,E>)
  ->Result<(Binding,T),ExportUpdateError<E>>{
  let(bindings,result)=self.update_exports_with(vec![ExportUpdate{expected:expected.clone(),owner,version,directory,handlers}],apply)?;
  Ok((bindings.into_iter().next().unwrap(),result))
 }
 /// Update a complete set of owner exports together. Every alias of each
 /// included owner must appear, and all validation precedes the callback.
 pub fn update_exports_with<T,E>(&self,updates:Vec<ExportUpdate>,apply:impl FnOnce()->Result<T,E>)->Result<(Vec<Binding>,T),ExportUpdateError<E>>{
  let owners=updates.iter().map(|update|update.owner).collect::<BTreeSet<_>>();
  self.update_exports_for_owners_with(&owners,updates,apply)
 }
 pub fn update_exports_for_owners_with<T,E>(&self,required:&BTreeSet<u64>,updates:Vec<ExportUpdate>,apply:impl FnOnce()->Result<T,E>)->Result<(Vec<Binding>,T),ExportUpdateError<E>>{
  if required.is_empty()||required.contains(&0){return Err(ExportUpdateError::Directory(Error::Schema));}
  let mut exports=write_lock(&self.shared.exports);
  if self.is_closed(){return Err(ExportUpdateError::Directory(Error::Closed));}
  let mut seen=std::collections::HashSet::new();let mut names=vec![];
  for update in &updates{
   if !required.contains(&update.owner)||update.version<=update.expected.version||update.handlers.is_empty()||update.handlers.contains(&0)||!seen.insert(update.expected.address){return Err(ExportUpdateError::Directory(Error::Schema));}
   let name=exports.name_by_addr(&update.expected.address).cloned().ok_or(ExportUpdateError::Directory(Error::StaleBinding))?;
   let export=exports.get(&name).ok_or(ExportUpdateError::Directory(Error::StaleBinding))?;
   if export.binding!=update.expected{return Err(ExportUpdateError::Directory(Error::StaleBinding));}
   if export.owner!=Some(update.owner)||export.handlers!=update.handlers{return Err(ExportUpdateError::Directory(Error::Schema));}
   names.push(name);
  }
  if exports.values().any(|export|export.owner.is_some_and(|owner|required.contains(&owner))&&!seen.contains(&export.binding.address)){return Err(ExportUpdateError::Directory(Error::Schema));}
  let mut bindings=Vec::with_capacity(updates.len());
  let result=apply().map_err(ExportUpdateError::Apply)?;
  for(name,update)in names.into_iter().zip(updates){let export=exports.get_mut(&name).unwrap();export.binding.version=update.version;export.binding.directory=update.directory;bindings.push(export.binding.clone());}
  Ok((bindings,result))
 }
}
