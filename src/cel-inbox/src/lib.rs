//! A bounded append-only, hash-chained, locally durable Actor request inbox.
//! This is NOT exactly-once execution or protected against filesystem rollback.
//! The IntentLogged state is deliberately uncertain after a crash: the Host
//! MUST NOT replay the external effect without an external idempotency proof.
use std::collections::{HashMap,BinaryHeap};
use std::fs::{File,OpenOptions};
use std::io::{self,Read,Seek,SeekFrom,Write};
use std::path::{Path,PathBuf};
pub mod checkpoint;
pub use checkpoint::{CheckpointMetadata,CheckpointAnchor};
pub mod owner_fence;
pub use owner_fence::{OwnerEpoch,OwnerEpochAuthority,OwnerFence};
pub mod segmented;
pub use segmented::{ActiveSegment,SegmentAuthority};
pub mod tail_recovery;
pub use tail_recovery::{TailAudit,TailStatus,TailTransition};
use std::sync::{Arc,Mutex,MutexGuard};
use sha2::{Digest,Sha256};
use fs2::FileExt;
use cel_schema::{decode,Value};

const MAGIC:&[u8;8]=b"CELINBX1";
const DOMAIN:&[u8]=b"CEL-ACTOR-INBOX-v1\0";
const FIXED:usize=8+8+16+8+16+32+32+1+4;
const DIGEST:usize=32;
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct ActorKey{pub durable_id:u128,pub incarnation:u64}
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct RequestKey{pub actor:ActorKey,pub request_id:u128}
/// Last fsync-backed journal transition. Independently anchor both
/// sequence AND tip to detect append-tail alteration, not only rollback.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct JournalHead{pub sequence:u64,pub tip:[u8;32]}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct MaintenanceStatus{
 pub sequence:u64,
 pub journal_bytes:usize,
 pub estimated_checkpoint_bytes:Option<usize>,
 pub prepared:usize,
 pub uncertain:usize,
 pub committed:usize,
 pub poisoned:bool,
 pub sealed:bool,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum RotationDecision{
 BelowThreshold,
 /// A full-state checkpoint would save too little space; never
 /// rotate repeatedly just because the old log crossed a threshold.
 NoSpaceBenefit,
 Rotated(CheckpointMetadata),
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Phase{Prepared=1,IntentLogged=2,Committed=3}
impl Phase{
 fn decode(byte:u8)->Result<Self,Error>{
  match byte{1=>Ok(Self::Prepared),2=>Ok(Self::IntentLogged),
   3=>Ok(Self::Committed),_=>Err(Error::Corrupt)}
 }
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Entry{
 pub release_id:[u8;32],
 pub request_fingerprint:[u8;32],
 pub phase:Phase,
 pub frame:Vec<u8>,
 pub response:Option<Vec<u8>>,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Admission{
 New,
 Prepared,
 /// An effect MAY have happened. Do not repeat it automatically.
 Uncertain,
 Committed(Vec<u8>),
}
#[derive(Debug)]
pub enum Error{
 Io(io::Error),Corrupt,Capacity,Invalid,Conflict,State,Poisoned,
 Locked,Rollback,Sealed,UnanchoredCheckpoint,Unresolved,Fenced,
}
impl From<io::Error> for Error{fn from(e:io::Error)->Self{Self::Io(e)}}
fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
 m.lock().unwrap_or_else(|p|p.into_inner())
}
fn digest(prev:&[u8;32],data:&[u8])->[u8;32]{
 let mut sha=Sha256::new();
 sha.update(DOMAIN);sha.update(prev);sha.update(data);sha.finalize().into()
}
fn valid_payload(input:&[u8],require_record:bool)->bool{
 let Ok(value)=decode(input) else{return false;};
 !require_record||matches!(value,Value::Record(_))
}
fn admission(entry:&Entry)->Admission{
 match entry.phase{
  Phase::Prepared=>Admission::Prepared,
  Phase::IntentLogged=>Admission::Uncertain,
  Phase::Committed=>Admission::Committed(entry.response.clone().unwrap_or_default()),
 }
}
struct JournalState{
 file:File,
 path:PathBuf,
 generation:Option<u64>,
 entries:HashMap<RequestKey,Entry>,
 last_digest:[u8;32],
 sequence:u64,
 size:usize,
 poisoned:bool,
 sealed:bool,
}
pub struct DurableInbox{
 inner:Mutex<JournalState>,
 owner_fence:Option<OwnerFence>,
 segment_authority:Option<Arc<dyn SegmentAuthority>>,
}
impl DurableInbox{
 /// Single Runtime owner only. Another process must not share the same
 /// journal without an external OS/cluster fencing lock.
 pub fn open(path:&Path)->Result<Self,Error>{
  Self::open_with_floor(path,0)
 }
 /// The independent high-water mark must come from a separate
 /// anti-rollback authority (secure monotonic counter or consensus).
 /// Merely storing it beside this same journal does NOT prevent rollback.
 pub fn open_with_floor(path:&Path,min_sequence:u64)->Result<Self,Error>{
  Self::open_internal(path,min_sequence,None,true)
 }
 /// Strict initial migration/bootstrap inspection. Unlike open(),
 /// this NEVER creates a missing original journal and NEVER accepts
 /// an unanchored checkpoint prefix.
 pub fn open_existing(path:&Path,min_sequence:u64)->Result<Self,Error>{
  Self::open_internal(path,min_sequence,None,false)
 }
 /// Open a checkpoint ONLY if its sequence, old log chain head and
 /// checkpoint body digest match independently protected operator
 /// evidence. The caller must not read these expected values from the
 /// checkpoint file itself. Additional normal records may follow it.
 pub fn open_checkpoint(
  path:&Path,trusted:CheckpointAnchor
 )->Result<Self,Error>{
  Self::open_checkpoint_with_floor(path,trusted,trusted.source_sequence)
 }
 /// After cutover an independent high-water mark must continue to
 /// advance on every fsync-backed transaction. A valid checkpoint
 /// anchor alone cannot detect rollback of later appended records.
 pub fn open_checkpoint_with_floor(
  path:&Path,trusted:CheckpointAnchor,min_sequence:u64
 )->Result<Self,Error>{
  if min_sequence<trusted.source_sequence{return Err(Error::Rollback);}
  Self::open_internal(path,min_sequence,Some(trusted),false)
 }
 /// Strong fail-closed recovery when an independent authority tracks
 /// the EXACT final digest and sequence after checkpoint cutover.
 /// It rejects even same-sequence edits to appended journal records.
 pub fn open_checkpoint_with_verified_head(
  path:&Path,trusted:CheckpointAnchor,expected:JournalHead
 )->Result<Self,Error>{
  let inbox=Self::open_checkpoint_with_floor(
   path,trusted,expected.sequence
  )?;
  if inbox.checked_head()?!=expected{return Err(Error::Rollback);}
  Ok(inbox)
 }
 /// Resume the exact segment designated by an independent authority,
 /// never by a directory scan. Reject missing/wrong anchor, rollback
 /// floors, tampering and ownership revocation before returning work.
 pub fn open_latest_from_authority<A>(
  owner:OwnerEpoch,authority:Arc<A>
 )->Result<Self,Error>
 where A:SegmentAuthority+'static{
  owner.validate()?;
  authority.verify_current(owner)?;
  let current=authority.current_segment(owner)?;
  current.validate()?;
  if current.owner!=owner{return Err(Error::Fenced);}
  let inbox=if current.is_legacy_genesis(){
   let source=Self::open_internal(
    &current.path,current.min_sequence,None,false
   )?;
   if current.exact_head.is_some_and(|head|
     source.checked_head().ok()!=Some(head)
   ){return Err(Error::Rollback);}
   source
  }else{
   match current.exact_head{
    Some(head)=>Self::open_checkpoint_with_verified_head(
     &current.path,current.anchor,head
    )?,
    None=>Self::open_checkpoint_with_floor(
     &current.path,current.anchor,current.min_sequence
    )?,
   }
  };
  // The owner epoch may be unchanged while the SAME owner publishes
  // a newer generation during disk parsing. A second independently
  // linearizable directory read is mandatory after locking/opening
  // the selected file, before that instance can serve any request.
  let observed=authority.current_segment(owner)?;
  observed.validate()?;
  if observed!=current||observed.owner!=owner{
   return Err(Error::Fenced);
  }
  let fence=OwnerFence::new(owner,authority.clone())?;
  inbox.with_owner_fence(fence)?
   .with_segment_authority(authority)
 }
 /// Forensic, read-only inspection of a local source segment whose
 /// fsynced tail may be ahead of the external authoritative exact
 /// head after a lost/ambiguous CAS acknowledgement. Both whole-file
 /// validation and authority recheck occur under an exclusive OS file
 /// lock. Inspection NEVER publishes, truncates, or re-executes.
 pub fn inspect_authoritative_tail<A>(
  owner:OwnerEpoch,authority:&A
 )->Result<TailAudit,Error>
 where A:SegmentAuthority{
  let (inbox,_record,report)=
   Self::forensic_source(owner,authority)?;
  drop(inbox);
  Ok(report)
 }
 /// Atomic, evidence-driven adoption of a COMPLETE bounded orphan
 /// suffix. This does not replay or settle any Effect: IntentLogged
 /// remains Uncertain, and committed reply bytes remain unchanged.
 /// Review receives EVERY unanchored transition in original sequence
 /// order, including its exact hash-chain tip. A partial review is
 /// not accepted. The external authority performs one atomic CAS.
 ///
 /// Forensic reads and the CAS stay under one exclusive OS file lock.
 /// Failure/unknown outcome never authorizes a recovered writer;
 /// the next owner must re-check the independent selected head.
 pub fn adopt_reviewed_tail_from_authority<A,F>(
  owner:OwnerEpoch,authority:Arc<A>,review:F
 )->Result<Self,Error>
 where A:SegmentAuthority+'static,
       F:FnOnce(&TailAudit,&[TailTransition])->Result<(),Error>{
  let (source,record,report)=
   Self::forensic_source(owner,authority.as_ref())?;
  if report.status==TailStatus::Aligned{
   drop(source);
   return Self::open_latest_from_authority(owner,authority);
  }
  // Single orphan transitions use adopt_single_tail_from_authority;
  // the batch CAS is deliberately restricted to at least two entries.
  if report.unanchored_records<2||!report.review_complete()||
     report.local.sequence!=report.expected.sequence
      .checked_add(report.unanchored_records as u64)
      .ok_or(Error::Capacity)?{
   return Err(Error::Rollback);
  }
  review(&report,&report.review)?;
  // Hold the lock across fresh local durability and remote CAS.
  // No native callback may run in this procedure.
  {
   let state=lock(&source.inner);
   state.file.sync_all()?;
  }
  authority.verify_current(owner)?;
  let observed=authority.current_segment(owner)?;
  if observed!=record{return Err(Error::Fenced);}
  authority.publish_reconciled_tail(
   owner,record.generation,report.expected,report.local,
   report.unanchored_records
  )?;
  drop(source);
  Self::open_latest_from_authority(owner,authority)
 }
 /// Complete, page-by-page review of a LONG orphan suffix (>256).
 /// Every page MUST be approved while the SAME original OS file lock
 /// is held. No intermediate page is published to SegmentAuthority:
 /// either ALL records are adopted with ONE guarded external CAS, or
 /// the external exact head remains unchanged.
 ///
 /// The caller must arrange lease renewal through its Host supervisor:
 /// a human review that outlives the owner lease fails closed. The
 /// approval callback MUST NOT call back into this inbox (lock held).
 /// Neither this API nor the reviewer executes external Effects.
 pub fn adopt_paged_tail_from_authority<A,F>(
  owner:OwnerEpoch,authority:Arc<A>,page_size:usize,
  mut approve:F
 )->Result<Self,Error>
 where A:SegmentAuthority+'static,
       F:FnMut(&TailAudit,&[TailTransition])->Result<(),Error>{
  if page_size==0||page_size>tail_recovery::MAX_REVIEW_RECORDS{
   return Err(Error::Invalid);
  }
  let (source,record,report)=
   Self::forensic_source(owner,authority.as_ref())?;
  if report.status!=TailStatus::UnanchoredTail||
     report.unanchored_records<=tail_recovery::MAX_REVIEW_RECORDS{
   return Err(Error::Unresolved);
  }
  // Source was locked by forensic_source. A second full scan validates
  // and streams ALL records in bounded groups. No partial CAS allowed.
  let reviewed={
   let mut state=lock(&source.inner);
   state.file.seek(SeekFrom::Start(0))?;
   let mut bytes=Vec::new();
   state.file.read_to_end(&mut bytes)?;
   let approved=tail_recovery::review_paged(
    &bytes,&record,page_size,|page|approve(&report,page)
   )?;
   if approved!=report{return Err(Error::Rollback);}
   state.file.sync_all()?;
   approved
  };
  let count=u64::try_from(reviewed.unanchored_records)
   .map_err(|_|Error::Capacity)?;
  if count<=tail_recovery::MAX_REVIEW_RECORDS as u64||
     reviewed.expected.sequence.checked_add(count)!=
      Some(reviewed.local.sequence){
   return Err(Error::Rollback);
  }
  authority.verify_current(owner)?;
  if authority.current_segment(owner)?!=record{
   return Err(Error::Fenced);
  }
  authority.publish_reconciled_long_tail(
   owner,record.generation,reviewed.expected,reviewed.local,count
  )?;
  drop(source);
  // CAS may have committed before a crash/connection loss: only
  // externally selected exact-head recovery can return a writer.
  Self::open_latest_from_authority(owner,authority)
 }
 /// EXPLICIT operator-controlled adoption of exactly ONE complete
 /// unacknowledged journal transition. Requires a live, independently
 /// verified owner and an approval callback that reviews the forensic
 /// phase/key and authorizes only bookkeeping reconciliation.
 ///
 /// No external Effect is re-run. IntentLogged remains Uncertain,
 /// committed bytes are retained. The local file remains locked from
 /// inspection through sync_all and the authoritative CAS. If the
 /// response to CAS is ambiguous, do not guess: retry inspection with
 /// a fresh owner/authority decision. Never discard an orphan tail.
 pub fn adopt_single_tail_from_authority<A,F>(
  owner:OwnerEpoch,authority:Arc<A>,approve:F
 )->Result<Self,Error>
 where A:SegmentAuthority+'static,
       F:FnOnce(&TailAudit)->Result<(),Error>{
  let (source,record,report)=
   Self::forensic_source(owner,authority.as_ref())?;
  match report.status{
   TailStatus::Aligned=>{
    drop(source);
    return Self::open_latest_from_authority(owner,authority);
   }
   TailStatus::UnanchoredTail if report.unanchored_records==1&&
    report.local.sequence==report.expected.sequence.checked_add(1)
     .ok_or(Error::Capacity)?=>{}
   _=>return Err(Error::Rollback),
  }
  approve(&report)?;
  // No fallible external work may occur between the authoritative
  // CAS success and returning a freshly reopened, bound writer.
  // A failed/ambiguous CAS never authorizes the orphan locally.
  {
   let state=lock(&source.inner);
   state.file.sync_all()?;
  }
  authority.verify_current(owner)?;
  let still=authority.current_segment(owner)?;
  if still!=record{return Err(Error::Fenced);}
  authority.publish_head(
   owner,record.generation,report.expected,report.local
  )?;
  drop(source);
  Self::open_latest_from_authority(owner,authority)
 }
 fn forensic_source<A>(
  owner:OwnerEpoch,authority:&A
 )->Result<(Self,ActiveSegment,TailAudit),Error>
 where A:SegmentAuthority{
  owner.validate()?;
  authority.verify_current(owner)?;
  let record=authority.current_segment(owner)?;
  record.validate()?;
  if record.owner!=owner||record.exact_head.is_none(){
   return Err(Error::Fenced);
  }
  // Open WITHOUT authority's final floor, but never without the
  // checkpoint's own authenticated base: the objective here is to
  // classify a divergent/behind/extra tail rather than accept it.
  let baseline=if record.is_legacy_genesis(){None}else{
   Some(record.anchor)
  };
  let source=Self::open_internal(
   &record.path,record.anchor.source_sequence,baseline,false
  )?;
  // A checkpoint may contain entries that predate the raw tail.
  // Validate the snapshot ownership too; raw tail-only checks are
  // insufficient to stop foreign Actor data being adopted.
  {
   let state=lock(&source.inner);
   if state.entries.keys().any(|key|key.actor!=owner.actor){
    return Err(Error::Fenced);
   }
  }
  let report={
   let mut state=lock(&source.inner);
   state.file.seek(SeekFrom::Start(0))?;
   let mut bytes=Vec::new();
   state.file.read_to_end(&mut bytes)?;
   tail_recovery::audit(&bytes,&record)?
  };
  authority.verify_current(owner)?;
  let observed=authority.current_segment(owner)?;
  if observed!=record{return Err(Error::Fenced);}
  Ok((source,record,report))
 }
 fn open_internal(
  path:&Path,min_sequence:u64,
  anchor:Option<CheckpointAnchor>,create_missing:bool
 )->Result<Self,Error>{
  let mut file=OpenOptions::new().create(create_missing)
   .read(true).append(true).open(path)?;
  if !file.metadata()?.is_file(){return Err(Error::Invalid);}
  file.try_lock_exclusive().map_err(|e|{
   if e.kind()==io::ErrorKind::WouldBlock{Error::Locked}
   else{Error::Io(e)}
  })?;
  file.seek(SeekFrom::Start(0))?;
  let mut bytes=Vec::new();
  file.read_to_end(&mut bytes)?;
  let parsed=checkpoint::parse(&bytes)?;
  let (mut entries,mut offset,mut sequence,mut previous)=
   match parsed{
    Some(snapshot)=>{
     let metadata=snapshot.metadata;
     let expected=anchor.ok_or(Error::UnanchoredCheckpoint)?;
     if expected.source_sequence!=metadata.source_sequence||
        expected.source_tip!=metadata.source_tip||
        expected.checkpoint_tip!=metadata.checkpoint_tip{
      return Err(Error::Rollback);
     }
     (snapshot.entries,snapshot.bytes,
      metadata.source_sequence,metadata.checkpoint_tip)
    }
    None=>{
     if anchor.is_some(){return Err(Error::UnanchoredCheckpoint);}
     (HashMap::new(),0usize,0u64,[0u8;32])
    }
   };
  while offset<bytes.len(){
   let head_end=offset.checked_add(FIXED).ok_or(Error::Corrupt)?;
   let Some(head)=bytes.get(offset..head_end) else{return Err(Error::Corrupt);};
   if &head[..8]!=MAGIC{return Err(Error::Corrupt);}
   let read_u64=|span:std::ops::Range<usize>|->Result<u64,Error>{
    Ok(u64::from_le_bytes(head[span].try_into().map_err(|_|Error::Corrupt)?))
   };
   let seq=read_u64(8..16)?;
   if seq!=sequence.checked_add(1).ok_or(Error::Corrupt)?{
    return Err(Error::Corrupt);
   }
   let key=RequestKey{
    actor:ActorKey{
     durable_id:u128::from_le_bytes(head[16..32].try_into().map_err(|_|Error::Corrupt)?),
     incarnation:read_u64(32..40)?
    },
    request_id:u128::from_le_bytes(head[40..56].try_into().map_err(|_|Error::Corrupt)?),
   };
   let release_id:[u8;32]=head[56..88].try_into().map_err(|_|Error::Corrupt)?;
   let request_fingerprint:[u8;32]=head[88..120].try_into().map_err(|_|Error::Corrupt)?;
   let phase=Phase::decode(head[120])?;
   let size=u32::from_le_bytes(head[121..125].try_into().map_err(|_|Error::Corrupt)?) as usize;
   let payload_end=head_end.checked_add(size).ok_or(Error::Corrupt)?;
   let end=payload_end.checked_add(DIGEST).ok_or(Error::Corrupt)?;
   if end>bytes.len()||key.request_id==0||
    key.actor.durable_id==0||key.actor.incarnation==0{
    return Err(Error::Corrupt);
   }
   let expected=digest(&previous,&bytes[offset..payload_end]);
   if &bytes[payload_end..end]!=expected.as_slice(){return Err(Error::Corrupt);}
   let payload=&bytes[head_end..payload_end];
   match phase{
    Phase::Prepared=>{
     if entries.contains_key(&key)||release_id==[0;32]||
      !valid_payload(payload,true){return Err(Error::Corrupt);}
     entries.insert(key,Entry{
      release_id,request_fingerprint,phase,frame:payload.to_vec(),
      response:None,
     });
    }
    Phase::IntentLogged=>{
     if !payload.is_empty(){return Err(Error::Corrupt);}
     let previous=entries.get_mut(&key).ok_or(Error::Corrupt)?;
     if previous.phase!=Phase::Prepared||
      previous.release_id!=release_id||
      previous.request_fingerprint!=request_fingerprint{
      return Err(Error::Corrupt);
     }
     previous.phase=Phase::IntentLogged;
    }
    Phase::Committed=>{
     if !valid_payload(payload,false){return Err(Error::Corrupt);}
     let previous=entries.get_mut(&key).ok_or(Error::Corrupt)?;
     if previous.phase!=Phase::IntentLogged||
      previous.release_id!=release_id||
      previous.request_fingerprint!=request_fingerprint{
      return Err(Error::Corrupt);
     }
     previous.phase=Phase::Committed;
     previous.response=Some(payload.to_vec());
    }
   }
   previous=expected;sequence=seq;offset=end;
  }
  if sequence<min_sequence{return Err(Error::Rollback);}
  Ok(Self{inner:Mutex::new(JournalState{
   file,path:path.to_path_buf(),generation:None,
   entries,last_digest:previous,sequence,size:bytes.len(),
   poisoned:false,sealed:false
  }),owner_fence:None,segment_authority:None})
 }
 /// Bind the instance to ONE independently verifiable Actor owner.
 /// Only call while taking ownership, before placing this inbox in
 /// an Arc and before any Actor or Effect is admitted.
 pub fn with_owner_fence(mut self,owner:OwnerFence)->Result<Self,Error>{
  owner.verify()?;
  {
   let state=lock(&self.inner);
   if state.entries.keys().any(|key|key.actor!=owner.owner.actor){
    return Err(Error::Fenced);
   }
  }
  self.owner_fence=Some(owner);
  Ok(self)
 }
 /// Bind the writer to a specific externally published ACTIVE segment.
 /// Must be called before sharing the inbox. Unlike an OwnerEpoch check,
 /// this also rejects a same-epoch writer after another segment activates.
 /// The authority must already have an exact final chain head to support
 /// durable CAS after EVERY subsequent append. Never infer it locally.
 pub fn with_segment_authority<A>(mut self,authority:Arc<A>)
 ->Result<Self,Error>
 where A:SegmentAuthority+'static{
  let fence=self.owner_fence.as_ref().ok_or(Error::Fenced)?;
  fence.verify()?;
  let record=authority.current_segment(fence.owner)?;
  record.validate()?;
  let state=lock(&self.inner);
  let head=JournalHead{sequence:state.sequence,tip:state.last_digest};
  if record.owner!=fence.owner||record.path!=state.path||
     record.exact_head!=Some(head){return Err(Error::Fenced);}
  let generation=record.generation;
  drop(state);
  lock(&self.inner).generation=Some(generation);
  self.segment_authority=Some(authority);
  Ok(self)
 }
 /// Verify the current external owner while holding the local journal
 /// mutex. On lease loss permanently seal this process-local instance:
 /// a later re-acquisition must reopen/recover under an external fence.
 fn check_owner(
  &self,state:&mut JournalState,actor:Option<ActorKey>
 )->Result<(),Error>{
  if state.poisoned{return Err(Error::Poisoned);}
  if state.sealed{return Err(Error::Sealed);}
  if let Some(fence)=self.owner_fence.as_ref(){
   if actor.is_some_and(|actor|actor!=fence.owner.actor){
    return Err(Error::Fenced);
   }
   if fence.verify().is_err(){
    state.sealed=true;
    return Err(Error::Fenced);
   }
   if let Some(authority)=self.segment_authority.as_ref(){
    let actual=authority.current_segment(fence.owner);
    let head=JournalHead{
     sequence:state.sequence,tip:state.last_digest
    };
    if !matches!(actual,Ok(ref current) if
     current.validate().is_ok()&&
     current.owner==fence.owner&&
     current.path==state.path&&
     Some(current.generation)==state.generation&&
     current.exact_head==Some(head)){
     state.sealed=true;
     return Err(Error::Fenced);
    }
   }
  }
  Ok(())
 }
 fn append(
  &self,state:&mut JournalState,key:RequestKey,
  release_id:&[u8;32],request_fingerprint:&[u8;32],phase:Phase,payload:&[u8]
 )->Result<(),Error>{
  if state.poisoned{return Err(Error::Poisoned);}
  if state.sealed{return Err(Error::Sealed);}
  if key.request_id==0||key.actor.durable_id==0||key.actor.incarnation==0{return Err(Error::Invalid);}
  let payload_len=u32::try_from(payload.len()).map_err(|_|Error::Capacity)?;
  let sequence=state.sequence.checked_add(1).ok_or(Error::Capacity)?;
  let old=JournalHead{
   sequence:state.sequence,tip:state.last_digest
  };
  let mut bytes=Vec::with_capacity(FIXED+payload.len()+DIGEST);
  bytes.extend_from_slice(MAGIC);
  bytes.extend_from_slice(&sequence.to_le_bytes());
  bytes.extend_from_slice(&key.actor.durable_id.to_le_bytes());
  bytes.extend_from_slice(&key.actor.incarnation.to_le_bytes());
  bytes.extend_from_slice(&key.request_id.to_le_bytes());
  bytes.extend_from_slice(release_id);
  bytes.extend_from_slice(request_fingerprint);
  bytes.push(phase as u8);
  bytes.extend_from_slice(&payload_len.to_le_bytes());
  debug_assert_eq!(bytes.len(),FIXED);
  bytes.extend_from_slice(payload);
  let hash=digest(&state.last_digest,&bytes);
  bytes.extend_from_slice(&hash);
  let next=state.size.checked_add(bytes.len()).ok_or(Error::Capacity)?;
  // Commit-to-inbox protocol: write + sync_all BEFORE publishing in-memory
  // state or invoking external effects. Partial writes poison the instance.
  if let Err(e)=state.file.write_all(&bytes).and_then(|_|state.file.sync_all()){
   state.poisoned=true;return Err(Error::Io(e));
  }
  // The write has reached the local fsync barrier, but MUST NOT be
  // acknowledged to the Actor/Effect/client until the independently
  // protected exact head is durably advanced. Ambiguous CAS failure
  // leaves both local and remote logs for authoritative recovery.
  if let Some(authority)=self.segment_authority.as_ref(){
   let Some(fence)=self.owner_fence.as_ref() else{
    state.poisoned=true;return Err(Error::Fenced);
   };
   let Some(generation)=state.generation else{
    state.poisoned=true;return Err(Error::Fenced);
   };
   let newer=JournalHead{sequence,tip:hash};
   if let Err(err)=authority.publish_head(
    fence.owner,generation,old,newer
   ){
    state.poisoned=true;
    return Err(err);
   }
  }
  state.sequence=sequence;
  state.last_digest=hash;
  state.size=next;
  Ok(())
 }
 /// Record a canonical suspended frame BEFORE any side-effect submission.
 /// Duplicate IDs with a different request digest or release are rejected.
 pub fn prepare(
  &self,key:RequestKey,release_id:[u8;32],
  fingerprint:[u8;32],frame:&[u8],
 )->Result<Admission,Error>{
  if release_id==[0;32]||!valid_payload(frame,true){
   return Err(Error::Invalid);
  }
  let mut journal=lock(&self.inner);
  self.check_owner(&mut journal,Some(key.actor))?;
  if let Some(previous)=journal.entries.get(&key){
   if previous.release_id!=release_id||
    previous.request_fingerprint!=fingerprint||
    previous.frame!=frame{return Err(Error::Conflict);}
   return Ok(admission(previous));
  }
  let entry=Entry{
   release_id,request_fingerprint:fingerprint,
   phase:Phase::Prepared,frame:frame.to_vec(),response:None
  };
  self.append(&mut journal,key,&entry.release_id,&entry.request_fingerprint,Phase::Prepared,frame)?;
  journal.entries.insert(key,entry);
  Ok(Admission::New)
 }
 /// Fsync the irreversible INTENT marker before dispatching the external
 /// effect. After a crash this phase is Uncertain: never auto-retry it.
 pub fn mark_dispatched(&self,key:RequestKey)->Result<(),Error>{
  let mut journal=lock(&self.inner);
  self.check_owner(&mut journal,Some(key.actor))?;
  let (release_id,request_fingerprint)={
   let entry=journal.entries.get(&key).ok_or(Error::Invalid)?;
   if entry.phase!=Phase::Prepared{return Err(Error::State);}
   (entry.release_id,entry.request_fingerprint)
  };
  self.append(&mut journal,key,&release_id,&request_fingerprint,Phase::IntentLogged,&[])?;
  journal.entries.get_mut(&key).ok_or(Error::Corrupt)?.phase=Phase::IntentLogged;
  Ok(())
 }
 /// Sync the response record before reporting durable completion.
 /// This does NOT atomically commit an external database's side effect.
 pub fn complete(&self,key:RequestKey,reply:&[u8])->Result<(),Error>{
  if !valid_payload(reply,false){return Err(Error::Invalid);}
  let mut journal=lock(&self.inner);
  self.check_owner(&mut journal,Some(key.actor))?;
  let (release_id,request_fingerprint)={
   let entry=journal.entries.get(&key).ok_or(Error::Invalid)?;
   if entry.phase==Phase::Committed{
    if entry.response.as_deref()==Some(reply){return Ok(());}
    return Err(Error::Conflict);
   }
   if entry.phase!=Phase::IntentLogged{return Err(Error::State);}
   (entry.release_id,entry.request_fingerprint)
  };
  self.append(&mut journal,key,&release_id,&request_fingerprint,Phase::Committed,reply)?;
  let live=journal.entries.get_mut(&key).ok_or(Error::Corrupt)?;
  live.phase=Phase::Committed;
  live.response=Some(reply.to_vec());
  Ok(())
 }
 /// A validated durable lookup. Never expose an in-memory committed
 /// response as trustworthy if a preceding append/fsync failed and
 /// poisoned the journal. The caller must stop admitting/replaying
 /// external requests until a clean reopen and independent floor check.
 pub fn checked_find(&self,key:RequestKey)->Result<Option<Entry>,Error>{
  let mut state=lock(&self.inner);
  self.check_owner(&mut state,Some(key.actor))?;
  Ok(state.entries.get(&key).cloned())
 }
 /// Legacy inspection-only lookup. Do NOT use for execution or replay
 /// admission: it does not report poisoned journal state.
 pub fn find(&self,key:RequestKey)->Option<Entry>{
  lock(&self.inner).entries.get(&key).cloned()
 }
 pub fn pending_reconciliation(&self)->Vec<(RequestKey,Entry)>{
  lock(&self.inner).entries.iter()
   .filter(|(_,value)|value.phase==Phase::IntentLogged)
   .map(|(key,value)|(*key,value.clone())).collect()
 }
 /// Deterministic, bounded page of unresolved dispatches for one stable
 /// Actor identity. Keeps at most min(limit, 512) request IDs in memory
 /// while scanning the hash index, and only clones the returned frames.
 /// Cursor is exclusive; callers may restart a page after concurrent
 /// changes. It is NOT a transactionally frozen journal snapshot.
 pub fn pending_reconciliation_page(
  &self,actor:ActorKey,after_request_id:u128,limit:usize
 )->Vec<(RequestKey,Entry)>{
  let count=limit.min(512);
  if count==0{return Vec::new();}
  let journal=lock(&self.inner);
  let mut smallest=BinaryHeap::with_capacity(count);
  for (key,entry) in &journal.entries{
   if key.actor!=actor||key.request_id<=after_request_id||
      entry.phase!=Phase::IntentLogged{continue;}
   if smallest.len()<count{
    smallest.push(key.request_id);
   }else if smallest.peek().is_some_and(|last|key.request_id<*last){
    smallest.pop();
    smallest.push(key.request_id);
   }
  }
  smallest.into_sorted_vec().into_iter().filter_map(|request_id|{
   let key=RequestKey{actor,request_id};
   journal.entries.get(&key).cloned().map(|entry|(key,entry))
  }).collect()
 }
 /// Explicit OFFLINE maintenance hand-off: permanently seal the old
 /// process-local writer, fsync the source, and export a canonical full
 /// state checkpoint to a NEW path with create_new() semantics.
 ///
 /// The original file is never replaced, truncated or removed. The
 /// caller MUST quiesce all Actor/effect work first, then stop/drop
 /// the old Runtime and acquire a trusted external ownership fence
 /// before opening the destination with open_checkpoint(). A failure
 /// leaves the source sealed; restart from the original file rather
 /// than attempting an unsafe live rewrite.
 ///
 /// A successful export returns metadata that MUST be pinned in an
 /// independent monotonic/trusted authority, including both chain
 /// digests. A file-local manifest cannot protect against rollback.
 pub fn export_checkpoint(&self,destination:&Path)
 ->Result<CheckpointMetadata,Error>{
  self.export_checkpoint_inner(destination,false)
 }
 /// Operator-only maintenance option: preserve and retain all
 /// IntentLogged entries as Uncertain in the destination, without
 /// rerunning them. Only use after quiescing the Host and proving that
 /// no old callback/effect can still append a late completion.
 pub fn export_checkpoint_preserving_uncertain(&self,destination:&Path)
 ->Result<CheckpointMetadata,Error>{
  self.export_checkpoint_inner(destination,true)
 }
 fn export_checkpoint_inner(
  &self,destination:&Path,allow_uncertain:bool
 )->Result<CheckpointMetadata,Error>{
  let mut journal=lock(&self.inner);
  self.check_owner(&mut journal,None)?;
  // Do not quietly turn an executing effect into a permanently
  // unresolved request by sealing its writer during a normal export.
  if !allow_uncertain&&journal.entries.values().any(
   |entry|entry.phase==Phase::IntentLogged
  ){return Err(Error::Unresolved);}
  // Verify that the complete checkpoint can fit BEFORE sealing an
  // otherwise healthy Runtime. Capacity/validation errors should not
  // force a restart when no destination was ever written.
  let (bytes,metadata)=checkpoint::encode(&journal)?;
  journal.sealed=true;
  if let Err(err)=journal.file.sync_all(){
   journal.poisoned=true;
   return Err(Error::Io(err));
  }
  let mut target=OpenOptions::new().write(true).create_new(true)
   .open(destination)?;
  if let Err(err)=target.write_all(&bytes).and_then(|_|target.sync_all()){
   drop(target);
   let _=std::fs::remove_file(destination);
   return Err(Error::Io(err));
  }
  drop(target);
  // On Unix directory fsync seals the new directory entry. On Windows
  // there is no portable directory-sync contract in std::fs; the old
  // journal remains intact until an operator-verified durable cutover.
  #[cfg(unix)]
  {
   let directory=destination.parent().ok_or(Error::Invalid)?;
   let directory=if directory.as_os_str().is_empty(){
    Path::new(".")
   }else{directory};
   File::open(directory)?.sync_all()?;
  }
  Ok(metadata)
 }
 /// ONLINE full-state segment rollover. This same DurableInbox instance
 /// remains usable by every `Arc<DurableInbox>` and `DurableWireGate` holder.
 ///
 /// ALL prepare/intent/complete/replay operations are serialized on the
 /// journal mutex while the new segment is prepared. A new segment uses
 /// create_new, exclusive OS lock, full retained dedup/phase state,
 /// write_all+sync_all, and directory sync on Unix BEFORE publishing.
 /// The original segment is NEVER truncated, renamed or removed.
 ///
 /// An independent fenced owner MUST be attached. `publish` MUST
 /// perform a linearizable compare-and-swap from `old` to `metadata`,
 /// atomically recording the new destination path and checkpoint anchor
 /// in a durable external authority. It must not call methods on this
 /// inbox while the journal mutex is held (deadlock). If publication
 /// could have succeeded but returned error, we permanently poison
 /// this process-local writer; recovery MUST consult the authority.
 ///
 /// On Windows, std::fs does not guarantee directory entry fsync:
 /// the external publisher MUST verify storage durability separately
 /// before acknowledging activation. Provider-side owner epoch fencing
 /// remains mandatory. No unlimited unique-request compaction.
 pub fn rotate_online<P>(
  &self,destination:&Path,publish:P
 )->Result<CheckpointMetadata,Error>
 where P:FnOnce(JournalHead,CheckpointMetadata)->Result<(),Error>{
  // Once a writer is registered with SegmentAuthority, only the
  // managed generation-changing CAS is allowed to activate a new path.
  if self.segment_authority.is_some(){return Err(Error::Fenced);}
  self.rotate_inner(destination,publish,None)
 }
 fn rotate_inner<P>(
  &self,destination:&Path,publish:P,new_generation:Option<u64>
 )->Result<CheckpointMetadata,Error>
 where P:FnOnce(JournalHead,CheckpointMetadata)->Result<(),Error>{
  let mut journal=lock(&self.inner);
  if self.owner_fence.is_none(){return Err(Error::Fenced);}
  self.check_owner(&mut journal,None)?;
  let old=JournalHead{
   sequence:journal.sequence,tip:journal.last_digest
  };
  // Full state, including IntentLogged uncertainty, is retained.
  // Validation failure leaves the live source unchanged and writable.
  let (bytes,metadata)=checkpoint::encode(&journal)?;
  if let Err(e)=journal.file.sync_all(){
   journal.poisoned=true;return Err(Error::Io(e));
  }
  let mut target=OpenOptions::new().read(true)
   .append(true).create_new(true).open(destination)?;
  if let Err(e)=target.try_lock_exclusive(){
   return Err(if e.kind()==io::ErrorKind::WouldBlock{
    Error::Locked
   }else{Error::Io(e)});
  }
  if let Err(e)=target.write_all(&bytes).and_then(|_|target.sync_all()){
   return Err(Error::Io(e));
  }
  #[cfg(unix)]
  {
   let directory=destination.parent().ok_or(Error::Invalid)?;
   let directory=if directory.as_os_str().is_empty(){
    Path::new(".")
   }else{directory};
   File::open(directory)?.sync_all()?;
  }
  // The independent authority must pin the successor path/anchor
  // BEFORE any new request may be fsynced on that segment.
  if let Err(err)=publish(old,metadata){
   journal.poisoned=true;
   return Err(err);
  }
  // No fallible operation after external publication: this is the
  // local cutover linearization point. Existing Arc owners never
  // need to replace DurableInbox, and old file lock is released.
  journal.file=target;
  journal.path=destination.to_path_buf();
  if let Some(generation)=new_generation{
   journal.generation=Some(generation);
  }
  journal.size=metadata.bytes;
  journal.last_digest=metadata.checkpoint_tip;
  Ok(metadata)
 }
 /// Managed online rollover. The external SegmentAuthority MUST
 /// atomically reject a stale epoch, generation or source head and
 /// publish the successor path+anchor as one independently durable CAS.
 /// Every later reboot uses open_latest_from_authority(), not filename
 /// ordering. As with rotate_online(), there is no guaranteed
 /// interruption-free latency bound while fsync is held under the lock.
 pub fn rotate_online_managed<A:SegmentAuthority>(
  &self,destination:&Path,next_generation:u64,authority:&A
 )->Result<CheckpointMetadata,Error>{
  let owner=self.owner_fence.as_ref().ok_or(Error::Fenced)?.owner;
  if self.segment_authority.is_none(){return Err(Error::Fenced);}
  let current=authority.current_segment(owner)?;
  current.validate()?;
  if current.owner!=owner||
     current.generation.checked_add(1)!=Some(next_generation)||
     current.path==destination||
     current.path!=self.active_segment_path()?{
   return Err(Error::Fenced);
  }
  self.rotate_inner(destination,|old,metadata|{
   authority.verify_current(owner)?;
   let next=ActiveSegment{
    owner,generation:next_generation,path:destination.to_path_buf(),
    anchor:metadata.anchor(),min_sequence:metadata.source_sequence,
    // Checkpoint itself is the new segment's head. ALL subsequent
    // fsynced transitions synchronously advance this exact head and
    // floor through publish_head, before any success is returned.
    exact_head:Some(JournalHead{
     sequence:metadata.source_sequence,tip:metadata.checkpoint_tip
    }),
   };
   authority.publish_rotation(owner,old,&next)
  },Some(next_generation))
 }
 /// Poll-driven, one-shot managed rollover policy. There is no
 /// autonomous background task or implicit auto-deletion of segments.
 ///
 /// A rollover is attempted only if the current log crossed a legal
 /// threshold AND a complete retained-state checkpoint is estimated
 /// to save at least 4096 bytes. This avoids infinite near-capacity
 /// rotation when unique request IDs dominate retained history.
 ///
 /// Caller supplies an explicitly owned, unique successor filename.
 /// The external authority supplies the generation and enforces its
 /// CAS. Failure/ambiguity follows the same poisoning rules as the
 /// managed rollover path. Host remains responsible for deciding how
 /// to pause inbound requests and for segment retention policy.
 pub fn rotate_if_needed_managed<A:SegmentAuthority>(
  &self,threshold:usize,destination:&Path,authority:&A
 )->Result<RotationDecision,Error>{
  if threshold==0{return Err(Error::Invalid);}
  let owner=self.owner_fence.as_ref().ok_or(Error::Fenced)?.owner;
  if self.segment_authority.is_none(){return Err(Error::Fenced);}
  {
   let mut state=lock(&self.inner);
   self.check_owner(&mut state,None)?;
   if state.size<threshold{
    return Ok(RotationDecision::BelowThreshold);
   }
   let estimated=checkpoint::estimated_size(&state)?;
   if estimated.checked_add(4096).is_none_or(|n|n>=state.size){
    return Ok(RotationDecision::NoSpaceBenefit);
   }
  }
  let current=authority.current_segment(owner)?;
  current.validate()?;
  let next=current.generation.checked_add(1).ok_or(Error::Capacity)?;
  let result=self.rotate_online_managed(destination,next,authority)?;
  Ok(RotationDecision::Rotated(result))
 }
 /// Report the writer's current segment path only while its owner
 /// epoch is verified. An external authority must select this same
 /// path during recovery; file mtimes are never evidence of ownership.
 pub fn active_segment_path(&self)->Result<PathBuf,Error>{
  let mut journal=lock(&self.inner);
  self.check_owner(&mut journal,None)?;
  Ok(journal.path.clone())
 }
 /// Return the owner identity attached to this journal. This is
 /// metadata, NOT evidence that its lease remains valid. Every
 /// irreversible external Effect must independently present and
 /// validate this epoch at the provider commit boundary.
 pub fn owner_epoch(&self)->Option<OwnerEpoch>{
  self.owner_fence.as_ref().map(|fence|fence.owner)
 }
 /// Guarded threshold check. Calling rotate_online under high load
 /// pauses journal operations at its mutex; it is not a lock-free
 /// snapshot or a no-pause online compactor.
 pub fn needs_rollover(&self,at_or_above_bytes:usize)->Result<bool,Error>{
  let mut journal=lock(&self.inner);
  self.check_owner(&mut journal,None)?;
  Ok(journal.size>=at_or_above_bytes)
 }
 /// Obtain a stable view of the current chain tip only if journal
 /// writes remain healthy. Persist it in a separate authority before
 /// claiming strong replay/rollback safety for acknowledged work.
 pub fn checked_head(&self)->Result<JournalHead,Error>{
  let mut state=lock(&self.inner);
  self.check_owner(&mut state,None)?;
  Ok(JournalHead{sequence:state.sequence,tip:state.last_digest})
 }
 /// Nonmutating operator diagnostics; no fsync or write side effect.
 /// Counts current entries O(number of unique request IDs) once.
 /// A None estimate means that a full-state checkpoint is too large
 /// or invalid, not that dropping dedup history is authorized.
 pub fn maintenance_status(&self)->MaintenanceStatus{
  let journal=lock(&self.inner);
  let mut prepared=0usize;
  let mut uncertain=0usize;
  let mut committed=0usize;
  for entry in journal.entries.values(){
   match entry.phase{
    Phase::Prepared=>prepared+=1,
    Phase::IntentLogged=>uncertain+=1,
    Phase::Committed=>committed+=1,
   }
  }
  MaintenanceStatus{
   sequence:journal.sequence,journal_bytes:journal.size,
   estimated_checkpoint_bytes:checkpoint::estimated_size(&journal).ok(),
   prepared,uncertain,committed,
   poisoned:journal.poisoned,sealed:journal.sealed,
  }
 }
 pub fn is_sealed(&self)->bool{lock(&self.inner).sealed}
 pub fn entry_count(&self)->usize{lock(&self.inner).entries.len()}
 /// Number of fsync-backed journal transitions. Persist an external floor
 /// independently to detect full-record journal rollback on future opens.
 pub fn sequence(&self)->u64{lock(&self.inner).sequence}
}
#[cfg(test)]
mod tests{
 use super::*;
 use cel_schema::{encode,Value};
 use std::collections::BTreeMap;
 use std::sync::atomic::{AtomicU64,Ordering};
 fn path()->std::path::PathBuf{
  // The run prefix avoids stale paths after PID reuse; the atomic
  // sequence keeps parallel tests unique even within one clock tick.
  static RUN_NONCE:std::sync::LazyLock<u128>=std::sync::LazyLock::new(||{
   std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
    .unwrap().as_nanos()
  });
  static NEXT_PATH:AtomicU64=AtomicU64::new(0);
  let nonce=NEXT_PATH.fetch_add(1,Ordering::Relaxed);
  std::env::temp_dir().join(format!(
   "cel-inbox-{}-{}-{nonce}",std::process::id(),*RUN_NONCE
  ))
 }
 #[test]
 fn parallel_test_paths_are_unique(){
  let start=Arc::new(std::sync::Barrier::new(8));
  let workers=(0..8).map(|_|{
   let start=Arc::clone(&start);
   std::thread::spawn(move||{
    start.wait();
    (0..128).map(|_|path()).collect::<Vec<_>>()
   })
  }).collect::<Vec<_>>();
  let paths=workers.into_iter()
   .flat_map(|worker|worker.join().unwrap())
   .collect::<std::collections::HashSet<_>>();
  assert_eq!(paths.len(),8*128);
 }
 fn key()->RequestKey{RequestKey{actor:ActorKey{durable_id:0x2001,incarnation:1},request_id:37}}
 struct TestOwnerAuthority{
  epoch:std::sync::atomic::AtomicU64,
 }
 impl OwnerEpochAuthority for TestOwnerAuthority{
  fn verify_current(&self,owner:OwnerEpoch)->Result<(),Error>{
   use std::sync::atomic::Ordering;
   if owner.actor!=key().actor||owner.token!=0xabc||
      self.epoch.load(Ordering::SeqCst)!=owner.epoch{
    return Err(Error::Fenced);
   }
   Ok(())
  }
 }
 fn owned_inbox(path:&Path,authority:std::sync::Arc<TestOwnerAuthority>)
 ->DurableInbox{
  let owner=OwnerEpoch{actor:key().actor,epoch:1,token:0xabc};
  DurableInbox::open(path).unwrap()
   .with_owner_fence(OwnerFence::new(owner,authority).unwrap())
   .unwrap()
 }
 struct TestSegmentAuthority{
  epoch:std::sync::atomic::AtomicU64,
  active:Mutex<ActiveSegment>,
  expected:Mutex<Option<JournalHead>>,
 }
 impl OwnerEpochAuthority for TestSegmentAuthority{
  fn verify_current(&self,owner:OwnerEpoch)->Result<(),Error>{
   use std::sync::atomic::Ordering;
   if owner.actor!=key().actor||owner.epoch!=
     self.epoch.load(Ordering::SeqCst)||owner.token!=0xabc{
    return Err(Error::Fenced);
   }
   Ok(())
  }
 }
 impl SegmentAuthority for TestSegmentAuthority{
  fn current_segment(&self,owner:OwnerEpoch)->Result<ActiveSegment,Error>{
   self.verify_current(owner)?;
   Ok(lock(&self.active).clone())
  }
  fn publish_rotation(
   &self,owner:OwnerEpoch,expected:JournalHead,
   next:&ActiveSegment
  )->Result<(),Error>{
   self.verify_current(owner)?;
   let mut active=lock(&self.active);
   let mut head=lock(&self.expected);
   if next.owner!=owner||
      active.generation.checked_add(1)!=Some(next.generation)||
      head.as_ref()!=Some(&expected)||
      next.anchor.source_sequence!=expected.sequence||
      next.anchor.source_tip!=expected.tip{
    return Err(Error::Fenced);
   }
   next.validate()?;
   *active=next.clone();
   *head=Some(JournalHead{
    sequence:next.anchor.source_sequence,tip:next.anchor.checkpoint_tip
   });
   Ok(())
  }
  fn publish_reconciled_long_tail(
   &self,owner:OwnerEpoch,generation:u64,
   expected:JournalHead,updated:JournalHead,records:u64
  )->Result<(),Error>{
   self.verify_current(owner)?;
   if records<=tail_recovery::MAX_REVIEW_RECORDS as u64||
      expected.sequence.checked_add(records)!=Some(updated.sequence){
    return Err(Error::Fenced);
   }
   let mut active=lock(&self.active);
   let mut head=lock(&self.expected);
   if active.owner!=owner||active.generation!=generation||
      active.exact_head!=Some(expected)||*head!=Some(expected){
    return Err(Error::Fenced);
   }
   active.exact_head=Some(updated);
   active.min_sequence=updated.sequence;
   *head=Some(updated);
   Ok(())
  }
  fn publish_reconciled_tail(
   &self,owner:OwnerEpoch,generation:u64,
   expected:JournalHead,updated:JournalHead,records:usize
  )->Result<(),Error>{
   self.verify_current(owner)?;
   if !(2..=tail_recovery::MAX_REVIEW_RECORDS).contains(&records)||
      expected.sequence.checked_add(records as u64)!=
       Some(updated.sequence){return Err(Error::Fenced);}
   let mut active=lock(&self.active);
   let mut head=lock(&self.expected);
   if active.owner!=owner||active.generation!=generation||
      active.exact_head!=Some(expected)||
      *head!=Some(expected){return Err(Error::Fenced);}
   active.exact_head=Some(updated);
   active.min_sequence=updated.sequence;
   *head=Some(updated);
   Ok(())
  }
  fn publish_head(
   &self,owner:OwnerEpoch,generation:u64,
   expected:JournalHead,updated:JournalHead
  )->Result<(),Error>{
   self.verify_current(owner)?;
   if expected.sequence.checked_add(1)!=Some(updated.sequence)||
      updated.tip==[0;32]{return Err(Error::Fenced);}
   let mut active=lock(&self.active);
   let mut head=lock(&self.expected);
   if active.owner!=owner||active.generation!=generation||
      active.exact_head!=Some(expected)||
      *head!=Some(expected){
    return Err(Error::Fenced);
   }
   active.min_sequence=updated.sequence;
   active.exact_head=Some(updated);
   *head=Some(updated);
   Ok(())
  }
 }
 fn fresh_test_segment_authority(
  path:&Path,head:JournalHead
 )->(OwnerEpoch,Arc<TestSegmentAuthority>){
  let owner=OwnerEpoch{actor:key().actor,epoch:1,token:0xabc};
  let authority=Arc::new(TestSegmentAuthority{
   epoch:std::sync::atomic::AtomicU64::new(1),
   active:Mutex::new(ActiveSegment{
    owner,generation:1,path:path.to_path_buf(),
    anchor:CheckpointAnchor{
     source_sequence:0,source_tip:[0;32],checkpoint_tip:[0;32]
    },min_sequence:head.sequence,exact_head:Some(head),
   }),
   expected:Mutex::new(Some(head)),
  });
  (owner,authority)
 }
 #[test]
 fn managed_rotation_policy_skips_small_or_nonbeneficial_logs(){
  let source=path();let next=path();
  let genesis=JournalHead{sequence:0,tip:[0;32]};
  let (owner,authority)=fresh_test_segment_authority(&source,genesis);
  let inbox=DurableInbox::open(&source).unwrap()
   .with_owner_fence(OwnerFence::new(owner,authority.clone()).unwrap())
   .unwrap().with_segment_authority(authority.clone()).unwrap();
  assert!(matches!(
   inbox.rotate_if_needed_managed(1024,&next,authority.as_ref()),
   Ok(RotationDecision::BelowThreshold)
  ));
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  inbox.prepare(key(),[1;32],[2;32],&frame).unwrap();
  assert!(matches!(
   inbox.rotate_if_needed_managed(1,&next,authority.as_ref()),
   Ok(RotationDecision::NoSpaceBenefit)
  ));
  assert!(matches!(
   inbox.rotate_if_needed_managed(0,&next,authority.as_ref()),
   Err(Error::Invalid)
  ));
  assert!(!next.exists());
  assert_eq!(lock(&authority.active).generation,1);
  drop(inbox);
  std::fs::remove_file(source).unwrap();
 }
 #[test]
 fn reviewed_multi_record_tail_commits_all_at_once_without_running_effects(){
  let source=path();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let response=encode(&Value::U64(25)).unwrap();
  let writer=DurableInbox::open(&source).unwrap();
  writer.prepare(key(),[1;32],[2;32],&frame).unwrap();
  writer.mark_dispatched(key()).unwrap();
  writer.complete(key(),&response).unwrap();
  let local=writer.checked_head().unwrap();
  drop(writer);
  let (owner,authority)=fresh_test_segment_authority(
   &source,JournalHead{sequence:0,tip:[0;32]}
  );
  let mut approved=0usize;
  let adopted=DurableInbox::adopt_reviewed_tail_from_authority(
   owner,authority.clone(),|audit,records|{
    assert!(audit.review_complete());
    assert_eq!(audit.unanchored_records,3);
    assert_eq!(records.len(),3);
    assert_eq!(records[0].phase,Phase::Prepared);
    assert_eq!(records[1].phase,Phase::IntentLogged);
    assert_eq!(records[2].phase,Phase::Committed);
    assert_eq!(records[2].record_tip,local.tip);
    approved=records.len();
    Ok(())
   }
  ).unwrap();
  assert_eq!(approved,3);
  assert_eq!(adopted.checked_head().unwrap(),local);
  assert_eq!(lock(&authority.active).min_sequence,3);
  assert_eq!(adopted.prepare(key(),[1;32],[2;32],&frame).unwrap(),
   Admission::Committed(response));
  drop(adopted);
  std::fs::remove_file(source).unwrap();
 }
 #[test]
 fn paged_review_257_orphans_uses_multiple_bounded_pages_one_final_cas(){
  let source=path();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let writer=DurableInbox::open(&source).unwrap();
  for id in 1..=257u128{
   writer.prepare(RequestKey{
    actor:key().actor,request_id:id
   },[1;32],[2;32],&frame).unwrap();
  }
  let exact=writer.checked_head().unwrap();
  drop(writer);
  let genesis=JournalHead{sequence:0,tip:[0;32]};
  let (owner,authority)=fresh_test_segment_authority(&source,genesis);
  let mut counts=Vec::new();
  let mut seen=Vec::new();
  let adopted=DurableInbox::adopt_paged_tail_from_authority(
   owner,authority.clone(),64,|report,page|{
    assert_eq!(report.unanchored_records,257);
    assert!(!page.is_empty()&&page.len()<=64);
    counts.push(page.len());
    seen.extend(page.iter().map(|record|record.sequence));
    Ok(())
   }
  ).unwrap();
  assert_eq!(counts,vec![64,64,64,64,1]);
  assert_eq!(seen,(1..=257u64).collect::<Vec<_>>());
  assert_eq!(adopted.checked_head().unwrap(),exact);
  assert_eq!(lock(&authority.active).exact_head,Some(exact));
  assert_eq!(lock(&authority.active).min_sequence,257);
  drop(adopted);
  std::fs::remove_file(source).unwrap();
 }
 #[test]
 fn paged_review_rejection_cannot_publish_any_intermediate_head(){
  let source=path();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let writer=DurableInbox::open(&source).unwrap();
  for id in 1..=257u128{
   writer.prepare(RequestKey{
    actor:key().actor,request_id:id
   },[1;32],[2;32],&frame).unwrap();
  }
  drop(writer);
  let genesis=JournalHead{sequence:0,tip:[0;32]};
  let (owner,authority)=fresh_test_segment_authority(&source,genesis);
  let mut page=0usize;
  let outcome=DurableInbox::adopt_paged_tail_from_authority(
   owner,authority.clone(),128,|_,_|{
    page+=1;
    if page==2{Err(Error::Unresolved)}else{Ok(())}
   }
  );
  assert!(matches!(outcome,Err(Error::Unresolved)));
  assert_eq!(page,2);
  assert_eq!(lock(&authority.active).exact_head,Some(genesis));
  assert_eq!(lock(&authority.active).min_sequence,0);
  std::fs::remove_file(source).unwrap();
 }
 #[test]
 fn oversized_reconciliation_suffix_does_not_invoke_approval(){
  let source=path();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let writer=DurableInbox::open(&source).unwrap();
  for id in 1..=tail_recovery::MAX_REVIEW_RECORDS+1{
   let request=RequestKey{
    actor:key().actor,request_id:id as u128
   };
   writer.prepare(request,[1;32],[2;32],&frame).unwrap();
  }
  drop(writer);
  let original=JournalHead{sequence:0,tip:[0;32]};
  let (owner,authority)=fresh_test_segment_authority(&source,original);
  let audit=DurableInbox::inspect_authoritative_tail(
   owner,authority.as_ref()
  ).unwrap();
  assert_eq!(audit.unanchored_records,
   tail_recovery::MAX_REVIEW_RECORDS+1);
  assert!(!audit.review_complete());
  let mut approved=false;
  assert!(matches!(DurableInbox::adopt_reviewed_tail_from_authority(
   owner,authority.clone(),|_,_|{
    approved=true;Ok(())
   }
  ),Err(Error::Rollback)));
  assert!(!approved);
  assert_eq!(lock(&authority.active).exact_head,Some(original));
  std::fs::remove_file(source).unwrap();
 }
 #[test]
 fn reviewer_denial_does_not_advance_any_orphan_record(){
  let source=path();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let writer=DurableInbox::open(&source).unwrap();
  writer.prepare(key(),[1;32],[2;32],&frame).unwrap();
  writer.mark_dispatched(key()).unwrap();
  drop(writer);
  let baseline=JournalHead{sequence:0,tip:[0;32]};
  let (owner,authority)=fresh_test_segment_authority(&source,baseline);
  let result=DurableInbox::adopt_reviewed_tail_from_authority(
   owner,authority.clone(),|_,records|{
    assert_eq!(records.len(),2);
    Err(Error::Unresolved)
   }
  );
  assert!(matches!(result,Err(Error::Unresolved)));
  assert_eq!(lock(&authority.active).exact_head,Some(baseline));
  std::fs::remove_file(source).unwrap();
 }
 #[test]
 fn orphan_tail_requires_explicit_review_and_one_external_cas(){
  let source=path();
  let original=JournalHead{sequence:0,tip:[0;32]};
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let writer=DurableInbox::open(&source).unwrap();
  writer.prepare(key(),[1;32],[2;32],&frame).unwrap();
  let local=writer.checked_head().unwrap();
  drop(writer);
  let (owner,authority)=fresh_test_segment_authority(&source,original);
  let report=DurableInbox::inspect_authoritative_tail(
   owner,authority.as_ref()
  ).unwrap();
  assert_eq!(report.status,TailStatus::UnanchoredTail);
  assert_eq!(report.expected,original);
  assert_eq!(report.local,local);
  assert_eq!(report.unanchored_records,1);
  assert_eq!(report.examples[0].phase,Phase::Prepared);
  assert_eq!(report.examples[0].key,key());
  assert!(matches!(
   DurableInbox::adopt_single_tail_from_authority(
    owner,authority.clone(),|_|Err(Error::Unresolved)
   ),Err(Error::Unresolved)
  ));
  assert_eq!(lock(&authority.active).exact_head,Some(original));
  let adopted=DurableInbox::adopt_single_tail_from_authority(
   owner,authority.clone(),|audit|{
    assert_eq!(audit.local,local);
    assert_eq!(audit.examples[0].phase,Phase::Prepared);
    Ok(())
   }
  ).unwrap();
  assert_eq!(adopted.checked_head().unwrap(),local);
  assert_eq!(adopted.prepare(key(),[1;32],[2;32],&frame).unwrap(),
   Admission::Prepared);
  assert_eq!(lock(&authority.active).min_sequence,local.sequence);
  assert_eq!(lock(&authority.active).exact_head,Some(local));
  drop(adopted);
  std::fs::remove_file(source).unwrap();
 }
 #[test]
 fn multi_record_orphan_tail_is_never_automatically_adopted(){
  let source=path();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let writer=DurableInbox::open(&source).unwrap();
  writer.prepare(key(),[1;32],[2;32],&frame).unwrap();
  writer.mark_dispatched(key()).unwrap();
  drop(writer);
  let genesis=JournalHead{sequence:0,tip:[0;32]};
  let (owner,authority)=fresh_test_segment_authority(&source,genesis);
  let audit=DurableInbox::inspect_authoritative_tail(
   owner,authority.as_ref()
  ).unwrap();
  assert_eq!(audit.status,TailStatus::UnanchoredTail);
  assert_eq!(audit.unanchored_records,2);
  assert_eq!(audit.examples[1].phase,Phase::IntentLogged);
  let mut reviewed=false;
  assert!(matches!(
   DurableInbox::adopt_single_tail_from_authority(
    owner,authority.clone(),|_|{
     reviewed=true;Ok(())
    }
   ),Err(Error::Rollback)
  ));
  assert!(!reviewed);
  assert_eq!(lock(&authority.active).exact_head,Some(genesis));
  std::fs::remove_file(source).unwrap();
 }
 #[test]
 fn forensic_detects_divergent_equal_sequence_and_authority_ahead(){
  let source=path();
  let writer=DurableInbox::open(&source).unwrap();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  writer.prepare(key(),[1;32],[2;32],&frame).unwrap();
  let local=writer.checked_head().unwrap();
  drop(writer);
  let (owner,authority)=fresh_test_segment_authority(
   &source,JournalHead{sequence:local.sequence,tip:[99;32]}
  );
  assert_eq!(
   DurableInbox::inspect_authoritative_tail(
    owner,authority.as_ref()
   ).unwrap().status,
   TailStatus::Divergent
  );
  {
   let mut active=lock(&authority.active);
   active.min_sequence=local.sequence+1;
   active.exact_head=Some(JournalHead{
    sequence:local.sequence+1,tip:[88;32]
   });
  }
  assert_eq!(
   DurableInbox::inspect_authoritative_tail(
    owner,authority.as_ref()
   ).unwrap().status,
   TailStatus::AuthorityAhead
  );
  std::fs::remove_file(source).unwrap();
 }
 #[test]
 fn externally_selected_genesis_reopens_without_creating_missing_file(){
  let source=path();
  let owner=OwnerEpoch{actor:key().actor,epoch:1,token:0xabc};
  let authority=Arc::new(TestSegmentAuthority{
   epoch:std::sync::atomic::AtomicU64::new(1),
   active:Mutex::new(ActiveSegment{
    owner,generation:1,path:source.clone(),
    anchor:CheckpointAnchor{
     source_sequence:0,source_tip:[0;32],checkpoint_tip:[0;32]
    },min_sequence:0,exact_head:None,
   }),
   expected:Mutex::new(None),
  });
  assert!(matches!(
   DurableInbox::open_latest_from_authority(owner,Arc::clone(&authority)),
   Err(Error::Io(_))
  ));
  assert!(!source.exists(),"missing authority-selected log was created");
  let initial=DurableInbox::open(&source).unwrap();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  initial.prepare(key(),[1;32],[2;32],&frame).unwrap();
  let head=initial.checked_head().unwrap();
  {
   let mut record=lock(&authority.active);
   record.min_sequence=head.sequence;
   record.exact_head=Some(head);
  }
  drop(initial);
  let recovered=DurableInbox::open_latest_from_authority(
   owner,Arc::clone(&authority)
  ).unwrap();
  assert_eq!(recovered.prepare(key(),[1;32],[2;32],&frame).unwrap(),
   Admission::Prepared);
  assert_eq!(recovered.checked_head().unwrap(),head);
  drop(recovered);
  std::fs::remove_file(source).unwrap();
 }
 #[test]
 fn same_epoch_segment_switch_fences_old_writer_before_any_replay_or_append(){
  let old_path=path();
  let owner=OwnerEpoch{actor:key().actor,epoch:1,token:0xabc};
  let initial=JournalHead{sequence:0,tip:[0;32]};
  let authority=Arc::new(TestSegmentAuthority{
   epoch:std::sync::atomic::AtomicU64::new(1),
   active:Mutex::new(ActiveSegment{
    owner,generation:1,path:old_path.clone(),
    anchor:CheckpointAnchor{
     source_sequence:0,source_tip:[0;32],checkpoint_tip:[0;32]
    },min_sequence:0,exact_head:Some(initial)
   }),
   expected:Mutex::new(Some(initial)),
  });
  let inbox=DurableInbox::open(&old_path).unwrap()
   .with_owner_fence(OwnerFence::new(owner,authority.clone()).unwrap())
   .unwrap().with_segment_authority(authority.clone()).unwrap();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  inbox.prepare(key(),[1;32],[2;32],&frame).unwrap();
  let before=inbox.checked_head().unwrap();
  // Another process publishing a new segment under the SAME owner
  // epoch is enough to invalidate this old writer.
  lock(&authority.active).generation=2;
  assert!(matches!(inbox.checked_find(key()),Err(Error::Fenced)));
  assert!(inbox.is_sealed());
  assert!(matches!(inbox.mark_dispatched(key()),Err(Error::Sealed)));
  assert_eq!(inbox.sequence(),before.sequence);
  drop(inbox);
  std::fs::remove_file(old_path).unwrap();
 }
 struct RejectHeadAuthority{
  owner:OwnerEpoch,path:PathBuf,head:JournalHead,
 }
 impl OwnerEpochAuthority for RejectHeadAuthority{
  fn verify_current(&self,owner:OwnerEpoch)->Result<(),Error>{
   if owner==self.owner{Ok(())}else{Err(Error::Fenced)}
  }
 }
 impl SegmentAuthority for RejectHeadAuthority{
  fn current_segment(&self,owner:OwnerEpoch)->Result<ActiveSegment,Error>{
   self.verify_current(owner)?;
   Ok(ActiveSegment{
    owner,generation:1,path:self.path.clone(),
    anchor:CheckpointAnchor{
     source_sequence:0,source_tip:[0;32],checkpoint_tip:[0;32]
    },min_sequence:0,exact_head:Some(self.head)
   })
  }
  fn publish_rotation(
   &self,_:OwnerEpoch,_:JournalHead,_:&ActiveSegment
  )->Result<(),Error>{Err(Error::Fenced)}
  fn publish_head(
   &self,_:OwnerEpoch,_:u64,_:JournalHead,_:JournalHead
  )->Result<(),Error>{Err(Error::Fenced)}
 }
 #[test]
 fn failed_or_ambiguous_head_publication_never_acknowledges_fsynced_intent(){
  let source=path();
  let owner=OwnerEpoch{actor:key().actor,epoch:1,token:0xabc};
  let authority=Arc::new(RejectHeadAuthority{
   owner,path:source.clone(),
   head:JournalHead{sequence:0,tip:[0;32]}
  });
  let inbox=DurableInbox::open(&source).unwrap()
   .with_owner_fence(OwnerFence::new(owner,authority.clone()).unwrap())
   .unwrap().with_segment_authority(authority).unwrap();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  assert!(matches!(
   inbox.prepare(key(),[1;32],[2;32],&frame),Err(Error::Fenced)
  ));
  assert!(matches!(
   inbox.checked_find(key()),Err(Error::Poisoned)
  ));
  // A physical record may exist after an ambiguous remote CAS; it
  // cannot authorize any Actor Effect until trusted recovery resolves
  // the intended independent head/floor.
  assert!(std::fs::metadata(&source).unwrap().len()>0);
  drop(inbox);
  std::fs::remove_file(source).unwrap();
 }
 #[test]
 fn managed_segment_cas_and_restart_consult_external_authority(){
  let source=path();let next=path();
  let owner=OwnerEpoch{actor:key().actor,epoch:1,token:0xabc};
  let authority=Arc::new(TestSegmentAuthority{
   epoch:std::sync::atomic::AtomicU64::new(1),
   active:Mutex::new(ActiveSegment{
    owner,generation:1,path:source.clone(),
    anchor:CheckpointAnchor{
     source_sequence:0,source_tip:[0;32],checkpoint_tip:[0;32]
    },min_sequence:0,
    exact_head:Some(JournalHead{sequence:0,tip:[0;32]}),
   }),
   expected:Mutex::new(Some(JournalHead{sequence:0,tip:[0;32]})),
  });
  let inbox=DurableInbox::open(&source).unwrap()
   .with_owner_fence(OwnerFence::new(owner,authority.clone()).unwrap())
   .unwrap()
   .with_segment_authority(authority.clone()).unwrap();
  let request=key();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let reply=encode(&Value::U64(11)).unwrap();
  inbox.prepare(request,[1;32],[2;32],&frame).unwrap();
  inbox.mark_dispatched(request).unwrap();
  inbox.complete(request,&reply).unwrap();
  // Snapshot the inbox head BEFORE locking the authority. checked_head()
  // re-enters SegmentAuthority::current_segment, which takes the same
  // authority mutex; a guard held across it would self-deadlock.
  let head=inbox.checked_head().unwrap();
  assert_eq!(*lock(&authority.expected),Some(head));
  let meta=inbox.rotate_online_managed(&next,2,authority.as_ref()).unwrap();
  assert_eq!(inbox.active_segment_path().unwrap(),next);
  let (anchor,generation)={
   let active=lock(&authority.active);
   (active.anchor,active.generation)
  };
  assert_eq!(anchor,meta.anchor());
  assert_eq!(generation,2);
  let later=RequestKey{request_id:88,..key()};
  inbox.prepare(later,[1;32],[2;32],&frame).unwrap();
  let head=inbox.checked_head().unwrap();
  let (exact_head,min_sequence)={
   let active=lock(&authority.active);
   (active.exact_head,active.min_sequence)
  };
  assert_eq!(exact_head,Some(head));
  assert_eq!(min_sequence,meta.source_sequence+1);
  drop(inbox);
  let restored=DurableInbox::open_latest_from_authority(
   owner,Arc::clone(&authority)
  ).unwrap();
  assert_eq!(restored.prepare(request,[1;32],[2;32],&frame).unwrap(),
   Admission::Committed(reply));
  assert_eq!(restored.prepare(later,[1;32],[2;32],&frame).unwrap(),
   Admission::Prepared);
  assert_eq!(restored.sequence(),meta.source_sequence+1);
  drop(restored);
  // Distinct source journal remains; the active authority does not
  // consult filenames or directory modification times.
  std::fs::remove_file(source).unwrap();
  std::fs::remove_file(next).unwrap();
 }
 struct RacySegmentAuthority{
  owner:OwnerEpoch,
  first:ActiveSegment,
  reads:std::sync::atomic::AtomicUsize,
 }
 impl OwnerEpochAuthority for RacySegmentAuthority{
  fn verify_current(&self,owner:OwnerEpoch)->Result<(),Error>{
   if owner==self.owner{Ok(())}else{Err(Error::Fenced)}
  }
 }
 impl SegmentAuthority for RacySegmentAuthority{
  fn current_segment(&self,owner:OwnerEpoch)->Result<ActiveSegment,Error>{
   use std::sync::atomic::Ordering;
   self.verify_current(owner)?;
   let read=self.reads.fetch_add(1,Ordering::SeqCst);
   let mut segment=self.first.clone();
   if read>=1{
    segment.generation+=1;
    segment.path.set_extension("different");
   }
   Ok(segment)
  }
  fn publish_rotation(&self,_:OwnerEpoch,_:JournalHead,_:&ActiveSegment)
   ->Result<(),Error>{Err(Error::Fenced)}
  fn publish_head(
   &self,_:OwnerEpoch,_:u64,_:JournalHead,_:JournalHead
  )->Result<(),Error>{Err(Error::Fenced)}
 }
 #[test]
 fn restart_refuses_segment_generation_change_while_parsing_disk(){
  let source=path();let segment=path();
  let owner=OwnerEpoch{actor:key().actor,epoch:1,token:0xabc};
  let authority=Arc::new(TestOwnerAuthority{
   epoch:std::sync::atomic::AtomicU64::new(1)
  });
  let inbox=DurableInbox::open(&source).unwrap()
   .with_owner_fence(OwnerFence::new(owner,authority).unwrap())
   .unwrap();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  inbox.prepare(key(),[1;32],[2;32],&frame).unwrap();
  let meta=inbox.rotate_online(&segment,|_,_|Ok(())).unwrap();
  drop(inbox);
  let unstable=Arc::new(RacySegmentAuthority{
   owner,
   first:ActiveSegment{
    owner,generation:2,path:segment.clone(),anchor:meta.anchor(),
    min_sequence:meta.source_sequence,exact_head:None
   },
   reads:std::sync::atomic::AtomicUsize::new(0)
  });
  assert!(matches!(
   DurableInbox::open_latest_from_authority(owner,unstable),
   Err(Error::Fenced)
  ));
  std::fs::remove_file(source).unwrap();
  std::fs::remove_file(segment).unwrap();
 }
 #[test]
 fn online_rotation_keeps_same_arc_handlers_and_uncertain_entries(){
  let source=path();let segment=path();
  let authority=std::sync::Arc::new(TestOwnerAuthority{
   epoch:std::sync::atomic::AtomicU64::new(1)
  });
  let inbox=std::sync::Arc::new(owned_inbox(&source,authority));
  let held=std::sync::Arc::clone(&inbox);
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let reply=encode(&Value::U64(99)).unwrap();
  let uncommitted=RequestKey{request_id:98,..key()};
  inbox.prepare(key(),[1;32],[2;32],&frame).unwrap();
  inbox.mark_dispatched(key()).unwrap();
  inbox.complete(key(),&reply).unwrap();
  inbox.prepare(uncommitted,[1;32],[2;32],&frame).unwrap();
  inbox.mark_dispatched(uncommitted).unwrap();
  let previous=inbox.checked_head().unwrap();
  let metadata=inbox.rotate_online(&segment,|old,metadata|{
   assert_eq!(old,previous);
   assert_eq!(metadata.source_sequence,old.sequence);
   assert_eq!(metadata.source_tip,old.tip);
   Ok(())
  }).unwrap();
  assert_eq!(held.sequence(),previous.sequence);
  assert_eq!(held.prepare(key(),[1;32],[2;32],&frame).unwrap(),
   Admission::Committed(reply.clone()));
  assert_eq!(held.prepare(uncommitted,[1;32],[2;32],&frame).unwrap(),
   Admission::Uncertain);
  assert_eq!(held.pending_reconciliation().len(),1);
  // A worker that already holds this Arc can complete its original
  // dispatched request after the file switch, without reexecution.
  held.complete(uncommitted,&reply).unwrap();
  let new_head=inbox.checked_head().unwrap();
  assert_eq!(new_head.sequence,previous.sequence+1);
  drop(held);drop(inbox);
  assert_eq!(DurableInbox::open_with_floor(&source,previous.sequence)
   .unwrap().sequence(),previous.sequence);
  let restored=DurableInbox::open_checkpoint_with_verified_head(
   &segment,metadata.anchor(),new_head
  ).unwrap();
  assert_eq!(restored.prepare(uncommitted,[1;32],[2;32],&frame)
   .unwrap(),Admission::Committed(reply));
  drop(restored);
  std::fs::remove_file(source).unwrap();
  std::fs::remove_file(segment).unwrap();
 }
 #[test]
 fn stale_owner_is_sealed_before_request_admission_or_replay(){
  use std::sync::atomic::Ordering;
  let source=path();
  let authority=std::sync::Arc::new(TestOwnerAuthority{
   epoch:std::sync::atomic::AtomicU64::new(1)
  });
  let inbox=owned_inbox(&source,std::sync::Arc::clone(&authority));
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  inbox.prepare(key(),[1;32],[2;32],&frame).unwrap();
  authority.epoch.store(2,Ordering::SeqCst);
  assert!(matches!(inbox.checked_find(key()),Err(Error::Fenced)));
  assert!(inbox.is_sealed());
  assert!(matches!(inbox.mark_dispatched(key()),Err(Error::Sealed)));
  assert!(matches!(inbox.prepare(key(),[1;32],[2;32],&frame),
   Err(Error::Sealed)));
  drop(inbox);std::fs::remove_file(source).unwrap();
 }
 #[test]
 fn online_publish_ambiguity_poison_fences_old_journal(){
  let source=path();let successor=path();
  let authority=std::sync::Arc::new(TestOwnerAuthority{
   epoch:std::sync::atomic::AtomicU64::new(1)
  });
  let inbox=owned_inbox(&source,authority);
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  inbox.prepare(key(),[1;32],[2;32],&frame).unwrap();
  assert!(matches!(inbox.rotate_online(&successor,|_,_|Err(Error::Fenced)),
   Err(Error::Fenced)));
  assert!(matches!(inbox.checked_find(key()),Err(Error::Poisoned)));
  assert!(matches!(inbox.prepare(key(),[1;32],[2;32],&frame),
   Err(Error::Poisoned)));
  drop(inbox);
  // Recovery must consult external authority to decide which file
  // was committed; both files remain untouched for operator recovery.
  assert!(source.exists());assert!(successor.exists());
  std::fs::remove_file(source).unwrap();
  std::fs::remove_file(successor).unwrap();
 }
 #[test]
 fn durable_prepare_intent_and_commit_replay(){
  let path=path();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let reply=encode(&Value::I64(12)).unwrap();
  {
   let inbox=DurableInbox::open(&path).unwrap();
   assert_eq!(inbox.prepare(key(),[1;32],[2;32],&frame).unwrap(),Admission::New);
   assert_eq!(inbox.prepare(key(),[1;32],[2;32],&frame).unwrap(),Admission::Prepared);
   inbox.mark_dispatched(key()).unwrap();
   assert_eq!(inbox.prepare(key(),[1;32],[2;32],&frame).unwrap(),Admission::Uncertain);
   inbox.complete(key(),&reply).unwrap();
   assert_eq!(inbox.prepare(key(),[1;32],[2;32],&frame).unwrap(),
    Admission::Committed(reply.clone()));
  }
  let inbox=DurableInbox::open(&path).unwrap();
  assert_eq!(inbox.find(key()).unwrap().response,Some(reply));
  std::fs::remove_file(path).unwrap();
 }
 #[test]
 fn rejects_invalid_durable_identity_and_conflicting_replays(){
  let path=path();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let inbox=DurableInbox::open(&path).unwrap();
  let invalid=RequestKey{actor:ActorKey{durable_id:0,incarnation:1},request_id:37};
  assert!(matches!(inbox.prepare(invalid,[1;32],[2;32],&frame),Err(Error::Invalid)));
  let invalid_inc=RequestKey{actor:ActorKey{durable_id:0x2001,incarnation:0},request_id:37};
  assert!(matches!(inbox.prepare(invalid_inc,[1;32],[2;32],&frame),Err(Error::Invalid)));
  assert_eq!(inbox.prepare(key(),[1;32],[2;32],&frame).unwrap(),Admission::New);
  assert!(matches!(inbox.prepare(key(),[1;32],[3;32],&frame),Err(Error::Conflict)));
  drop(inbox);
  std::fs::remove_file(path).unwrap();
 }
 #[test]
 fn an_independent_floor_detects_complete_journal_rollback(){
  let path=path();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let inbox=DurableInbox::open_with_floor(&path,0).unwrap();
  inbox.prepare(key(),[1;32],[2;32],&frame).unwrap();
  inbox.mark_dispatched(key()).unwrap();
  assert_eq!(inbox.sequence(),2);
  drop(inbox);
  assert!(matches!(
   DurableInbox::open_with_floor(&path,3),Err(Error::Rollback)
  ));
  assert_eq!(DurableInbox::open_with_floor(&path,2).unwrap().sequence(),2);
  std::fs::remove_file(path).unwrap();
 }
 #[test]
 fn bounded_reconciliation_pages_return_stable_order_and_exact_actor(){
  let path=path();
  let inbox=DurableInbox::open(&path).unwrap();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let actor=key().actor;
  for id in [41u128,39,47,40,42]{
   let request=RequestKey{actor,request_id:id};
   inbox.prepare(request,[1;32],[2;32],&frame).unwrap();
   inbox.mark_dispatched(request).unwrap();
  }
  let other=RequestKey{
   actor:ActorKey{durable_id:actor.durable_id+1,incarnation:actor.incarnation},
   request_id:38,
  };
  inbox.prepare(other,[1;32],[2;32],&frame).unwrap();
  inbox.mark_dispatched(other).unwrap();
  assert!(inbox.pending_reconciliation_page(actor,0,0).is_empty());
  let first=inbox.pending_reconciliation_page(actor,0,2);
  assert_eq!(first.iter().map(|(key,_)|key.request_id).collect::<Vec<_>>(),
   vec![39,40]);
  let second=inbox.pending_reconciliation_page(actor,40,2);
  assert_eq!(second.iter().map(|(key,_)|key.request_id).collect::<Vec<_>>(),
   vec![41,42]);
  let third=inbox.pending_reconciliation_page(actor,42,2);
  assert_eq!(third.iter().map(|(key,_)|key.request_id).collect::<Vec<_>>(),
   vec![47]);
  let result=inbox.pending_reconciliation_page(actor,47,2);
  assert!(result.is_empty());
  assert_eq!(inbox.pending_reconciliation_page(other.actor,0,2).len(),1);
  drop(inbox);
  std::fs::remove_file(path).unwrap();
 }
 #[test]
 fn poisoned_journal_refuses_authoritative_read_even_with_cached_commit(){
  let path=path();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let reply=encode(&Value::U64(1)).unwrap();
  let inbox=DurableInbox::open(&path).unwrap();
  inbox.prepare(key(),[1;32],[2;32],&frame).unwrap();
  inbox.mark_dispatched(key()).unwrap();
  inbox.complete(key(),&reply).unwrap();
  assert!(inbox.checked_find(key()).unwrap().is_some());
  // Fault injection only: emulate the state after a failed sync_all.
  lock(&inbox.inner).poisoned=true;
  assert!(matches!(inbox.checked_find(key()),Err(Error::Poisoned)));
  assert!(matches!(inbox.prepare(key(),[1;32],[2;32],&frame),
   Err(Error::Poisoned)));
  drop(inbox);
  std::fs::remove_file(path).unwrap();
 }
 #[test]
 fn sealed_checkpoint_preserves_all_request_phases_and_chain_floor(){
  let source=path();
  let destination=path();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let response=encode(&Value::U64(777)).unwrap();
  let prepared=RequestKey{request_id:41,..key()};
  let uncertain=RequestKey{request_id:42,..key()};
  let committed=RequestKey{request_id:43,..key()};
  let original_size;
  let trusted;
  let old_sequence;
  {
   let inbox=DurableInbox::open(&source).unwrap();
   for request in [prepared,uncertain,committed]{
    assert_eq!(inbox.prepare(request,[7;32],[8;32],&frame).unwrap(),
     Admission::New);
   }
   inbox.mark_dispatched(uncertain).unwrap();
   inbox.mark_dispatched(committed).unwrap();
   inbox.complete(committed,&response).unwrap();
   old_sequence=inbox.sequence();
   original_size=std::fs::metadata(&source).unwrap().len();
   let before=inbox.maintenance_status();
   assert_eq!(before.prepared,1);
   assert_eq!(before.uncertain,1);
   assert_eq!(before.committed,1);
   assert_eq!(before.sequence,old_sequence);
   assert!(before.estimated_checkpoint_bytes.is_some());
   assert!(matches!(
    inbox.export_checkpoint(&destination),Err(Error::Unresolved)
   ));
   assert!(!inbox.is_sealed());
   let metadata=inbox.export_checkpoint_preserving_uncertain(&destination)
    .unwrap();
   assert_eq!(metadata.source_sequence,old_sequence);
   assert_eq!(metadata.entries,3);
   assert_eq!(Some(metadata.bytes),before.estimated_checkpoint_bytes);
   assert_eq!(metadata.bytes as u64,
    std::fs::metadata(&destination).unwrap().len());
   assert!((metadata.bytes as u64)<original_size,
    "the full-state checkpoint should eliminate old transitions");
   trusted=metadata.anchor();
   assert!(inbox.is_sealed());
   assert!(matches!(inbox.checked_find(committed),Err(Error::Sealed)));
   assert!(matches!(inbox.prepare(key(),[7;32],[8;32],&frame),
    Err(Error::Sealed)));
   assert!(matches!(inbox.mark_dispatched(prepared),Err(Error::Sealed)));
   assert!(matches!(inbox.complete(uncertain,&response),Err(Error::Sealed)));
  }
  assert!(matches!(
   DurableInbox::open_with_floor(&destination,0),
   Err(Error::UnanchoredCheckpoint)
  ));
  let mut wrong=trusted;
  wrong.source_tip[0]^=1;
  assert!(matches!(DurableInbox::open_checkpoint(&destination,wrong),
   Err(Error::Rollback)));
  let mut wrong=trusted;
  wrong.checkpoint_tip[0]^=1;
  assert!(matches!(DurableInbox::open_checkpoint(&destination,wrong),
   Err(Error::Rollback)));
  {
   let resumed=DurableInbox::open_checkpoint(&destination,trusted).unwrap();
   assert_eq!(resumed.sequence(),old_sequence);
   assert_eq!(resumed.entry_count(),3);
   assert_eq!(resumed.prepare(prepared,[7;32],[8;32],&frame).unwrap(),
    Admission::Prepared);
   assert_eq!(resumed.prepare(uncertain,[7;32],[8;32],&frame).unwrap(),
    Admission::Uncertain);
   assert_eq!(resumed.prepare(committed,[7;32],[8;32],&frame).unwrap(),
    Admission::Committed(response.clone()));
   assert_eq!(resumed.pending_reconciliation().len(),1);
   let new_key=RequestKey{request_id:44,..key()};
   assert_eq!(resumed.prepare(new_key,[7;32],[8;32],&frame).unwrap(),
    Admission::New);
   assert_eq!(resumed.sequence(),old_sequence+1);
  }
  // The independently anchored START checkpoint still validates when
  // new normal journal transitions have been appended after cutover.
  let resumed=DurableInbox::open_checkpoint(&destination,trusted).unwrap();
  assert_eq!(resumed.sequence(),old_sequence+1);
  assert_eq!(resumed.entry_count(),4);
  let head=resumed.checked_head().unwrap();
  assert_eq!(head.sequence,old_sequence+1);
  drop(resumed);
  let mut altered=head;
  altered.tip[0]^=1;
  assert!(matches!(
   DurableInbox::open_checkpoint_with_verified_head(
    &destination,trusted,altered
   ),Err(Error::Rollback)
  ));
  let strict=DurableInbox::open_checkpoint_with_verified_head(
   &destination,trusted,head
  ).unwrap();
  assert_eq!(strict.entry_count(),4);
  drop(strict);
  assert!(matches!(
   DurableInbox::open_checkpoint_with_floor(
    &destination,trusted,old_sequence+2
   ),Err(Error::Rollback)
  ));
  let validated=DurableInbox::open_checkpoint_with_floor(
   &destination,trusted,old_sequence+1
  ).unwrap();
  assert_eq!(validated.entry_count(),4);
  drop(validated);
  // The original has NEVER been replaced or truncated: an explicit
  // operator rollback policy can inspect it, subject to external floors.
  let old=DurableInbox::open_with_floor(&source,old_sequence).unwrap();
  assert_eq!(old.entry_count(),3);
  drop(old);
  std::fs::remove_file(&source).unwrap();
  std::fs::remove_file(&destination).unwrap();
 }
 #[test]
 fn checkpoint_tamper_and_duplicate_destination_fail_closed(){
  let source=path();
  let destination=path();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let trusted;
  {
   let inbox=DurableInbox::open(&source).unwrap();
   inbox.prepare(key(),[7;32],[8;32],&frame).unwrap();
   trusted=inbox.export_checkpoint(&destination).unwrap().anchor();
   assert!(matches!(inbox.export_checkpoint(&destination),Err(Error::Sealed)));
  }
  {
   use std::io::{Read as _,Seek as _,Write as _};
   let mut output=OpenOptions::new().read(true).write(true)
    .open(&destination).unwrap();
   let mut bytes=Vec::new();
   output.read_to_end(&mut bytes).unwrap();
   *bytes.last_mut().unwrap()^=1;
   output.seek(SeekFrom::Start(0)).unwrap();
   output.write_all(&bytes).unwrap();
   output.sync_all().unwrap();
  }
  assert!(matches!(
   DurableInbox::open_checkpoint(&destination,trusted),Err(Error::Corrupt)
  ));
  // On an existing destination, create_new never truncates the file,
  // and the source is sealed rather than continuing post-failure writes.
  let second=path();
  let inbox=DurableInbox::open(&second).unwrap();
  assert!(matches!(inbox.export_checkpoint(&destination),Err(Error::Io(_))));
  assert!(inbox.is_sealed());
  drop(inbox);
  std::fs::remove_file(&second).unwrap();
  std::fs::remove_file(&source).unwrap();
  std::fs::remove_file(&destination).unwrap();
 }
 #[test]
 fn dispatch_intent_restarts_as_uncertain_not_new(){
  let path=path();
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  {
   let inbox=DurableInbox::open(&path).unwrap();
   inbox.prepare(key(),[1;32],[2;32],&frame).unwrap();
   inbox.mark_dispatched(key()).unwrap();
  }
  let inbox=DurableInbox::open(&path).unwrap();
  assert_eq!(inbox.pending_reconciliation().len(),1);
  assert_eq!(inbox.prepare(key(),[1;32],[2;32],&frame).unwrap(),Admission::Uncertain);
  std::fs::remove_file(path).unwrap();
 }

 #[test]
 fn foreign_actor_key_returns_fenced_without_sealing_healthy_inbox(){
  let path=path();
  let authority=std::sync::Arc::new(TestOwnerAuthority{epoch:std::sync::atomic::AtomicU64::new(1)});
  let inbox=owned_inbox(&path,authority);
  let frame=encode(&Value::Record(BTreeMap::new())).unwrap();
  let foreign_key=RequestKey{actor:ActorKey{durable_id:99,incarnation:1},request_id:1};
  assert!(matches!(inbox.prepare(foreign_key,[1;32],[2;32],&frame),Err(Error::Fenced)));
  // Healthy inbox must still accept requests for its actual owner (not permanently sealed).
  assert_eq!(inbox.prepare(key(),[1;32],[2;32],&frame).unwrap(),Admission::New);
  drop(inbox);
  std::fs::remove_file(path).unwrap();
 }
}
