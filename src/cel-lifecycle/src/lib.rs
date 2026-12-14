//! RAII native code residency guards and live-image retention diagnostics.
//!
//! Every callback, timer, async frame, operation and guest destructor which
//! holds a native pointer MUST own an ImagePin. Unknown untracked FFI pointers
//! are a contract violation and cannot be made safe by Arc alone.
use std::collections::BTreeMap;
use std::panic::{catch_unwind,AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize,Ordering};
use std::sync::{Arc,Mutex,MutexGuard};
use cel_code_lifetime::CodeImage;

// A registered callback is identified by a non-reused process-local
// token. Users acquire an Arc-backed lease before invoking native code;
// unregistration cannot free an in-flight callback or its old CodeImage.
mod callbacks;
pub use callbacks::{CallbackId,CallbackError,CallbackRegistry,CallbackLease};

pub const REASONS:usize=6;
#[derive(Copy,Clone,Debug,PartialEq,Eq)]
#[repr(usize)]
pub enum RetainReason {
 Handler=0,Continuation=1,Callback=2,Destructor=3,Timer=4,NativeIo=5,
}
impl RetainReason{
 pub const ALL:[RetainReason;REASONS]=[
  Self::Handler,Self::Continuation,Self::Callback,
  Self::Destructor,Self::Timer,Self::NativeIo,
 ];
}
#[derive(Debug,Clone,PartialEq,Eq)]
pub enum Error{Duplicate,Missing,VersionCollision}
#[derive(Debug,Clone)]
pub struct RetentionReport{
 pub release_id:[u8;32],pub version:u64,
 /// Counts are sampled; they can change immediately after this call.
 pub pinned_by_reason:[usize;REASONS],
 pub strong_refs:usize,
}
impl RetentionReport{
 pub fn total_pins(&self)->usize{self.pinned_by_reason.iter().sum()}
 pub fn can_reclaim(&self)->bool{self.total_pins()==0&&self.strong_refs==1}
}
struct Entry{
 image:Arc<CodeImage>,
 counters:Arc<[AtomicUsize;REASONS]>,
}
fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
 m.lock().unwrap_or_else(|e|e.into_inner())
}
pub struct ResidencyRegistry{
 images:Mutex<BTreeMap<[u8;32],Entry>>,
}
impl ResidencyRegistry{
 pub fn new()->Self{Self{images:Mutex::new(BTreeMap::new())}}
 pub fn register(&self,image:Arc<CodeImage>)->Result<(),Error>{
  let mut entries=lock(&self.images);
  if let Some(existing)=entries.get(&image.release_id){
   return if existing.image.version==image.version{
    Err(Error::Duplicate)
   }else{Err(Error::VersionCollision)};
  }
  entries.insert(image.release_id,Entry{
   image,counters:Arc::new(std::array::from_fn(|_|AtomicUsize::new(0))),
  });
  Ok(())
 }
 pub fn pin(&self,id:[u8;32],reason:RetainReason)->Result<ImagePin,Error>{
  let entries=lock(&self.images);
  let entry=entries.get(&id).ok_or(Error::Missing)?;
  let counters=Arc::clone(&entry.counters);
  counters[reason as usize].fetch_add(1,Ordering::AcqRel);
  Ok(ImagePin{
   code:Arc::clone(&entry.image),counters,reason,
  })
 }
 pub fn pins(&self,id:[u8;32])->Result<usize,Error>{
  let entries=lock(&self.images);
  let entry=entries.get(&id).ok_or(Error::Missing)?;
  Ok(entry.counters.iter().map(|value|value.load(Ordering::Acquire)).sum())
 }
 pub fn report(&self)->Vec<RetentionReport>{
  let entries=lock(&self.images);
  entries.iter().map(|(id,entry)|RetentionReport{
   release_id:*id,version:entry.image.version,
   pinned_by_reason:std::array::from_fn(|idx|entry.counters[idx].load(Ordering::Acquire)),
   strong_refs:Arc::strong_count(&entry.image),
  }).collect()
 }
 /// Reclaims only when the registry is the *sole* CodeImage owner, and all
 /// registered reference types are absent. Concurrency with pin is locked.
 pub fn reclaim(&self,id:[u8;32])->bool{
  let mut entries=lock(&self.images);
  let Some(entry)=entries.get(&id) else{return false;};
  if Arc::strong_count(&entry.image)!=1||
   entry.counters.iter().any(|counter|counter.load(Ordering::Acquire)!=0){
   return false;
  }
  // Detach under the registry mutex, but NEVER unload a native image
  // under it: guest/library destruction can re-enter registration APIs.
  let retired=entries.remove(&id);
  drop(entries);
  let _=std::panic::catch_unwind(std::panic::AssertUnwindSafe(move||drop(retired)));
  true
 }
 pub fn contains(&self,id:[u8;32])->bool{lock(&self.images).contains_key(&id)}
 pub fn registered(&self)->usize{lock(&self.images).len()}
}
impl Default for ResidencyRegistry{fn default()->Self{Self::new()}}
pub struct ImagePin{
 code:Arc<CodeImage>,
 counters:Arc<[AtomicUsize;REASONS]>,
 reason:RetainReason,
}
impl ImagePin{
 pub fn code(&self)->&Arc<CodeImage>{&self.code}
 pub fn reason(&self)->RetainReason{self.reason}
 /// Create an independent reference with a NEW classification. A running
 /// native callback is not an Actor continuation; reporting it separately
 /// explains why old code remains live after the Actor has finished.
 pub fn reclassify(&self,reason:RetainReason)->ImagePin{
  self.counters[reason as usize].fetch_add(1,Ordering::AcqRel);
  ImagePin{
   code:Arc::clone(&self.code),
   counters:Arc::clone(&self.counters),
   reason,
  }
 }
}
impl Clone for ImagePin{
 fn clone(&self)->Self{
  self.counters[self.reason as usize].fetch_add(1,Ordering::AcqRel);
  Self{code:Arc::clone(&self.code),counters:Arc::clone(&self.counters),reason:self.reason}
 }
}
impl Drop for ImagePin{
 fn drop(&mut self){
  let old=self.counters[self.reason as usize].fetch_sub(1,Ordering::AcqRel);
  debug_assert!(old>0,"resident code pin counter underflow");
 }
}
/// Holds native callback pointer or closure together with a native-image pin.
/// Dropping the wrapper destroys callback captures BEFORE releasing the pin.
pub struct PinnedCallback<F>{
 callback:Option<F>,
 guard:ImagePin,
}
impl<F>PinnedCallback<F>{
 pub fn new(callback:F,guard:ImagePin)->Self{Self{callback:Some(callback),guard}}
 /// Borrow a native callback while retaining its original image pin
 /// on the result. R can contain an owned clone of the callback or
 /// another native-code object; returning a bare R would allow that
 /// native code to outlive this PinnedCallback.
 pub fn with<R>(&self,invoke:impl FnOnce(&F)->R)->PinnedResource<R>{
  let result=catch_unwind(AssertUnwindSafe(||
   invoke(self.callback.as_ref().expect("callback alive"))
  ));
  match result{
   Ok(value)=>PinnedResource::new(value,self.guard.clone()),
   Err(payload)=>{
    // A panic payload may own native guest drop glue. Consume it
    // WHILE self still owns its CodeImage pin, then propagate a
    // sanitized panic instead of its now-destroyed native payload.
    drop(payload);
    std::panic::resume_unwind(Box::new("pinned callback invocation panicked"));
   }
  }
 }
 pub fn image_version(&self)->u64{self.guard.code.version}
 /// Transfer callback ownership to a user-supplied call, retaining
 /// the original CodeImage in the returned value as well.
 ///
 /// Returning R directly was NOT safe when R contained the moved callback
 /// (or its guest-owned native state): the wrapper's ImagePin would be
 /// dropped while R still carried a callable pointer into the old DLL.
 /// The result is therefore wrapped in `PinnedResource<R>` and retains
 /// the same classified residency reason until the result is dropped.
 pub fn run<R>(mut self,call:impl FnOnce(F)->R)->PinnedResource<R>{
  let callback=self.callback.take().expect("callback alive");
  let guard=self.guard.clone();
  let result=catch_unwind(AssertUnwindSafe(||call(callback)));
  match result{
   Ok(value)=>PinnedResource::new(value,guard),
   Err(payload)=>{
    // The callback has already been consumed, but both guards still
    // keep its native image live while its unwind payload is dropped.
    drop(payload);
    std::panic::resume_unwind(Box::new("pinned callback invocation panicked"));
   }
  }
 }
}
impl<F>Drop for PinnedCallback<F>{
 fn drop(&mut self){
  // The guest destructor for callback captures may execute native code,
  // therefore guard must be live during destruction.
  drop(self.callback.take());
 }
}
/// Same lifetime rule for native guest-owned resources and drop glue.
pub struct PinnedResource<T>{
 value:Option<T>,
 guard:ImagePin,
}
impl<T>PinnedResource<T>{
 pub fn new(value:T,guard:ImagePin)->Self{Self{value:Some(value),guard}}
 pub fn get(&self)->&T{self.value.as_ref().expect("pinned resource alive")}
 pub fn get_mut(&mut self)->&mut T{self.value.as_mut().expect("pinned resource alive")}
 pub fn version(&self)->u64{self.guard.code.version}
}
impl<T>Drop for PinnedResource<T>{
 fn drop(&mut self){drop(self.value.take());}
}
#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn pinned_native_callbacks_block_unload(){
  let registry=ResidencyRegistry::new();
  let id=[1u8;32];
  let image=Arc::new(CodeImage::new(1,id,1,()));
  registry.register(Arc::clone(&image)).unwrap();
  let callback=PinnedCallback::new(||42,registry.pin(id,RetainReason::Callback).unwrap());
  assert_eq!(*callback.with(|f|f()).get(),42);
  drop(image);
  assert!(!registry.reclaim(id));
  assert_eq!(registry.report()[0].pinned_by_reason[RetainReason::Callback as usize],1);
  drop(callback);
  assert!(registry.reclaim(id));
 }
 #[test]
 fn callback_reclassification_survives_original_continuation_release(){
  let registry=ResidencyRegistry::new();
  let id=[13u8;32];
  registry.register(Arc::new(CodeImage::new(13,id,1,()))).unwrap();
  let frame_pin=registry.pin(id,RetainReason::Continuation).unwrap();
  let callback_pin=frame_pin.reclassify(RetainReason::Callback);
  drop(frame_pin);
  let report=registry.report().pop().unwrap();
  assert_eq!(report.pinned_by_reason[RetainReason::Continuation as usize],0);
  assert_eq!(report.pinned_by_reason[RetainReason::Callback as usize],1);
  assert!(!registry.reclaim(id));
  drop(callback_pin);
  assert!(registry.reclaim(id));
 }
 #[test]
 fn reclaim_keepalive_destructor_can_query_residency_registry(){
  struct Reenter(std::sync::Weak<ResidencyRegistry>);
  impl Drop for Reenter {
   fn drop(&mut self) {
    if let Some(registry)=self.0.upgrade(){
     assert_eq!(registry.registered(),0);
    }
   }
  }
  let registry=Arc::new(ResidencyRegistry::new());
  let id=[44u8;32];
  registry.register(Arc::new(CodeImage::new(
   44,id,1,Reenter(Arc::downgrade(&registry))
  ))).unwrap();
  assert!(registry.reclaim(id));
 }
 #[test]
 fn cloning_pins_is_counted(){
  let registry=ResidencyRegistry::new();
  let id=[7u8;32];
  registry.register(Arc::new(CodeImage::new(7,id,1,()))).unwrap();
  let a=registry.pin(id,RetainReason::Continuation).unwrap();
  let b=a.clone();
  assert_eq!(registry.pins(id),Ok(2));
  drop(a);drop(b);
  assert!(registry.reclaim(id));
 }

 #[test]
 fn returned_callback_cannot_outlive_its_original_code_image_guard(){
  let registry=ResidencyRegistry::new();
  let id=[99u8;32];
  registry.register(Arc::new(CodeImage::new(99,id,1,()))).unwrap();
  let callback=PinnedCallback::new(
   ||42u64,registry.pin(id,RetainReason::Callback).unwrap()
  );
  // This returned closure is STILL callable native-backed work;
  // run() must NOT drop the sole old-image guard on return.
  let escaped=callback.run(|f|f);
  assert_eq!(registry.pins(id),Ok(1));
  assert!(!registry.reclaim(id));
  assert_eq!((escaped.get())(),42u64);
  drop(escaped);
  assert!(registry.reclaim(id));
 }
 #[test]
 fn pinned_callback_return_value_drops_before_its_image_guard(){
  let registry=Arc::new(ResidencyRegistry::new());
  let id=[100u8;32];
  registry.register(Arc::new(CodeImage::new(100,id,1,()))).unwrap();
  struct Captured{
   owner:Arc<ResidencyRegistry>,
   id:[u8;32],
  }
  impl Drop for Captured{
   fn drop(&mut self){
    assert!(self.owner.pins(self.id).unwrap()>0,
     "native return Drop must finish while CodeImage is pinned");
   }
  }
  let value=PinnedCallback::new(
   ||{},registry.pin(id,RetainReason::Callback).unwrap()
  ).run(|callback|{
   callback();
   Captured{owner:Arc::clone(&registry),id}
  });
  assert_eq!(registry.pins(id),Ok(1));
  drop(value);
  assert!(registry.reclaim(id));
 }

 #[test]
 fn borrowed_callback_return_clone_remains_guarded_after_parent_drop(){
  let registry=ResidencyRegistry::new();
  let id=[116u8;32];
  registry.register(Arc::new(CodeImage::new(116,id,1,()))).unwrap();
  let callback=PinnedCallback::new(
   Arc::new(||7u64),registry.pin(id,RetainReason::Callback).unwrap()
  );
  // Borrow-only APIs may return an owned clone of a callable guest
  // pointer; the result must retain its own native CodeImage pin.
  let copied=callback.with(Arc::clone);
  assert_eq!(registry.pins(id),Ok(2));
  drop(callback);
  assert_eq!(registry.pins(id),Ok(1));
  assert_eq!((copied.get())(),7);
  assert!(!registry.reclaim(id));
  drop(copied);
  assert!(registry.reclaim(id));
 }

 #[test]
 fn panic_payload_drop_from_borrowed_native_callback_keeps_old_image_pinned(){
  use std::sync::atomic::{AtomicBool,Ordering};
  struct NativePanic{
   registry:Arc<ResidencyRegistry>,
   id:[u8;32],
   observed:Arc<AtomicBool>,
  }
  impl Drop for NativePanic{
   fn drop(&mut self){
    assert!(self.registry.pins(self.id).unwrap()>0);
    self.observed.store(true,Ordering::Release);
   }
  }
  let registry=Arc::new(ResidencyRegistry::new());
  let id=[117u8;32];
  registry.register(Arc::new(CodeImage::new(117,id,1,()))).unwrap();
  let done=Arc::new(AtomicBool::new(false));
  let owner=Arc::clone(&registry);
  let mark=Arc::clone(&done);
  let callback=PinnedCallback::new(
   move||{std::panic::panic_any(NativePanic{
    registry:Arc::clone(&owner),id,observed:Arc::clone(&mark)
   });},
   registry.pin(id,RetainReason::Callback).unwrap()
  );
  let failure=std::panic::catch_unwind(AssertUnwindSafe(||{
   callback.with(|f|f());
  }));
  assert!(failure.is_err());
  assert!(done.load(Ordering::Acquire));
  assert_eq!(registry.pins(id),Ok(1));
  drop(callback);
  assert!(registry.reclaim(id));
 }
 #[test]
 fn panic_payload_drop_from_owned_native_callback_keeps_old_image_pinned(){
  use std::sync::atomic::{AtomicBool,Ordering};
  struct NativePanic{
   registry:Arc<ResidencyRegistry>,
   id:[u8;32],
   observed:Arc<AtomicBool>,
  }
  impl Drop for NativePanic{
   fn drop(&mut self){
    assert!(self.registry.pins(self.id).unwrap()>0);
    self.observed.store(true,Ordering::Release);
   }
  }
  let registry=Arc::new(ResidencyRegistry::new());
  let id=[118u8;32];
  registry.register(Arc::new(CodeImage::new(118,id,1,()))).unwrap();
  let done=Arc::new(AtomicBool::new(false));
  let owner=Arc::clone(&registry);
  let mark=Arc::clone(&done);
  let callback=PinnedCallback::new(
   move||{std::panic::panic_any(NativePanic{
    registry:Arc::clone(&owner),id,observed:Arc::clone(&mark)
   });},
   registry.pin(id,RetainReason::Callback).unwrap()
  );
  let failure=std::panic::catch_unwind(AssertUnwindSafe(||{
   callback.run(|f|f());
  }));
  assert!(failure.is_err());
  assert!(done.load(Ordering::Acquire));
  assert!(registry.reclaim(id));
 }
}
