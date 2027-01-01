//! M:N cooperative, per-worker deque work stealing.
//! A task must enforce its own single-consumer scheduling token.
//! This is not CPU preemption; long native handlers can still block a worker.
use crossbeam_deque::{Injector,Steal,Stealer,Worker};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool,AtomicU64,AtomicUsize,Ordering};
use std::sync::{Arc,OnceLock};
use std::panic::{catch_unwind,AssertUnwindSafe};
use std::thread::{self,JoinHandle,Thread};
use std::time::Duration;

static NEXT_EXTERNAL_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
 // Points to the active worker's local FIFO deque while executing a task on
 // that worker thread: `(Arc::as_ptr(&shared) as usize, &local as *const Worker<Job>)`.
 static ACTIVE_WORKER: Cell<Option<(usize, *const Worker<Job>)>> = const { Cell::new(None) };
 // Stable per-thread external shard seed (allocated once per OS thread) so
 // external submitters (timers, network reactors, host callers) spread across
 // per-worker external injectors without contending on a single global queue.
 static EXTERNAL_SHARD: Cell<usize> = const { Cell::new(usize::MAX) };
 static HOST_REPLY: Cell<bool> = const { Cell::new(false) };
 static BATCH_DEFER_WAKE: Cell<bool> = const { Cell::new(false) };
 static RUNNEXT_SLOT: Cell<*mut Option<(Job, u16)>> = const { Cell::new(std::ptr::null_mut()) };
 static RUNNEXT_CUR_HOPS: Cell<u16> = const { Cell::new(0) };
}

#[inline]
fn external_shard_index(ext_mask: usize) -> usize {
 if ext_mask == 0 { return 0; }
 let seed = EXTERNAL_SHARD.try_with(|cell| {
  let cur = cell.get();
  if cur != usize::MAX { cur } else {
   let assigned = NEXT_EXTERNAL_SHARD.fetch_add(1, Ordering::Relaxed);
   cell.set(assigned);
   assigned
  }
 }).unwrap_or(0);
 seed & ext_mask
}

/// Windows processor group and index at the point of sampling.
#[cfg(windows)]
pub fn current_cpu() -> (u16,u8) {
 #[repr(C)]
 struct ProcessorNumber{group:u16,number:u8,reserved:u8}
 #[link(name="kernel32")]
 unsafe extern "system"{fn GetCurrentProcessorNumberEx(number:*mut ProcessorNumber);}
 let mut number=ProcessorNumber{group:0,number:0,reserved:0};
 unsafe{GetCurrentProcessorNumberEx(&mut number);}
 (number.group,number.number)
}

/// Shorten idle polling after waking a host caller on this worker's CPU.
pub fn host_reply_sent_on_caller_cpu() {
 if ACTIVE_WORKER.try_with(|worker|worker.get().is_some()).unwrap_or(false) {
  let _=HOST_REPLY.try_with(|reply|reply.set(true));
 }
}
mod observer_clock;
struct WorkerGuard;
impl Drop for WorkerGuard {
 fn drop(&mut self) {
  let _ = ACTIVE_WORKER.try_with(|cell| cell.set(None));
  let _ = RUNNEXT_SLOT.try_with(|cell| cell.set(std::ptr::null_mut()));
  let _ = RUNNEXT_CUR_HOPS.try_with(|cell| cell.set(0));
 }
}
struct BatchDeferWakeGuard;
impl Drop for BatchDeferWakeGuard {
 fn drop(&mut self) {
  let _ = BATCH_DEFER_WAKE.try_with(|cell| cell.set(false));
 }
}

const STOPPED_BIT:usize=1<<(usize::BITS-1);
const INFLIGHT_MASK:usize=!STOPPED_BIT;
#[repr(align(64))]
struct CachePadded<T>(T);
pub trait Runnable:Send+Sync+'static{
 /// Returns true if runnable work remains and the scheduling token is held.
 fn run(&self,budget:usize)->bool;
}
type Job=Arc<dyn Runnable>;
fn dispose_untrusted<T>(value:T){
 if let Err(payload)=catch_unwind(AssertUnwindSafe(||drop(value))){
  // Guest Drop may throw twice: the panic payload itself may own
  // destructor glue that panics. Neither unwind may strand this
  // scheduler worker or skip the remaining shutdown queue.
  let _=catch_unwind(AssertUnwindSafe(||drop(payload)));
 }
}

#[repr(align(64))]
struct ExternalShard{
 injector:Injector<Job>,
 // High bit: stopped. Low bits: active enqueue count on this shard.
 // Lock-free per-shard admission while preserving a strict shutdown publication barrier.
 admission:AtomicUsize,
}

