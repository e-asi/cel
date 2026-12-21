//! Optional aggregate timings. Default builds contain only inlined no-op spans.
#[derive(Clone,Copy)]
pub enum Stage{ActorStart,ProgramVerify,PlanVerify,MachineBuild,MachineVerify,Run,Commit}
pub struct Sample{pub name:&'static str,pub count:u64,pub nanoseconds:u64}
const NAMES:[&str;7]=["actor_start_inclusive","program_verify","plan_verify","machine_build_inclusive","machine_verify","vm_run","actor_commit"];
#[cfg(feature="actor-profile")]
mod enabled{
 use super::*;use std::sync::atomic::{AtomicU64,Ordering};use std::time::Instant;
 struct Metric{count:AtomicU64,nanos:AtomicU64}
 static METRICS:[Metric;7]=[const{Metric{count:AtomicU64::new(0),nanos:AtomicU64::new(0)}};7];
 pub struct Span{stage:usize,start:Instant}
 impl Span{pub fn new(stage:Stage)->Self{Self{stage:stage as usize,start:Instant::now()}}}
 impl Drop for Span{fn drop(&mut self){let m=&METRICS[self.stage];m.nanos.fetch_add(self.start.elapsed().as_nanos()as u64,Ordering::Relaxed);m.count.fetch_add(1,Ordering::Relaxed);}}
 pub fn reset(){for m in &METRICS{m.count.store(0,Ordering::Relaxed);m.nanos.store(0,Ordering::Relaxed);}}
 pub fn snapshot()->Vec<Sample>{METRICS.iter().enumerate().map(|(i,m)|Sample{name:NAMES[i],count:m.count.load(Ordering::Relaxed),nanoseconds:m.nanos.load(Ordering::Relaxed)}).collect()}
}
#[cfg(feature="actor-profile")]pub use enabled::{Span,reset,snapshot};
#[cfg(not(feature="actor-profile"))]
pub struct Span;
#[cfg(not(feature="actor-profile"))]
impl Span{#[inline(always)]pub fn new(_:Stage)->Self{Self}}
#[cfg(not(feature="actor-profile"))]pub fn reset(){}
#[cfg(not(feature="actor-profile"))]pub fn snapshot()->Vec<Sample>{let _=NAMES;vec![]}

#[cfg(feature = "actor-profile")]
pub mod request {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    static ENABLED: AtomicBool = AtomicBool::new(false);
    #[cfg(windows)]
    static SCHEDULER_ENABLED: AtomicBool = AtomicBool::new(false);
    thread_local! {
        static TABLE: Cell<Option<TableTime>> = const { Cell::new(None) };
    }

    #[derive(Clone, Debug)]
    pub struct Timing {
        pub enqueued: Instant,
        pub dequeued: Option<Instant>,
        pub handler_done: Option<Instant>,
        pub reply_ready: Option<Instant>,
        pub table: TableTime,
        pub caller: std::thread::ThreadId,
        pub dequeued_on_caller: bool,
        #[cfg(windows)]
        pub send: Option<std::sync::Arc<SendTiming>>,
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub struct TableTime {
        pub calls: usize,
        pub registry: Duration,
        pub operation: Duration,
    }

    /// Enable per-request timestamps for reported host calls.
    pub fn enable() {
        ENABLED.store(true, Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn is_enabled() -> bool {
        ENABLED.load(Ordering::Relaxed)
    }

    #[cfg(windows)]
    pub fn enable_scheduler() {
        enable();
        SCHEDULER_ENABLED.store(true, Ordering::Relaxed);
    }

    #[cfg(windows)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryPerformanceCounter(value: *mut i64) -> i32;
        fn QueryPerformanceFrequency(value: *mut i64) -> i32;
        fn GetCurrentThreadId() -> u32;
    }

    #[cfg(windows)]
    pub fn qpc() -> i64 {
        let mut value = 0;
        assert_ne!(unsafe { QueryPerformanceCounter(&mut value) }, 0);
        value
    }

    #[cfg(windows)]
    pub fn qpc_frequency() -> i64 {
        let mut value = 0;
        assert_ne!(unsafe { QueryPerformanceFrequency(&mut value) }, 0);
        value
    }

    #[cfg(windows)]
    pub fn os_thread() -> u32 {
        unsafe { GetCurrentThreadId() }
    }

    #[cfg(windows)]
    #[derive(Debug, Default)]
    pub struct SendTiming {
        thread: std::sync::atomic::AtomicU32,
        start: std::sync::atomic::AtomicI64,
        end: std::sync::atomic::AtomicI64,
    }

    #[cfg(windows)]
    impl SendTiming {
        pub(crate) fn start(&self) {
            self.thread.store(os_thread(), Ordering::Relaxed);
            self.start.store(qpc(), Ordering::Relaxed);
        }

        pub(crate) fn end(&self) {
            self.end.store(qpc(), Ordering::Release);
        }

        pub fn stamps(&self) -> (u32, i64, i64) {
            let end = self.end.load(Ordering::Acquire);
            (self.thread.load(Ordering::Relaxed), self.start.load(Ordering::Relaxed), end)
        }
    }

    pub(crate) fn enqueued() -> Option<Box<Timing>> {
        ENABLED.load(Ordering::Relaxed).then(|| Box::new(Timing {
            enqueued: Instant::now(),
            dequeued: None,
            handler_done: None,
            reply_ready: None,
            table: TableTime::default(),
            caller: std::thread::current().id(),
            dequeued_on_caller: false,
            #[cfg(windows)]
            send: SCHEDULER_ENABLED.load(Ordering::Relaxed).then(Default::default),
        }))
    }

    pub(crate) fn poll<T>(timing: Option<&mut Timing>, run: impl FnOnce() -> T) -> T {
        let Some(timing) = timing else { return run(); };
        struct Restore(Option<TableTime>);
        impl Drop for Restore {
            fn drop(&mut self) { TABLE.set(self.0); }
        }
        let _restore = Restore(TABLE.replace(Some(TableTime::default())));
        let result = run();
        let current = TABLE.get().expect("table timing scope");
        timing.table.calls += current.calls;
        timing.table.registry += current.registry;
        timing.table.operation += current.operation;
        result
    }

    pub(crate) fn table<T>(operation: bool, run: impl FnOnce() -> T) -> T {
        if TABLE.get().is_none() { return run(); }
        let start = Instant::now();
        let value = run();
        let elapsed = start.elapsed();
        let mut timing = TABLE.get().expect("table timing scope");
        if operation {
            timing.operation += elapsed;
        } else {
            timing.calls += 1;
            timing.registry += elapsed;
        }
        TABLE.set(Some(timing));
        value
    }
}
