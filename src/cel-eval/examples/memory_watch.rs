//! Diagnostic host for the SAME .cer service, with requested-live Rust bytes.
//! Host allocation policy stays unchanged. native-memory-audit additionally
//! joins native C and instrumented DLL Rust allocations in a shared ledger.
#![deny(unsafe_op_in_unsafe_fn)]
use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::AtomicBool;
#[cfg(windows)]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicU64, Ordering};
use cel_allocator::{RuntimeAllocator, SMALL_LIMIT};
#[cfg(all(windows,target_pointer_width="64"))]
#[path="memory_watch/windows_heap.rs"]
mod windows_heap;

struct Counters {
    bytes: AtomicU64,
    small: AtomicU64,
    large: AtomicU64,
    blocks: AtomicU64,
    allocated: AtomicU64,
    released: AtomicU64,
}
impl Counters {
    const fn new() -> Self {
        Self {
            bytes: AtomicU64::new(0),
            small: AtomicU64::new(0),
            large: AtomicU64::new(0),
            blocks: AtomicU64::new(0),
            allocated: AtomicU64::new(0),
            released: AtomicU64::new(0),
        }
    }
    fn category(&self, size: usize) -> &AtomicU64 {
        if size <= SMALL_LIMIT {
            &self.small
        } else {
            &self.large
        }
    }
    fn add(&self, layout: Layout) {
        let size = layout.size() as u64;
        self.bytes.fetch_add(size, Ordering::Relaxed);
        self.category(layout.size())
            .fetch_add(size, Ordering::Relaxed);
        self.blocks.fetch_add(1, Ordering::Relaxed);
        self.allocated.fetch_add(size, Ordering::Relaxed);
    }
    fn remove(&self, layout: Layout) {
        let size = layout.size() as u64;
        self.bytes.fetch_sub(size, Ordering::Relaxed);
        self.category(layout.size())
            .fetch_sub(size, Ordering::Relaxed);
        self.blocks.fetch_sub(1, Ordering::Relaxed);
        self.released.fetch_add(size, Ordering::Relaxed);
    }
    fn snapshot(&self) -> [u64; 6] {
        [
            &self.bytes,
            &self.small,
            &self.large,
            &self.blocks,
            &self.allocated,
            &self.released,
        ]
        .map(|value| value.load(Ordering::Relaxed))
    }
}
struct Counted {
    counts: &'static Counters,
}
static COLLECT_REQUESTED: AtomicBool = AtomicBool::new(false);
static COLLECTIONS: AtomicU64 = AtomicU64::new(0);
static WINDOWS_COLLECTIONS: AtomicU64 = AtomicU64::new(0);
#[cfg(windows)]
static MAIN_THREAD: AtomicU32 = AtomicU32::new(0);
#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn HeapSetInformation(
        heap: *mut std::ffi::c_void,
        class: i32,
        information: *mut std::ffi::c_void,
        length: usize,
    ) -> i32;
}
#[cfg(windows)]
fn optimize_windows_heap() -> bool {
    // https://learn.microsoft.com/en-us/windows/win32/api/heapapi/nf-heapapi-heapsetinformation
    #[repr(C)]
    struct Info {
        version: u32,
        flags: u32,
    }
    let mut info = Info {
        version: 1,
        flags: 0,
    };
    unsafe {
        HeapSetInformation(
            std::ptr::null_mut(),
            3,
            (&mut info as *mut Info).cast(),
            std::mem::size_of::<Info>(),
        ) != 0
    }
}
fn request_reclaim(marker: &str) {
    match marker.trim() {
        "mimalloc" => COLLECT_REQUESTED.store(true, Ordering::Release),
        #[cfg(windows)]
        "windows" => {
            let ok = optimize_windows_heap();
            if ok {
                WINDOWS_COLLECTIONS.fetch_add(1, Ordering::Relaxed);
            }
            eprintln!(
                "{{\"event\":\"allocation_reclaim\",\"method\":\"windows-lfh\",\"ok\":{ok}}}"
            );
        }
        _ => {}
    }
}
#[cfg(windows)]
extern "C" {
    fn mi_collect(force: bool);
}
fn collect_if_requested() {
    // Diagnostic-only: collect on the allocator-owning compiler thread.
    // The hook cannot format or allocate. It never affects the product host.
    #[cfg(windows)]
    if COLLECT_REQUESTED.load(Ordering::Relaxed)
        && unsafe { GetCurrentThreadId() } == MAIN_THREAD.load(Ordering::Relaxed)
        && COLLECT_REQUESTED.swap(false, Ordering::AcqRel)
    {
        unsafe {
            mi_collect(true);
        }
        COLLECTIONS.fetch_add(1, Ordering::Relaxed);
    }
}
// SAFETY: use the existing allocator and exact caller Layout for every operation.
// Successful realloc transfers one owned allocation; failure retains the old one.
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        collect_if_requested();
        let pointer = unsafe { RuntimeAllocator.alloc(layout) };
        if !pointer.is_null() {
            self.counts.add(layout);
        }
        pointer
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        collect_if_requested();
        let pointer = unsafe { RuntimeAllocator.alloc_zeroed(layout) };
        if !pointer.is_null() {
            self.counts.add(layout);
        }
        pointer
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        self.counts.remove(layout);
        unsafe { RuntimeAllocator.dealloc(pointer, layout) };
    }
    unsafe fn realloc(&self, pointer: *mut u8, old: Layout, size: usize) -> *mut u8 {
        collect_if_requested();
        let next = unsafe { RuntimeAllocator.realloc(pointer, old, size) };
        if !next.is_null() {
            self.counts.remove(old);
            self.counts
                .add(Layout::from_size_align(size, old.align()).unwrap());
        }
        next
    }
}
static COUNTERS: Counters = Counters::new();
#[global_allocator]
static ALLOCATOR: Counted = Counted { counts: &COUNTERS };