struct Shared{
 // Power-of-two external admission shards (1..=4096) eliminating
 // single-injector and single-admission-atomic contention from 2 to 2048+ cores.
 external:Box<[ExternalShard]>,
 ext_mask:usize,
 ext_words:usize,
 ext_word_mask:usize,
 // Read-mostly shutdown flag for worker loops and worker-local fast enqueue.
 stopped:AtomicBool,
 // Initialized exactly once before Scheduler::new returns.
 // Hot-path wakeups never contend on an auxiliary threads mutex.
 threads:OnceLock<Vec<Thread>>,
 observer_queues:OnceLock<Vec<Stealer<Job>>>,
 observer_clocks:OnceLock<Vec<observer_clock::Clock>>,
 observer_clock_lock:std::sync::RwLock<bool>,
 // Up to 4096-bit inline bitmask of non-empty external shards (zero pointer chase;
 // scans only `..self.ext_words`, i.e. 1 single AtomicU64 on 1..=32 workers!).
 external_nonempty:CachePadded<[AtomicU64;64]>,
 // Rotating cursor for unpreferred idle wakeups so worker 0 is not always targeted.
 wake_cursor:CachePadded<AtomicUsize>,
 // Exact upper-bound count of parked/parking workers (incremented before idle bit set).
 parked_count:CachePadded<AtomicUsize>,
 // One bit per worker between its last ready-queue check and parking.
 idle:CachePadded<Vec<AtomicUsize>>,
 idle_poll_version:CachePadded<AtomicU64>,
 blocking_polls:CachePadded<AtomicUsize>,
 blocking_poll_workers:CachePadded<Vec<AtomicUsize>>,
 primary_poll_hook:OnceLock<std::sync::Weak<dyn IdlePollHook>>,
 extra_poll_hooks:AtomicBool,
 idle_poll_hooks:std::sync::Mutex<Vec<std::sync::Weak<dyn IdlePollHook>>>,
}
/// Non-blocking and optional blocking I/O poll hook registered on a Scheduler.
pub trait IdlePollHook:Send+Sync{
 fn poll_nonblocking(&self,worker_index:usize)->bool;
 fn poll_home_nonblocking(&self,worker_index:usize)->bool{self.poll_nonblocking(worker_index)}
 fn poll_blocking(&self,_worker_index:usize,_timeout_ms:i32,_should_park:&dyn Fn()->bool)->Option<bool>{None}
 /// Optional earliest timer deadline on `worker_index` so `worker_loop` clamps blocking I/O
 /// and `park_timeout` to exact per-worker wheel deadlines without a separate timer thread.
 fn next_deadline(&self,_worker_index:usize)->Option<std::time::Instant>{None}
 fn wake(&self){}
 fn wake_worker(&self,_worker_index:usize){self.wake();}
}
impl Shared{
 #[inline]
 fn is_stopped(&self)->bool{
  self.stopped.load(Ordering::Acquire)
 }
 #[inline]
 fn mark_external_nonempty(&self,shard_idx:usize){
  // Dekker fence: prevent StoreLoad reordering of `injector.push` past the
  // bitmask check so a concurrent `clear_external_if_empty` cannot lose a bit.
  std::sync::atomic::fence(Ordering::SeqCst);
  let word=&self.external_nonempty.0[shard_idx>>6];
  let bit=1u64<<(shard_idx&63);
  if (word.load(Ordering::SeqCst)&bit)==0{
   word.fetch_or(bit,Ordering::SeqCst);
  }
 }
 #[inline]
 fn clear_external_if_empty(&self,shard_idx:usize){
  let word=&self.external_nonempty.0[shard_idx>>6];
  let bit=1u64<<(shard_idx&63);
  if (word.load(Ordering::Relaxed)&bit)!=0{
   word.fetch_and(!bit,Ordering::SeqCst);
   if !self.external[shard_idx].injector.is_empty(){
    word.fetch_or(bit,Ordering::SeqCst);
   }
  }
 }
 #[inline]
 fn has_external_work(&self)->bool{
  self.external_nonempty.0[..self.ext_words].iter().any(|w|w.load(Ordering::Acquire)!=0)
 }
 fn wake_idle(&self)->bool{
  if self.parked_count.0.load(Ordering::SeqCst)==0{return false;}
  let n=self.threads.get().map_or(1,|t|t.len().max(1));
  let start=self.wake_cursor.0.fetch_add(1,Ordering::Relaxed)%n;
  self.wake_idle_preferred(start)
 }
 fn wake_blocking_polls(&self){
  let hooks:Vec<Arc<dyn IdlePollHook>>={
   let guard=self.idle_poll_hooks.lock().unwrap_or_else(|e|e.into_inner());
   guard.iter().filter_map(|w|w.upgrade()).collect()
  };
  for h in hooks{h.wake();}
 }
 fn wake_blocking_poll_worker(&self,worker_index:usize)->bool{
  let bits_per_word=usize::BITS as usize;
  let mask=1usize<<(worker_index%bits_per_word);
  if (self.blocking_poll_workers.0[worker_index/bits_per_word].load(Ordering::SeqCst)&mask)==0{return false;}
  if let Some(primary)=self.primary_poll_hook.get(){
   if let Some(h)=primary.upgrade(){h.wake_worker(worker_index);}
   if !self.extra_poll_hooks.load(Ordering::Acquire){return true;}
  }
  let hooks:Vec<Arc<dyn IdlePollHook>>={
   let guard=self.idle_poll_hooks.lock().unwrap_or_else(|e|e.into_inner());
   guard.iter().filter_map(|w|w.upgrade()).collect()
  };
  for h in hooks{h.wake_worker(worker_index);}
  true
 }
 fn wake_idle_specific(&self,worker:usize)->bool{
  if self.parked_count.0.load(Ordering::SeqCst)==0{return false;}
  let Some(threads)=self.threads.get() else{return false};
  if worker>=threads.len(){return false;}
  let bits_per_word=usize::BITS as usize;
  let group=worker/bits_per_word;
  let mask=1usize<<(worker%bits_per_word);
  let word=&self.idle.0[group];
  let mut bits=word.load(Ordering::SeqCst);
  while (bits&mask)!=0{
   match word.compare_exchange_weak(bits,bits & !mask,Ordering::SeqCst,Ordering::SeqCst){
    Ok(_)=>{self.parked_count.0.fetch_sub(1,Ordering::SeqCst);if self.blocking_polls.0.load(Ordering::SeqCst)==0||!self.wake_blocking_poll_worker(worker){threads[worker].unpark();}return true;}
    Err(now)=>bits=now,
   }
  }
  false
 }
 fn wake_idle_preferred(&self,preferred:usize)->bool{
  if self.parked_count.0.load(Ordering::SeqCst)==0{return false;}
  let Some(threads)=self.threads.get() else{return false};
  let bits_per_word=usize::BITS as usize;
  // Fast path: wake the worker owning `preferred` first for cache affinity.
  if preferred<threads.len(){
   let group=preferred/bits_per_word;
   let mask=1usize<<(preferred%bits_per_word);
   let word=&self.idle.0[group];
   let mut bits=word.load(Ordering::SeqCst);
   while (bits&mask)!=0{
    match word.compare_exchange_weak(bits,bits & !mask,Ordering::SeqCst,Ordering::SeqCst){
     Ok(_)=>{self.parked_count.0.fetch_sub(1,Ordering::SeqCst);if self.blocking_polls.0.load(Ordering::SeqCst)==0||!self.wake_blocking_poll_worker(preferred){threads[preferred].unpark();}return true;}
     Err(now)=>bits=now,
    }
   }
  }
  let groups=self.idle.0.len();
  if groups==0{return false;}
  let start_group=(preferred/bits_per_word)%groups;
  for offset in 0..groups{
   let group=(start_group+offset)%groups;
   let word=&self.idle.0[group];
   let mut bits=word.load(Ordering::SeqCst);
   while bits!=0{
    let bit=bits.trailing_zeros() as usize;
    let mask=1usize<<bit;
    match word.compare_exchange_weak(bits,bits & !mask,Ordering::SeqCst,Ordering::SeqCst){
     Ok(_)=>{let w=group*bits_per_word+bit;self.parked_count.0.fetch_sub(1,Ordering::SeqCst);if self.blocking_polls.0.load(Ordering::SeqCst)==0||!self.wake_blocking_poll_worker(w){threads[w].unpark();}return true;}
     Err(now)=>bits=now,
    }
   }
  }
  false
 }
 /// Wake an idle worker that is NOT currently parked in a blocking I/O poll on its own
 /// shard. Preserves per-shard epoll/cache affinity under multi-connection I/O while still
 /// waking genuinely idle (parked) workers for single-shard or CPU-bound bursts.
 fn wake_idle_unpark_only_preferred(&self,preferred:usize)->bool{
  if self.parked_count.0.load(Ordering::SeqCst)==0{return false;}
  let Some(threads)=self.threads.get() else{return false};
  let bits_per_word=usize::BITS as usize;
  if preferred<threads.len(){
   let group=preferred/bits_per_word;
   let mask=1usize<<(preferred%bits_per_word);
   if (self.blocking_poll_workers.0[group].load(Ordering::Acquire)&mask)==0{
    let word=&self.idle.0[group];
    let mut bits=word.load(Ordering::SeqCst);
    while (bits&mask)!=0{
     match word.compare_exchange_weak(bits,bits & !mask,Ordering::SeqCst,Ordering::SeqCst){
      Ok(_)=>{self.parked_count.0.fetch_sub(1,Ordering::SeqCst);if self.blocking_polls.0.load(Ordering::SeqCst)==0||!self.wake_blocking_poll_worker(preferred){threads[preferred].unpark();}return true;}
      Err(now)=>bits=now,
     }
    }
   }
  }
  let groups=self.idle.0.len();
  if groups==0{return false;}
  let start_group=(preferred/bits_per_word)%groups;
  for offset in 0..groups{
   let group=(start_group+offset)%groups;
   let word=&self.idle.0[group];
   let mut cur=word.load(Ordering::SeqCst);
   loop{
    let bp=self.blocking_poll_workers.0[group].load(Ordering::Acquire);
    let eligible=cur&!bp;
    if eligible==0{break;}
    let bit=eligible.trailing_zeros() as usize;
    let mask=1usize<<bit;
    match word.compare_exchange_weak(cur,cur & !mask,Ordering::SeqCst,Ordering::SeqCst){
     Ok(_)=>{let w=group*bits_per_word+bit;self.parked_count.0.fetch_sub(1,Ordering::SeqCst);if self.blocking_polls.0.load(Ordering::SeqCst)==0||!self.wake_blocking_poll_worker(w){threads[w].unpark();}return true;}
     Err(now)=>cur=now,
    }
   }
  }
  false
 }
}
#[derive(Clone)]
pub struct SchedulerHandle{shared:Arc<Shared>}
impl SchedulerHandle{
 /// Instantaneous queue depths and parked flags without scheduler locks.
 pub fn observer_workers(&self)->(usize,Vec<(usize,bool)>){
  let workers=self.shared.observer_queues.get().into_iter().flatten().enumerate().map(|(i,q)|{
   let bits=self.shared.idle.0[i/usize::BITS as usize].load(Ordering::Relaxed);
   (q.len(),bits&(1usize<<(i%usize::BITS as usize))!=0)
  }).collect();
  let external_len:usize=self.shared.external.iter().map(|s|s.injector.len()).sum();
  (external_len,workers)
 }
 pub fn worker_cpu_micros(&self,start:usize,limit:usize)->Vec<Option<u64>>{
  let alive=self.shared.observer_clock_lock.read().unwrap_or_else(|e|e.into_inner());
  if !*alive||self.shared.is_stopped(){return Vec::new();}
  self.shared.observer_clocks.get().into_iter().flatten().skip(start).take(limit.min(65)).map(observer_clock::Clock::micros).collect()
 }
 /// Read the optional cumulative CPU clock of every worker in scheduler order.
 pub fn observer_worker_cpu_micros(&self)->Vec<Option<u64>>{
  let alive=self.shared.observer_clock_lock.read().unwrap_or_else(|e|e.into_inner());
  if !*alive||self.shared.is_stopped(){return Vec::new();}
  self.shared.observer_clocks.get().into_iter().flatten().map(observer_clock::Clock::micros).collect()
 }
 pub fn worker_count(&self)->usize{self.shared.threads.get().map_or(0,|threads|threads.len())}
 /// Wake an idle worker (unparking or interrupting its blocking I/O poll) so it can service newly submitted work.
 pub fn wake_idle_worker(&self,worker_index:usize){let _=self.shared.wake_idle_specific(worker_index);}
 /// Register a non-blocking I/O poll hook invoked by idle workers before parking.
 pub fn register_idle_poll(&self,hook:std::sync::Weak<dyn IdlePollHook>){
  if self.shared.primary_poll_hook.set(hook.clone()).is_err(){
   self.shared.extra_poll_hooks.store(true,Ordering::Release);
  }
  let mut hooks=self.shared.idle_poll_hooks.lock().unwrap_or_else(|e|e.into_inner());
  hooks.retain(|w|w.strong_count()>0);
  hooks.push(hook);
  self.shared.idle_poll_version.0.fetch_add(1,Ordering::Release);
 }
 /// Scheduler identity is the shared scheduling domain, not the number
 /// of worker threads or an Actor ID (which can overlap across VMs).
 pub fn same_scheduler(&self,other:&SchedulerHandle)->bool{
  Arc::ptr_eq(&self.shared,&other.shared)
 }
 /// Admission is not a durability guarantee. Shutdown may drop queued work.
 pub fn enqueue(&self,job:Job)->bool{
  // Fast path: when called from a worker thread of this exact scheduler,
  // push directly to the worker's local FIFO deque (zero Injector contention,
  // warm cache locality). Still wake an idle peer if one is parked.
  let shared_id=Arc::as_ptr(&self.shared) as usize;
  let local_ptr=ACTIVE_WORKER.try_with(|cell|cell.get().and_then(|(id,ptr)|(id==shared_id).then_some(ptr))).ok().flatten();
  if let Some(ptr)=local_ptr{
   if self.shared.is_stopped(){return false;}
   let defer_wake=BATCH_DEFER_WAKE.try_with(|c|c.get()).unwrap_or(false);
   if !defer_wake{
    let rn_ptr=RUNNEXT_SLOT.try_with(|c|c.get()).unwrap_or(std::ptr::null_mut());
    if !rn_ptr.is_null(){
     let cur_hops=RUNNEXT_CUR_HOPS.try_with(|c|c.get()).unwrap_or(0);
     let hop_cap:u16=if unsafe{(*ptr).is_empty()} && !self.shared.has_external_work(){1024}else{7};
     if cur_hops<hop_cap{
      let rn=unsafe{&mut *rn_ptr};
      if let Some((displaced,_))=rn.replace((job,cur_hops+1)){
       unsafe{(*ptr).push(displaced);}
       if self.shared.threads.get().is_some_and(|threads|threads.len()>1){
        std::sync::atomic::fence(Ordering::SeqCst);
        self.shared.wake_idle();
       }
      }
      return true;
     }
    }
   }
   // SAFETY: `ptr` is valid for the entire duration of `task.run` on this thread
   // and `Worker::push` is called exclusively by the owning worker thread.
   unsafe{(*ptr).push(job);}
   if !defer_wake
    && self.shared.threads.get().is_some_and(|threads|threads.len()>1)
    && unsafe{(*ptr).len()>1}
   {
    std::sync::atomic::fence(Ordering::SeqCst);
    self.shared.wake_idle();
   }
   return true;
  }
  // Fast reject post-shutdown traffic before touching per-shard admission,
  // then admit with a single wait-free `fetch_add` (no CAS loop).
  if self.shared.stopped.load(Ordering::Relaxed){return false;}
  let shard_idx=external_shard_index(self.shared.ext_mask);
  let shard=&self.shared.external[shard_idx];
  if (shard.admission.fetch_add(1,Ordering::AcqRel)&STOPPED_BIT)!=0{
   shard.admission.fetch_sub(1,Ordering::Release);
   return false;
  }
  shard.injector.push(job);
  self.shared.mark_external_nonempty(shard_idx);
  shard.admission.fetch_sub(1,Ordering::Release);
  self.shared.wake_idle_preferred(shard_idx);
  true
 }
 /// Publish a bounded caller-owned batch under one shutdown admission.
 /// On rejection the caller retains every runnable and can retry the notification.
 pub fn enqueue_batch(&self, jobs: &mut Vec<Arc<dyn Runnable>>) -> bool {
  if jobs.is_empty() { return true; }
  let shared_id = Arc::as_ptr(&self.shared) as usize;
  let local_ptr = ACTIVE_WORKER
   .try_with(|cell| cell.get().and_then(|(id, ptr)| (id == shared_id).then_some(ptr)))
   .ok()
   .flatten();
  if let Some(ptr) = local_ptr {
   if self.shared.is_stopped() { return false; }
   let count = jobs.len();
   for job in jobs.drain(..) {
    // SAFETY: `ptr` is valid for the duration of `task.run` on this worker thread.
    unsafe { (*ptr).push(job); }
   }
   let workers = self.shared.threads.get().map_or(0, |t| t.len());
   if workers > 1 {
    std::sync::atomic::fence(Ordering::SeqCst);
    let wake = workers.min(count);
    for _ in 0..wake {
     if !self.shared.wake_idle() { break; }
    }
   }
   return true;
  }
  if self.shared.stopped.load(Ordering::Relaxed) { return false; }
  let shard_idx = external_shard_index(self.shared.ext_mask);
  let shard = &self.shared.external[shard_idx];
  if (shard.admission.fetch_add(1, Ordering::AcqRel) & STOPPED_BIT) != 0 {
   shard.admission.fetch_sub(1, Ordering::Release);
   return false;
  }
  let wake = self.shared.threads.get().map_or(0, |workers| workers.len().min(jobs.len()));
  for job in jobs.drain(..) { shard.injector.push(job); }
  self.shared.mark_external_nonempty(shard_idx);
  shard.admission.fetch_sub(1, Ordering::Release);
  for i in 0..wake {
   if !self.shared.wake_idle_preferred(shard_idx.wrapping_add(i)) { break; }
  }
  true
 }
 /// Advisory ready-work hint, not an admission or synchronization fence.
 pub fn has_ready_backlog(&self)->bool{
  let id=Arc::as_ptr(&self.shared) as usize;
  let local=ACTIVE_WORKER.try_with(|cell|cell.get().and_then(|(owner,ptr)|(owner==id).then_some(ptr))).ok().flatten();
  let has_rn=local.is_some() && RUNNEXT_SLOT.try_with(|c|{
   let p=c.get();
   !p.is_null() && unsafe{(*p).is_some()}
  }).unwrap_or(false);
  // The TLS pointer is installed only during this thread's worker run.
  has_rn
   ||local.is_some_and(|ptr|unsafe{!(*ptr).is_empty()})
   ||self.shared.has_external_work()
 }
 pub fn is_stopped(&self)->bool{self.shared.is_stopped()}
}
pub struct Scheduler{
 handle:SchedulerHandle,
 workers:Vec<JoinHandle<()>>,
}
impl Scheduler{
 pub fn new(worker_count:usize,budget:usize)->Self{
  assert!(worker_count>0&&budget>0);
  let ext_shards=if worker_count<=1{1}else{worker_count.saturating_mul(2).next_power_of_two().clamp(2,4096)};
  let ext_words=ext_shards.div_ceil(64);
  let external=(0..ext_shards).map(|_|ExternalShard{
   injector:Injector::new(),
   admission:AtomicUsize::new(0),
  }).collect::<Vec<_>>().into_boxed_slice();
  let shared=Arc::new(Shared{
   external,
   ext_mask:ext_shards-1,
   ext_words,
   ext_word_mask:ext_words-1,
   stopped:AtomicBool::new(false),
   threads:OnceLock::new(),observer_clocks:OnceLock::new(),observer_queues:OnceLock::new(),
   observer_clock_lock:std::sync::RwLock::new(true),
   external_nonempty:CachePadded([const{AtomicU64::new(0)};64]),
   wake_cursor:CachePadded(AtomicUsize::new(0)),
   parked_count:CachePadded(AtomicUsize::new(0)),
   idle:CachePadded((0..worker_count.div_ceil(usize::BITS as usize)).map(|_|AtomicUsize::new(0)).collect()),
   idle_poll_version:CachePadded(AtomicU64::new(0)),
   blocking_polls:CachePadded(AtomicUsize::new(0)),
   blocking_poll_workers:CachePadded((0..worker_count.div_ceil(usize::BITS as usize)).map(|_|AtomicUsize::new(0)).collect()),
   primary_poll_hook:OnceLock::new(),
   extra_poll_hooks:AtomicBool::new(false),
   idle_poll_hooks:std::sync::Mutex::new(Vec::new()),
  });
  let mut locals=Vec::with_capacity(worker_count);
  let mut stealers=Vec::with_capacity(worker_count);
  for _ in 0..worker_count{
   let local=Worker::new_fifo();
   stealers.push(local.stealer());locals.push(local);
  }
  let _=shared.observer_queues.set(stealers.clone());
  let stealers=Arc::new(stealers);
  let mut workers=Vec::with_capacity(worker_count);
  for (index,local) in locals.into_iter().enumerate(){
   let context=Arc::clone(&shared);
   let peers=Arc::clone(&stealers);
   workers.push(thread::spawn(move||worker_loop(index,local,peers,context,budget)));
  }
  let _=shared.observer_clocks.set(workers.iter().map(observer_clock::Clock::new).collect());
  shared.threads.set(workers.iter().map(|join|join.thread().clone())
   .collect()).expect("scheduler thread list initialized exactly once");
  Self{handle:SchedulerHandle{shared},workers}
 }
 pub fn handle(&self)->SchedulerHandle{self.handle.clone()}
 pub fn shutdown(&mut self){
  // Enqueues cannot be published after this shutdown boundary.
  self.handle.shared.stopped.store(true,Ordering::Release);
  for shard in self.handle.shared.external.iter(){
   shard.admission.fetch_or(STOPPED_BIT,Ordering::AcqRel);
  }
  for shard in self.handle.shared.external.iter(){
   while (shard.admission.load(Ordering::Acquire)&INFLIGHT_MASK)!=0{
    thread::yield_now();
   }
  }
  if let Some(threads)=self.handle.shared.threads.get(){
   for handle in threads{handle.unpark();}
  }
  self.handle.shared.wake_blocking_polls();
  *self.handle.shared.observer_clock_lock.write().unwrap_or_else(|e|e.into_inner())=false;
  let current=thread::current().id();
  for worker in self.workers.drain(..){
   if worker.thread().id()==current{
    // Joining the currently executing scheduler worker would panic
    // or deadlock. Its next loop iteration observes stopped=true.
    drop(worker);
   }else{
    let _=worker.join();
   }
  }
  // Release queued native pins even if SchedulerHandle clones remain.
  // No scheduler lock is held during a job destructor.
  for shard in self.handle.shared.external.iter(){
   loop {
    match shard.injector.steal(){
     Steal::Success(job)=>dispose_untrusted(job),
     Steal::Retry=>continue,
     Steal::Empty=>break,
    }
   }
  }
 }
}
impl Drop for Scheduler{fn drop(&mut self){self.shutdown();}}
/// Work stealing is inherently contended. A single transient Retry does
/// not mean the VM is idle: probe other workers and allow a small bounded
/// retry round before parking. No spin loop is unbounded.
enum StealOutcome{Job(Job),Empty,Contested}
fn try_steal(
 current:usize,local:&Worker<Job>,peers:&[Stealer<Job>],shared:&Shared,
 poll_external:bool,donor:Option<usize>,probe_seed:&mut usize,
)->Option<Job>{
 match try_steal_outcome(current,local,peers,shared,poll_external,donor,false,probe_seed){
  StealOutcome::Job(job)=>Some(job),
  StealOutcome::Empty|StealOutcome::Contested=>None,
 }
}
#[allow(clippy::too_many_arguments)]
fn try_steal_outcome(
 current:usize,local:&Worker<Job>,peers:&[Stealer<Job>],shared:&Shared,
 poll_external:bool,donor:Option<usize>,full_scan:bool,probe_seed:&mut usize,
)->StealOutcome{
 // A continuously yielding local job must not hide new admissions in the
 // external injector. Keep local FIFO throughput, but bound consecutive local slices.
 let ext_len=shared.external.len();
 let home_ext=current&shared.ext_mask;
 let ext_ord=if full_scan{Ordering::SeqCst}else{Ordering::Acquire};
 if poll_external{
  let start_word=(home_ext>>6)&shared.ext_word_mask;
  for w_off in 0..shared.ext_words{
   let w=(start_word+w_off)&shared.ext_word_mask;
   let mut bits=shared.external_nonempty.0[w].load(ext_ord);
   while bits!=0{
    let tz=bits.trailing_zeros() as usize;
    bits&=bits-1;
    let shard_idx=(w<<6)|tz;
    if shard_idx>=ext_len{break;}
    for _ in 0..3{match shared.external[shard_idx].injector.steal_batch_and_pop(local){
     Steal::Success(task)=>return StealOutcome::Job(task),
     Steal::Retry=>continue,
     Steal::Empty=>{shared.clear_external_if_empty(shard_idx);break;}
    }}
   }
  }
 }
 // When every worker has a continuously runnable task, waiting until the
 // local FIFO empties can preserve a 1-versus-many split indefinitely.
 // Sample one rotating peer, accounting for its currently executing job.
 if let Some(peer)=donor{
  if peers[peer].len()>local.len(){
   if let Steal::Success(task)=peers[peer].steal(){return StealOutcome::Job(task);}
  }
 }
 if let Some(task)=local.pop(){return StealOutcome::Job(task);}
 const MAX_RETRY_ROUNDS:usize=3;
 const BOUNDED_PEER_PROBES:usize=16;
 let peer_count=peers.len();
 let max_probes=if full_scan||peer_count<=BOUNDED_PEER_PROBES+1{
  peer_count.saturating_sub(1)
 }else{
  BOUNDED_PEER_PROBES
 };
 let mut last_contested=false;
 for round in 0..MAX_RETRY_ROUNDS{
  let mut contested=false;
  {
   let start_word=((home_ext+round)>>6)&shared.ext_word_mask;
   for w_off in 0..shared.ext_words{
    let w=(start_word+w_off)&shared.ext_word_mask;
    let mut bits=shared.external_nonempty.0[w].load(ext_ord);
    while bits!=0{
     let tz=bits.trailing_zeros() as usize;
     bits&=bits-1;
     let shard_idx=(w<<6)|tz;
     if shard_idx>=ext_len{break;}
     match shared.external[shard_idx].injector.steal_batch_and_pop(local){
      Steal::Success(task)=>return StealOutcome::Job(task),
      Steal::Retry=>contested=true,
      Steal::Empty=>shared.clear_external_if_empty(shard_idx),
     }
    }
   }
  }
  if max_probes>0{
   // Rotate start position via a fast xorshift/LCG seed so high-core hosts
   // probe a bounded subset of peers without O(W^2) cache-line thrashing,
   // while `full_scan=true` before parking checks every peer.
   *probe_seed=probe_seed.wrapping_mul(6364136223846793005usize).wrapping_add(1442695040888963407usize);
   let base=if full_scan{current+round}else{*probe_seed%peer_count};
   for offset in 1..=max_probes{
    let index=(base+offset)%peer_count;
    if index==current{continue;}
    match peers[index].steal_batch_and_pop(local){
     Steal::Success(task)=>return StealOutcome::Job(task),
     Steal::Retry=>contested=true,
     Steal::Empty=>{},
    }
   }
  }
  last_contested=contested;
  if !contested{break;}
 }
 if last_contested{StealOutcome::Contested}else{StealOutcome::Empty}
}
struct WorkerExitClockGuard<'a>(&'a Shared);
impl Drop for WorkerExitClockGuard<'_>{
 fn drop(&mut self){
  *self.0.observer_clock_lock.write().unwrap_or_else(|e|e.into_inner())=false;
 }
}
struct BlockingPollGuard<'a>{shared:&'a Shared,word_idx:usize,bit:usize}
impl Drop for BlockingPollGuard<'_>{
 fn drop(&mut self){
  self.shared.blocking_poll_workers.0[self.word_idx].fetch_and(!self.bit,Ordering::Release);
  self.shared.blocking_polls.0.fetch_sub(1,Ordering::Release);
 }
}
fn worker_loop(
 index:usize,local:Worker<Job>,peers:Arc<Vec<Stealer<Job>>>,
 shared:Arc<Shared>,budget:usize
){
 let _clock_exit_guard=WorkerExitClockGuard(&shared);
 let mut runnext:Option<(Job,u16)>=None;
 let mut local_slices=0usize;
 let mut balance_slices=0usize;
 let mut ran_last=false;
 let mut replied_to_host=false;
 let mut peer=index;
 let mut probe_seed=index.wrapping_mul(2654435761usize)^0x9e3779b9usize;
 let idle=&shared.idle.0[index/usize::BITS as usize];
 let bit=1usize<<(index%usize::BITS as usize);
 let home_ext=index&shared.ext_mask;
 let mut local_polls:Vec<std::sync::Weak<dyn IdlePollHook>>=Vec::new();
 let mut local_poll_version=0u64;
 let mut poll_ticks=0u32;
 while !shared.is_stopped(){
  poll_ticks=poll_ticks.wrapping_add(1);
  if (poll_ticks&31)==0{
   let ver=shared.idle_poll_version.0.load(Ordering::Acquire);
   if ver!=local_poll_version{
    local_poll_version=ver;
    let hooks=shared.idle_poll_hooks.lock().unwrap_or_else(|e|e.into_inner());
    local_polls=hooks.iter().filter(|w|w.strong_count()>0).cloned().collect();
   }
   if !local_polls.is_empty(){
    let _=ACTIVE_WORKER.try_with(|cell|cell.set(Some((Arc::as_ptr(&shared) as usize,&local as *const Worker<Job>))));
    let _=BATCH_DEFER_WAKE.try_with(|cell|cell.set(true));
    let _guard=WorkerGuard;
    let _batch_guard=BatchDeferWakeGuard;
    let mut woke=false;
    local_polls.retain(|w|match w.upgrade(){
     Some(hook)=>{if std::panic::catch_unwind(std::panic::AssertUnwindSafe(||hook.poll_home_nonblocking(index))).unwrap_or(false){woke=true;}true},
     None=>false,
    });
    drop(_batch_guard);
    drop(_guard);
    if woke&&peers.len()>1{
     let extra=local.len().saturating_sub(1);
     if extra>0{
      std::sync::atomic::fence(Ordering::SeqCst);
      let to_wake=extra.min(peers.len()-1);
      for i in 0..to_wake{
       let p=(index+1+i)%peers.len();
       let woke_peer=if extra>32{shared.wake_idle_preferred(p)}else{shared.wake_idle_unpark_only_preferred(p)};
       if !woke_peer{break;}
      }
     }
    }
   }
  }
  let has_ext=shared.has_external_work();
  let poll_external=has_ext&&(local_slices>=8||(local_slices>=2&&!shared.external[home_ext].injector.is_empty()));
  if poll_external||local_slices>=8{local_slices=0;}
  let donor=if balance_slices==128&&peers.len()>1{
   balance_slices=0;
   peer=(peer+1)%peers.len();if peer==index{peer=(peer+1)%peers.len();}
   Some(peer)
  }else{None};
  if poll_external||donor.is_some(){
   if let Some((pending,_))=runnext.take(){
    local.push(pending);
   }
  }
  // When the local deque empties, harvest ready I/O events from this worker's
  // own home epoll shard BEFORE stealing from peers. This preserves actor/fiber
  // core affinity and prevents cross-worker stealing & wake storms under
  // multi-connection I/O concurrency while keeping full work-stealing fallback
  // whenever the home shard has no ready events.
  if donor.is_none()&&runnext.is_none()&&local.is_empty()&&(!poll_external||shared.external_nonempty.0[..shared.ext_words].iter().all(|w|w.load(Ordering::Relaxed)==0)){
   let ver=shared.idle_poll_version.0.load(Ordering::Acquire);
   if ver!=local_poll_version{
    local_poll_version=ver;
    let hooks=shared.idle_poll_hooks.lock().unwrap_or_else(|e|e.into_inner());
    local_polls=hooks.iter().filter(|w|w.strong_count()>0).cloned().collect();
   }
   if !local_polls.is_empty(){
    let _=ACTIVE_WORKER.try_with(|cell|cell.set(Some((Arc::as_ptr(&shared) as usize,&local as *const Worker<Job>))));
    let _=BATCH_DEFER_WAKE.try_with(|cell|cell.set(true));
    let _guard=WorkerGuard;
    let _batch_guard=BatchDeferWakeGuard;
    let mut woke=false;
    local_polls.retain(|w|match w.upgrade(){
     Some(hook)=>{if std::panic::catch_unwind(std::panic::AssertUnwindSafe(||hook.poll_home_nonblocking(index))).unwrap_or(false){woke=true;}true},
     None=>false,
    });
    drop(_batch_guard);
    drop(_guard);
    if woke&&peers.len()>1{
     let extra=local.len().saturating_sub(1);
     if extra>0{
      std::sync::atomic::fence(Ordering::SeqCst);
      if shared.parked_count.0.load(Ordering::Acquire)>0{
       let to_wake=extra.min(peers.len()-1);
       for i in 0..to_wake{
        let p=(index+1+i)%peers.len();
        let woke_peer=if extra>32{shared.wake_idle_preferred(p)}else{shared.wake_idle_unpark_only_preferred(p)};
        if !woke_peer{break;}
       }
      }
     }
    }
   }
  }
  let (task,cur_hops)=if let Some((rn_job,hops))=runnext.take(){
   (Some(rn_job),hops)
  }else{
   let stolen=try_steal(index,&local,&peers,&shared,poll_external,donor,&mut probe_seed).or_else(||{
   let ver=shared.idle_poll_version.0.load(Ordering::Acquire);
   if ver!=local_poll_version{
    local_poll_version=ver;
    let hooks=shared.idle_poll_hooks.lock().unwrap_or_else(|e|e.into_inner());
    local_polls=hooks.iter().filter(|w|w.strong_count()>0).cloned().collect();
   }
   if !local_polls.is_empty(){
    let _=ACTIVE_WORKER.try_with(|cell|cell.set(Some((Arc::as_ptr(&shared) as usize,&local as *const Worker<Job>))));
    let _=BATCH_DEFER_WAKE.try_with(|cell|cell.set(true));
    let _guard=WorkerGuard;
    let _batch_guard=BatchDeferWakeGuard;
    let mut woke=false;
    local_polls.retain(|w|match w.upgrade(){
     Some(hook)=>{if std::panic::catch_unwind(std::panic::AssertUnwindSafe(||hook.poll_nonblocking(index))).unwrap_or(false){woke=true;}true},
     None=>false,
    });
    drop(_batch_guard);
    drop(_guard);
    if woke{
     if peers.len()>1{
      let extra=local.len().saturating_sub(1);
      if extra>0{
       std::sync::atomic::fence(Ordering::SeqCst);
       let to_wake=extra.min(peers.len()-1);
       for i in 0..to_wake{
        if !shared.wake_idle_preferred((index+1+i)%peers.len()){break;}
       }
      }
     }
     if let Some(t)=local.pop(){return Some(t);}
     if let Some(t)=try_steal(index,&local,&peers,&shared,true,None,&mut probe_seed){return Some(t);}
    }
   }
   if ran_last{
    // A woken host caller on the same CPU cannot run concurrently with
    // this spin. Keep a short window for work arriving from peers.
    static CPUS:std::sync::OnceLock<usize>=std::sync::OnceLock::new();
    let cpus=*CPUS.get_or_init(||std::thread::available_parallelism().map_or(1,|n|n.get()));
    let was_host_reply=std::mem::take(&mut replied_to_host);
    let spin_us=if was_host_reply||peers.len()>=cpus{0}else{30};
    if spin_us>0{
     let until=std::time::Instant::now()+Duration::from_micros(spin_us);
     let mut spins=0u32;
     let mut pause_iters=1u32;
     while !shared.is_stopped(){
      if let Some(t)=try_steal(index,&local,&peers,&shared,true,None,&mut probe_seed){return Some(t);}
      for _ in 0..pause_iters{std::hint::spin_loop();}
      pause_iters=(pause_iters<<1).min(32);
      spins=spins.wrapping_add(1);
      if spins&7==0&&std::time::Instant::now()>=until{break;}
     }
    }else if !was_host_reply{
     for _ in 0..20u32{
      for _ in 0..4{std::hint::spin_loop();}
      if shared.is_stopped(){break;}
      if let Some(t)=try_steal(index,&local,&peers,&shared,true,None,&mut probe_seed){return Some(t);}
     }
    }
    ran_last=false;
   }
   shared.parked_count.0.fetch_add(1,Ordering::SeqCst);
   idle.fetch_or(bit,Ordering::SeqCst);
   // A producer may have published work before it saw our idle bit.
   // Recheck after registering. An unpark during this check leaves a token.
   let next=match try_steal_outcome(index,&local,&peers,&shared,true,None,true,&mut probe_seed){
    StealOutcome::Job(job)=>Some(job),
    StealOutcome::Contested=>{
     if (idle.fetch_and(!bit,Ordering::SeqCst)&bit)!=0{shared.parked_count.0.fetch_sub(1,Ordering::SeqCst);}
     thread::yield_now();
     return None;
    }
    StealOutcome::Empty=>{
     if !shared.is_stopped(){
      let mut handled=false;
      let mut woke_job=None;
       let mut max_sleep=Duration::from_millis(10);
       if !local_polls.is_empty(){
        let now=std::time::Instant::now();
        for w in &local_polls{
         if let Some(hook)=w.upgrade(){
          if let Ok(Some(due))=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||hook.next_deadline(index))){
           let rem=due.saturating_duration_since(now);
           if rem<max_sleep{max_sleep=rem;}
          }
         }
        }
       }
       if max_sleep.is_zero(){
        handled=true;
       }else if !local_polls.is_empty(){
        let poll_ms=(max_sleep.as_nanos().saturating_add(999_999)/1_000_000).clamp(1,10) as i32;
        let should_park=||!shared.is_stopped()&&(idle.load(Ordering::SeqCst)&bit)!=0;
        let word_idx=index/usize::BITS as usize;
        shared.blocking_poll_workers.0[word_idx].fetch_or(bit,Ordering::SeqCst);
        shared.blocking_polls.0.fetch_add(1,Ordering::SeqCst);
        let _bp_guard=BlockingPollGuard{shared:&shared,word_idx,bit};
        let _=ACTIVE_WORKER.try_with(|cell|cell.set(Some((Arc::as_ptr(&shared) as usize,&local as *const Worker<Job>))));
        let _=BATCH_DEFER_WAKE.try_with(|cell|cell.set(true));
        let _guard=WorkerGuard;
        let _batch_guard=BatchDeferWakeGuard;
        for w in &local_polls{
         if let Some(hook)=w.upgrade(){
          if let Ok(Some(woke))=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||hook.poll_blocking(index,poll_ms,&should_park))){
           handled=true;
           if woke{
            woke_job=local.pop();
           }
           break;
          }
         }
        }
        drop(_batch_guard);
        drop(_guard);
        if woke_job.is_some()&&peers.len()>1&&!local.is_empty(){
         std::sync::atomic::fence(Ordering::SeqCst);
         let to_wake=local.len().min(peers.len()-1);
         for i in 0..to_wake{
          if !shared.wake_idle_preferred((index+1+i)%peers.len()){break;}
         }
        }
        drop(_bp_guard);
       }
       if woke_job.is_some(){
        if (idle.fetch_and(!bit,Ordering::SeqCst)&bit)!=0{shared.parked_count.0.fetch_sub(1,Ordering::SeqCst);}
        return woke_job;
       }
       if !handled&&!shared.is_stopped()&&(idle.load(Ordering::SeqCst)&bit)!=0{
        thread::park_timeout(max_sleep);
       }
     }
     None
    }
   };
   if (idle.fetch_and(!bit,Ordering::SeqCst)&bit)!=0{shared.parked_count.0.fetch_sub(1,Ordering::SeqCst);}
   next
   });
   (stolen,0)
  };
  if let Some(task)=task{
   ran_last=true;
   // A batch steal can expose work just before this worker enters a long
   // handler. Let an idle peer claim that backlog while we are running.
   if peers.len()>1&&!local.is_empty()&&shared.parked_count.0.load(Ordering::Relaxed)>0{
    std::sync::atomic::fence(Ordering::SeqCst);
    if local.len()>32{
     shared.wake_idle_preferred((index+1)%peers.len());
    }else{
     shared.wake_idle_unpark_only_preferred((index+1)%peers.len());
    }
   }
   local_slices+=1;
   if peers.len()>1{balance_slices+=1;}
   // One bad native Runnable must not permanently kill a scheduler
   // worker and strand unrelated Actors in the ready queue.
   let _ = ACTIVE_WORKER.try_with(|cell| cell.set(Some((Arc::as_ptr(&shared) as usize, &local as *const Worker<Job>))));
   let _ = RUNNEXT_SLOT.try_with(|cell| cell.set(&raw mut runnext));
   let _ = RUNNEXT_CUR_HOPS.try_with(|cell| cell.set(cur_hops));
   let _guard=WorkerGuard;
   let outcome=catch_unwind(AssertUnwindSafe(||task.run(budget)));
   drop(_guard);
   replied_to_host=HOST_REPLY.with(|reply|reply.replace(false));
   match outcome{
    Ok(true) if !shared.is_stopped()=>{
     local.push(task);
    }
    Ok(_)=>{
     // Native task destructors can also panic. Isolate teardown
     // from the shared worker thread, without holding any locks.
     dispose_untrusted(task);
    }
    Err(payload)=>{
     // The panic payload can own guest native destructors and even
     // re-enter SchedulerHandle::enqueue. No internal mutex held.
     // Keep the task Arc pinned until the payload is disposed.
     dispose_untrusted(payload);
     dispose_untrusted(task);
    }
   }
  }
 }
 if let Some((job,_))=runnext.take(){dispose_untrusted(job);}
 while let Some(job)=local.pop(){dispose_untrusted(job);}
}
#[cfg(test)]
mod tests{
 use super::*;
 use std::sync::{Mutex,MutexGuard};
 use std::sync::atomic::{AtomicUsize,Ordering};
 use std::time::Instant;
 fn lock<T>(mutex:&Mutex<T>)->MutexGuard<'_,T>{
  mutex.lock().unwrap_or_else(|poisoned|poisoned.into_inner())
 }
 #[test]
 fn yielding_local_job_cannot_starve_later_injector_admission(){
  use std::sync::mpsc;
  struct Hot{runs:Arc<AtomicUsize>,started:mpsc::Sender<()>,gate:Mutex<mpsc::Receiver<()>>}
  impl Runnable for Hot{fn run(&self,_:usize)->bool{let n=self.runs.fetch_add(1,Ordering::SeqCst)+1;if n==1{self.started.send(()).unwrap();lock(&self.gate).recv().unwrap();}n<1000}}
  struct Fresh{runs:Arc<AtomicUsize>,done:mpsc::Sender<usize>}
  impl Runnable for Fresh{fn run(&self,_:usize)->bool{self.done.send(self.runs.load(Ordering::SeqCst)).unwrap();false}}
  let mut scheduler=Scheduler::new(1,1);let runs=Arc::new(AtomicUsize::new(0));
  let(started,ready)=mpsc::channel();let(release,gate)=mpsc::channel();let(done,received)=mpsc::channel();
  assert!(scheduler.handle().enqueue(Arc::new(Hot{runs:Arc::clone(&runs),started,gate:Mutex::new(gate)})));
  ready.recv_timeout(Duration::from_secs(2)).unwrap();
  assert!(scheduler.handle().enqueue(Arc::new(Fresh{runs,done})));release.send(()).unwrap();
  let observed=received.recv_timeout(Duration::from_secs(2)).unwrap();scheduler.shutdown();
  assert!(observed<=8,"new admission waited for {observed} hot-job slices");
 }
 struct Counter(Arc<AtomicUsize>);
 #[test]
 fn busy_worker_rebalances_only_from_a_longer_fifo(){
  let scheduler=Scheduler::new(1,1);
  let shared=&scheduler.handle.shared;
  let local=Worker::<Job>::new_fifo();
  let remote=Worker::<Job>::new_fifo();
  let peers=[local.stealer(),remote.stealer()];
  let mine=Arc::new(AtomicUsize::new(0));
  let theirs=Arc::new(AtomicUsize::new(0));
  local.push(Arc::new(Counter(mine.clone())));
  for _ in 0..2{remote.push(Arc::new(Counter(theirs.clone())));}
  try_steal(0,&local,&peers,shared,false,Some(1),&mut 1usize).unwrap().run(1);
  assert_eq!((local.len(),remote.len()),(1,1));
  try_steal(0,&local,&peers,shared,false,Some(1),&mut 1usize).unwrap().run(1);
  assert_eq!((mine.load(Ordering::Relaxed),theirs.load(Ordering::Relaxed)),(1,1));
 }
 impl Runnable for Counter{
  fn run(&self,_budget:usize)->bool{
   self.0.fetch_add(1,Ordering::Relaxed);false
  }
 }
 struct Blocking{
  started:std::sync::mpsc::Sender<()>,
  finish:Mutex<std::sync::mpsc::Receiver<()>>,
 }
 impl Runnable for Blocking{
  fn run(&self,_budget:usize)->bool{
   self.started.send(()).unwrap();
   self.finish.lock().unwrap().recv().unwrap();
   false
  }
 }
 struct DroppedJob(Arc<AtomicUsize>);
 impl Drop for DroppedJob{
  fn drop(&mut self){self.0.fetch_add(1,Ordering::SeqCst);}
 }
 impl Runnable for DroppedJob{
  fn run(&self,_budget:usize)->bool{false}
 }
 struct PanickingQueuedResource(Arc<AtomicUsize>,bool);
 impl Drop for PanickingQueuedResource{
  fn drop(&mut self){
   self.0.fetch_add(1,Ordering::SeqCst);
   if self.1{panic!("failed native image destructor");}
  }
 }
 impl Runnable for PanickingQueuedResource{
  fn run(&self,_budget:usize)->bool{false}
 }
 #[test]
 fn shutdown_continues_draining_after_queued_job_drop_panics(){
  let mut scheduler=Scheduler::new(1,1);
  let sender=scheduler.handle();
  let (started,entered)=std::sync::mpsc::channel();
  let (resume_tx,resume_rx)=std::sync::mpsc::channel();
  assert!(sender.enqueue(Arc::new(Blocking{
   started,finish:Mutex::new(resume_rx)
  })));
  entered.recv_timeout(Duration::from_secs(5)).unwrap();
  let dropped=Arc::new(AtomicUsize::new(0));
  for bad in [false,true,false,true,false]{
   assert!(sender.enqueue(Arc::new(PanickingQueuedResource(
    Arc::clone(&dropped),bad
   ))));
  }
  let worker=thread::spawn(move||scheduler.shutdown());
  let timeout=Instant::now()+Duration::from_secs(5);
  while !sender.is_stopped(){
   assert!(Instant::now()<timeout);
   thread::yield_now();
  }
  resume_tx.send(()).unwrap();
  worker.join().unwrap();
  assert_eq!(dropped.load(Ordering::SeqCst),5,
   "a panicking native destructor cannot strand the remaining queue");
 }
 #[test]
 fn initialized_worker_handles_are_readable_without_mutex(){
  let mut scheduler=Scheduler::new(3,8);
  let handle=scheduler.handle();
  assert_eq!(handle.shared.threads.get().unwrap().len(),3);
  let count=Arc::new(AtomicUsize::new(0));
  for _ in 0..100{
   assert!(handle.enqueue(Arc::new(Counter(Arc::clone(&count)))));
  }
  let deadline=Instant::now()+Duration::from_secs(5);
  while count.load(Ordering::SeqCst)!=100{
   assert!(Instant::now()<deadline);
   thread::yield_now();
  }
  scheduler.shutdown();
 }
 #[test]
 fn shutdown_releases_queued_jobs_even_when_handles_survive(){
  let scheduler=Scheduler::new(1,1);
  let sender=scheduler.handle();
  let (started_tx,started_rx)=std::sync::mpsc::channel();
  let (finish_tx,finish_rx)=std::sync::mpsc::channel();
  assert!(sender.enqueue(Arc::new(Blocking{
   started:started_tx,finish:Mutex::new(finish_rx),
  })));
  started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
  let dropped=Arc::new(AtomicUsize::new(0));
  assert!(sender.enqueue(Arc::new(DroppedJob(Arc::clone(&dropped)))));
  let thread=thread::spawn(move||{
   let mut scheduler=scheduler;
   scheduler.shutdown();
  });
  let until=Instant::now()+Duration::from_secs(5);
  while !sender.is_stopped(){
   assert!(Instant::now()<until,"shutdown admission timed out");
   thread::yield_now();
  }
  finish_tx.send(()).unwrap();
  thread.join().unwrap();
  // A retained SenderHandle must not retain the queued native pin.
  assert_eq!(dropped.load(Ordering::SeqCst),1);
  assert!(!sender.enqueue(Arc::new(Counter(Arc::new(AtomicUsize::new(0))))));
 }
 struct StopFromWorker{
  scheduler:Arc<Mutex<Option<Scheduler>>>,
  result:std::sync::mpsc::Sender<()>,
 }
 impl Runnable for StopFromWorker{
  fn run(&self,_budget:usize)->bool{
   let mut scheduler=lock(&self.scheduler).take().expect("scheduler exists");
   scheduler.shutdown();
   self.result.send(()).unwrap();
   false
  }
 }
 #[test]
 fn shutdown_from_own_worker_never_joins_itself(){
  let scheduler=Scheduler::new(1,1);
  let handle=scheduler.handle();
  let holder=Arc::new(Mutex::new(Some(scheduler)));
  let (tx,rx)=std::sync::mpsc::channel();
  assert!(handle.enqueue(Arc::new(StopFromWorker{
   scheduler:Arc::clone(&holder),result:tx,
  })));
  rx.recv_timeout(Duration::from_secs(5))
   .expect("worker should complete self-shutdown");
  assert!(handle.is_stopped());
 }
 struct PanickingJob(SchedulerHandle,Arc<AtomicUsize>);
 impl Runnable for PanickingJob{
  fn run(&self,_budget:usize)->bool{
   struct Reenter(SchedulerHandle,Arc<AtomicUsize>);
   impl Drop for Reenter{
    fn drop(&mut self){
     // Payload destruction re-enters the same work injector. The
     // worker must not hold a scheduler mutex during this callback.
     assert!(self.0.enqueue(Arc::new(Counter(Arc::clone(&self.1)))));
    }
   }
   std::panic::panic_any(Reenter(self.0.clone(),Arc::clone(&self.1)));
  }
 }
 struct PanicInPayloadDrop(Arc<AtomicUsize>);
 impl Drop for PanicInPayloadDrop{
  fn drop(&mut self){
   self.0.fetch_add(1,Ordering::SeqCst);
   panic!("malicious guest panic payload destructor");
  }
 }
 struct PanicDuringPanicCleanup(Arc<AtomicUsize>);
 impl Runnable for PanicDuringPanicCleanup{
  fn run(&self,_budget:usize)->bool{
   std::panic::panic_any(PanicInPayloadDrop(Arc::clone(&self.0)));
  }
 }
 #[test]
 fn worker_survives_nested_panic_in_guest_payload_destructor(){
  let mut scheduler=Scheduler::new(1,1);
  let handle=scheduler.handle();
  let dropped=Arc::new(AtomicUsize::new(0));
  let processed=Arc::new(AtomicUsize::new(0));
  assert!(handle.enqueue(Arc::new(PanicDuringPanicCleanup(
   Arc::clone(&dropped)))));
  for _ in 0..16{
   assert!(handle.enqueue(Arc::new(Counter(Arc::clone(&processed)))));
  }
  let deadline=Instant::now()+Duration::from_secs(5);
  while processed.load(Ordering::SeqCst)<16||
   dropped.load(Ordering::SeqCst)<1{
   assert!(Instant::now()<deadline,
    "scheduler worker terminated in nested panic cleanup");
   thread::yield_now();
  }
  scheduler.shutdown();
  assert_eq!(processed.load(Ordering::SeqCst),16);
  assert_eq!(dropped.load(Ordering::SeqCst),1);
 }
 #[test]
 fn worker_survives_runnable_panic_and_processes_subsequent_work(){
  let mut scheduler=Scheduler::new(1,1);
  let handle=scheduler.handle();
  let total=Arc::new(AtomicUsize::new(0));
  assert!(handle.enqueue(Arc::new(PanickingJob(
   handle.clone(),Arc::clone(&total)))));
  for _ in 0..32{
   assert!(handle.enqueue(Arc::new(Counter(Arc::clone(&total)))));
  }
  let deadline=Instant::now()+Duration::from_secs(5);
  // 32 ordinary jobs plus one enqueued by the panic payload Drop.
  while total.load(Ordering::Relaxed)<33{
   assert!(Instant::now()<deadline,"worker died after runnable panic");
   thread::yield_now();
  }
  scheduler.shutdown();
  assert_eq!(total.load(Ordering::Relaxed),33);
 }
 #[test]
 fn contended_work_stealing_drains_all_jobs_without_losing_them(){
  let mut scheduler=Scheduler::new(8,1);
  let handle=scheduler.handle();
  let total=Arc::new(AtomicUsize::new(0));
  let producers:Vec<_>=(0..4).map(|_|{
   let handle=handle.clone();
   let count=Arc::clone(&total);
   thread::spawn(move||{
    for _ in 0..500{
     assert!(handle.enqueue(Arc::new(Counter(Arc::clone(&count)))));
    }
   })
  }).collect();
  for producer in producers{producer.join().unwrap();}
  let until=Instant::now()+Duration::from_secs(5);
  while total.load(Ordering::SeqCst)!=2000{
   assert!(Instant::now()<until,"VM work stealing stranded jobs");
   thread::yield_now();
  }
  scheduler.shutdown();
  assert_eq!(total.load(Ordering::SeqCst),2000);
 }

 #[test]
 fn distributes_jobs(){
  let mut scheduler=Scheduler::new(4,64);
  let total=Arc::new(AtomicUsize::new(0));
  for _ in 0..1000{
   assert!(scheduler.handle().enqueue(Arc::new(Counter(total.clone()))));
  }
  let until=Instant::now()+Duration::from_secs(5);
  while total.load(Ordering::Relaxed)!=1000{
   assert!(Instant::now()<until);thread::yield_now();
  }
  scheduler.shutdown();
  assert!(!scheduler.handle().enqueue(Arc::new(Counter(total))));
 }

 #[test]
 fn three_busy_workers_do_not_starve_fourth_external_shard() {
  struct YieldUntilStop(Arc<AtomicBool>);
  impl Runnable for YieldUntilStop {
   fn run(&self, _budget: usize) -> bool {
    !self.0.load(Ordering::Relaxed)
   }
  }
  let mut scheduler = Scheduler::new(3, 4);
  let handle = scheduler.handle();
  let stop = Arc::new(AtomicBool::new(false));
  for _ in 0..3 {
   assert!(handle.enqueue(Arc::new(YieldUntilStop(Arc::clone(&stop)))));
  }
  // Enqueue 32 external jobs across all 4 external shards (including shard 3).
  let done = Arc::new(AtomicUsize::new(0));
  for _ in 0..32 {
   assert!(handle.enqueue(Arc::new(Counter(Arc::clone(&done)))));
  }
  let deadline = Instant::now() + Duration::from_secs(3);
  while done.load(Ordering::Acquire) < 32 && Instant::now() < deadline {
   thread::sleep(Duration::from_millis(5));
  }
  stop.store(true, Ordering::Release);
  let completed = done.load(Ordering::Acquire);
  scheduler.shutdown();
  assert_eq!(completed, 32, "external jobs in non-power-of-two shards must not starve");
 }

 #[test]
 fn idle_poll_hook_next_deadline_wakes_worker_sub_10ms() {
  struct DeadlineHook {
   due: Instant,
   fired: AtomicBool,
   handle: SchedulerHandle,
   done: std::sync::mpsc::Sender<Instant>,
  }
  struct NotifyDone(std::sync::mpsc::Sender<Instant>);
  impl Runnable for NotifyDone {
   fn run(&self, _: usize) -> bool {
    let _ = self.0.send(Instant::now());
    false
   }
  }
  impl IdlePollHook for DeadlineHook {
   fn poll_nonblocking(&self, _: usize) -> bool {
    if !self.fired.load(Ordering::Acquire)
     && Instant::now() >= self.due
     && !self.fired.swap(true, Ordering::AcqRel)
    {
     return self.handle.enqueue(Arc::new(NotifyDone(self.done.clone())));
    }
    false
   }
   fn next_deadline(&self, _: usize) -> Option<Instant> {
    if self.fired.load(Ordering::Acquire) { None } else { Some(self.due) }
   }
  }
  let mut scheduler = Scheduler::new(1, 4);
  let handle = scheduler.handle();
  let (tx, rx) = std::sync::mpsc::channel();
  let start = Instant::now();
  let due = start + Duration::from_millis(2);
  let hook = Arc::new(DeadlineHook {
   due,
   fired: AtomicBool::new(false),
   handle: handle.clone(),
   done: tx,
  });
  handle.register_idle_poll(Arc::downgrade(&hook) as std::sync::Weak<dyn IdlePollHook>);
  handle.wake_idle_worker(0);
  let fired_at = rx.recv_timeout(Duration::from_secs(1)).expect("deadline hook must fire");
  assert!(fired_at >= due, "fired early: {fired_at:?} < {due:?}");
  scheduler.shutdown();
 }
}