fn main() {
    #[cfg(windows)]
    MAIN_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    let args: Vec<String> = std::env::args().skip(1).collect();
    let marker = std::env::var_os("CEL_MEMORY_RECLAIM_FILE").map(std::path::PathBuf::from);
    let inspect_heap=std::env::var_os("CEL_MEMORY_WINDOWS_HEAP").is_some();
    std::thread::Builder::new()
        .name("memory-observer".into())
        .spawn(move || {
            let mut previous=String::new();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(5));
                if let Some(path)=&marker {
                    if let Ok(value)=std::fs::read_to_string(path) {
                        if value!=previous { previous=value;request_reclaim(&previous); }
                    }
                }
                // Relaxed counters are approximate; compare idle windows.
                let [live,small,large,blocks,allocated,released]=COUNTERS.snapshot();
                let collections=COLLECTIONS.load(Ordering::Relaxed);
                let windows=WINDOWS_COLLECTIONS.load(Ordering::Relaxed);
                let native="null";
                #[cfg(all(windows,target_pointer_width="64"))]
                let heap=if inspect_heap{windows_heap::snapshot_json()}else{"null".into()};
                #[cfg(not(all(windows,target_pointer_width="64")))]
                let heap={let _=inspect_heap;"null"};
                eprintln!("{{\"event\":\"allocation_status\",\"coverage\":\"host-rust-layouts\",\"liveBytes\":{live},\"smallBytes\":{small},\"largeBytes\":{large},\"blocks\":{blocks},\"allocatedLayoutBytes\":{allocated},\"releasedLayoutBytes\":{released},\"forcedCollections\":{collections},\"windowsCollections\":{windows},\"native\":{native},\"windowsHeap\":{heap}}}");
            }
        }).expect("start memory observer");
    let code=cel_eval::cli::run(&args);
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    static OWN: Counters = Counters::new();
    #[test]
    fn ledger_preserves_data_and_balances_reallocation_between_backends() {
        let allocator = Counted { counts: &OWN };
        unsafe {
            let mut layout = Layout::from_size_align(128, 64).unwrap();
            let mut pointer = allocator.alloc_zeroed(layout);
            assert!(!pointer.is_null());
            assert!(std::slice::from_raw_parts(pointer, 128)
                .iter()
                .all(|byte| *byte == 0));
            pointer.write_bytes(0x3d, 128);
            assert_eq!(&OWN.snapshot()[..4], &[128, 128, 0, 1]);
            for size in [4096, 256, 512, 2048] {
                let next = allocator.realloc(pointer, layout, size);
                assert!(!next.is_null());
                assert_eq!(next as usize % 64, 0);
                assert!(std::slice::from_raw_parts(next, layout.size().min(size))
                    .iter()
                    .all(|byte| *byte == 0x3d));
                pointer = next;
                layout = Layout::from_size_align(size, 64).unwrap();
                pointer.write_bytes(0x3d, size);
                let sample = OWN.snapshot();
                assert_eq!(sample[0], size as u64);
                assert_eq!(sample[1] + sample[2], size as u64);
                assert_eq!(sample[3], 1);
            }
            allocator.dealloc(pointer, layout);
            let sample = OWN.snapshot();
            assert_eq!(&sample[..4], &[0, 0, 0, 0]);
            assert_eq!(sample[4], sample[5]);
        }
    }
}
