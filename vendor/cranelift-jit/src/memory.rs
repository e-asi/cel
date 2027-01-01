use cranelift_module::{ModuleError, ModuleResult};

#[cfg(all(not(target_os = "windows"), feature = "selinux-fix"))]
use memmap2::MmapMut;

#[cfg(not(any(feature = "selinux-fix", windows)))]
use std::alloc;
use std::ffi::c_void;
use std::io;
use std::mem;
use std::ptr;
#[cfg(any(unix, target_os = "windows"))]
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use wasmtime_jit_icache_coherence as icache_coherence;

#[cfg(unix)]
pub(crate) struct UnixArena {
    base: *mut u8,
    capacity: usize,
    offset: AtomicUsize,
}

#[cfg(unix)]
unsafe impl Send for UnixArena {}
#[cfg(unix)]
unsafe impl Sync for UnixArena {}

#[cfg(unix)]
impl UnixArena {
    // 64 MiB contiguous virtual reservation (PROT_NONE + MAP_NORESERVE: zero physical RSS
    // until individual pages are committed). Keeps all code, PLT/GOT, and readonly tables
    // of a large multi-module JITModule within 64 MiB (<< ±128 MiB AArch64 `bl` and << ±2 GiB
    // x86_64 PC-relative range), avoiding glibc 128 KiB M_MMAP_THRESHOLD brk-vs-mmap splits.
    const RESERVE_BYTES: usize = 64 * 1024 * 1024;

    pub(crate) fn new() -> Option<Self> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const MMAP_FLAGS: libc::c_int =
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        const MMAP_FLAGS: libc::c_int = libc::MAP_PRIVATE | libc::MAP_ANON;

        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                Self::RESERVE_BYTES,
                libc::PROT_NONE,
                MMAP_FLAGS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED || ptr.is_null() {
            None
        } else {
            Some(Self {
                base: ptr.cast::<u8>(),
                capacity: Self::RESERVE_BYTES,
                offset: AtomicUsize::new(0),
            })
        }
    }

    fn alloc_committed(&self, size: usize) -> Option<(*mut u8, usize)> {
        let alloc_size = region::page::ceil(size.max(1) as *const ()) as usize;
        let mut cur = self.offset.load(Ordering::Relaxed);
        loop {
            let next = cur.checked_add(alloc_size)?;
            if next > self.capacity {
                return None;
            }
            match self.offset.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    let ptr = unsafe { self.base.add(cur) };
                    let rc = unsafe {
                        libc::mprotect(
                            ptr.cast::<c_void>(),
                            alloc_size,
                            libc::PROT_READ | libc::PROT_WRITE,
                        )
                    };
                    if rc != 0 {
                        return None;
                    }
                    return Some((ptr, alloc_size));
                }
                Err(actual) => cur = actual,
            }
        }
    }
}

#[cfg(unix)]
impl Drop for UnixArena {
    fn drop(&mut self) {
        if !self.base.is_null() {
            let rc = unsafe { libc::munmap(self.base.cast::<c_void>(), self.capacity) };
            debug_assert_eq!(rc, 0);
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) struct WindowsArena {
    base: *mut u8,
    capacity: usize,
    offset: AtomicUsize,
}

#[cfg(target_os = "windows")]
unsafe impl Send for WindowsArena {}
#[cfg(target_os = "windows")]
unsafe impl Sync for WindowsArena {}

#[cfg(target_os = "windows")]
impl WindowsArena {
    // 4 MiB virtual reservation (zero physical RAM until committed per page).
    // Guarantees code, readonly, and writable segments of a JITModule stay within 4 MiB
    // of each other (< 0.2% of x86_64's ±2 GiB 32-bit PC-relative range).
    const RESERVE_BYTES: usize = 4 * 1024 * 1024;

    pub(crate) fn new() -> Option<Self> {
        use windows_sys::Win32::System::Memory::{VirtualAlloc, MEM_RESERVE, PAGE_NOACCESS};
        let ptr = unsafe {
            VirtualAlloc(
                ptr::null_mut(),
                Self::RESERVE_BYTES,
                MEM_RESERVE,
                PAGE_NOACCESS,
            )
        };
        if ptr.is_null() {
            None
        } else {
            Some(Self {
                base: ptr as *mut u8,
                capacity: Self::RESERVE_BYTES,
                offset: AtomicUsize::new(0),
            })
        }
    }

    fn alloc_committed(&self, size: usize) -> Option<(*mut u8, usize)> {
        use windows_sys::Win32::System::Memory::{VirtualAlloc, MEM_COMMIT, PAGE_READWRITE};
        let alloc_size = region::page::ceil(size.max(1) as *const ()) as usize;
        let mut cur = self.offset.load(Ordering::Relaxed);
        loop {
            let next = cur.checked_add(alloc_size)?;
            if next > self.capacity {
                return None;
            }
            match self.offset.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    let ptr = unsafe { self.base.add(cur) };
                    let committed = unsafe {
                        VirtualAlloc(ptr.cast(), alloc_size, MEM_COMMIT, PAGE_READWRITE)
                    };
                    if committed.is_null() {
                        return None;
                    }
                    return Some((committed as *mut u8, alloc_size));
                }
                Err(actual) => cur = actual,
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WindowsArena {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::{VirtualFree, MEM_RELEASE};
        if !self.base.is_null() {
            let released = unsafe { VirtualFree(self.base.cast(), 0, MEM_RELEASE) };
            debug_assert_ne!(released, 0);
        }
    }
}

/// A simple struct consisting of a pointer and length.
struct PtrLen {
    #[cfg(all(not(target_os = "windows"), feature = "selinux-fix"))]
    map: Option<MmapMut>,
    #[cfg(any(unix, target_os = "windows"))]
    from_arena: bool,

    ptr: *mut u8,
    len: usize,
}

impl PtrLen {
    /// Create a new empty `PtrLen`.
    fn new() -> Self {
        Self {
            #[cfg(all(not(target_os = "windows"), feature = "selinux-fix"))]
            map: None,
            #[cfg(any(unix, target_os = "windows"))]
            from_arena: false,

            ptr: ptr::null_mut(),
            len: 0,
        }
    }

    /// Create a new `PtrLen` pointing to at least `size` bytes of memory,
    /// suitably sized and aligned for memory protection.
    #[cfg(all(not(target_os = "windows"), feature = "selinux-fix"))]
    fn with_size(size: usize) -> io::Result<Self> {
        let alloc_size = region::page::ceil(size as *const ()) as usize;
        MmapMut::map_anon(alloc_size).map(|mut mmap| {
            // The order here is important; we assign the pointer first to get
            // around compile time borrow errors.
            Self {
                ptr: mmap.as_mut_ptr(),
                map: Some(mmap),
                #[cfg(unix)]
                from_arena: false,
                len: alloc_size,
            }
        })
    }

    #[cfg(unix)]
    fn with_unix_arena(size: usize, arena: Option<&UnixArena>) -> io::Result<Self> {
        assert_ne!(size, 0);
        if let Some(arena) = arena {
            if let Some((ptr, len)) = arena.alloc_committed(size) {
                return Ok(Self {
                    #[cfg(feature = "selinux-fix")]
                    map: None,
                    from_arena: true,
                    ptr,
                    len,
                });
            }
        }
        Self::with_size(size)
    }

    #[cfg(all(not(target_os = "windows"), not(feature = "selinux-fix")))]
    fn with_size(size: usize) -> io::Result<Self> {
        assert_ne!(size, 0);
        let page_size = region::page::size();
        let alloc_size = region::page::ceil(size as *const ()) as usize;
        let layout = alloc::Layout::from_size_align(alloc_size, page_size).unwrap();
        // Safety: We assert that the size is non-zero above.
        let ptr = unsafe { alloc::alloc(layout) };

        if !ptr.is_null() {
            Ok(Self {
                #[cfg(unix)]
                from_arena: false,
                ptr,
                len: alloc_size,
            })
        } else {
            Err(io::Error::from(io::ErrorKind::OutOfMemory))
        }
    }

    #[cfg(target_os = "windows")]
    fn with_size_near(size: usize, anchor: &AtomicUsize, arena: Option<&WindowsArena>) -> io::Result<Self> {
        use windows_sys::Win32::System::Memory::{
            VirtualAlloc, VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_FREE,
            MEM_RESERVE, PAGE_READWRITE,
        };

        if let Some(arena) = arena {
            if let Some((ptr, len)) = arena.alloc_committed(size) {
                let _ = anchor.compare_exchange(
                    0,
                    arena.base as usize,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                return Ok(Self {
                    from_arena: true,
                    ptr,
                    len,
                });
            }
        }

        // Windows VirtualAlloc always reserves at 64 KiB granularity. Using at least 64 KiB
        // avoids wasting virtual address space and dramatically reduces multi-chunk fragmentation
        // within a single JITModule.
        const WIN_ALLOC_GRANULARITY: usize = 64 * 1024;
        // Keep all allocations in a JITModule within ±1 GiB of the module's first allocation so
        // any two pointers (code <-> code, code <-> GOT/PLT, code <-> data) stay within ±2 GiB
        // and always fit in x86_64 signed 32-bit PC-relative relocations.
        const NEAR_RADIUS: usize = 0x3FFF_0000;
        const MIN_USER_ADDR: usize = 0x10000;

        let alloc_size = region::page::ceil(size.max(WIN_ALLOC_GRANULARITY) as *const ()) as usize;

        let try_alloc_range = |range_start: usize, range_end: usize| -> Option<*mut u8> {
            let mut cursor = range_start.max(MIN_USER_ADDR);
            let mut probes = 0usize;
            while cursor < range_end && probes < 8192 {
                probes += 1;
                let mut info = mem::MaybeUninit::<MEMORY_BASIC_INFORMATION>::uninit();
                let queried = unsafe {
                    VirtualQuery(
                        cursor as *const c_void,
                        info.as_mut_ptr(),
                        mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                    )
                };
                if queried == 0 {
                    break;
                }
                let info = unsafe { info.assume_init() };
                let region_start = info.BaseAddress as usize;
                let region_end = region_start.saturating_add(info.RegionSize);
                if info.State == MEM_FREE {
                    let aligned_start =
                        (region_start.max(cursor).saturating_add(WIN_ALLOC_GRANULARITY - 1))
                            & !(WIN_ALLOC_GRANULARITY - 1);
                    if aligned_start < region_end
                        && aligned_start < range_end
                        && region_end - aligned_start >= alloc_size
                        && aligned_start.saturating_add(alloc_size) <= range_end
                    {
                        let ptr = unsafe {
                            VirtualAlloc(
                                aligned_start as *mut c_void,
                                alloc_size,
                                MEM_COMMIT | MEM_RESERVE,
                                PAGE_READWRITE,
                            )
                        };
                        if !ptr.is_null() {
                            return Some(ptr as *mut u8);
                        }
                        // Another thread may have claimed `aligned_start`; step by one
                        // allocation granule instead of skipping the entire MEM_FREE region.
                        cursor = aligned_start.saturating_add(WIN_ALLOC_GRANULARITY);
                        continue;
                    }
                }
                if region_end <= cursor {
                    break;
                }
                cursor = region_end;
            }
            None
        };

        let anchor_addr = anchor.load(Ordering::Relaxed);
        if anchor_addr != 0 {
            let upper = anchor_addr.saturating_add(NEAR_RADIUS);
            let lower = anchor_addr.saturating_sub(NEAR_RADIUS).max(MIN_USER_ADDR);
            if let Some(ptr) = try_alloc_range(anchor_addr, upper)
                .or_else(|| try_alloc_range(lower, anchor_addr))
            {
                return Ok(Self {
                    from_arena: false,
                    ptr,
                    len: alloc_size,
                });
            }
        }

        // VirtualAlloc always rounds up to the next multiple of the page size
        let ptr = unsafe {
            VirtualAlloc(
                ptr::null_mut(),
                alloc_size,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        if !ptr.is_null() {
            let _ = anchor.compare_exchange(0, ptr as usize, Ordering::Relaxed, Ordering::Relaxed);
            Ok(Self {
                from_arena: false,
                ptr: ptr as *mut u8,
                len: alloc_size,
            })
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

// `MMapMut` from `cfg(feature = "selinux-fix")` already deallocates properly.
#[cfg(all(not(target_os = "windows"), not(feature = "selinux-fix")))]
impl Drop for PtrLen {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.from_arena {
            return;
        }
        if !self.ptr.is_null() {
            let page_size = region::page::size();
            let layout = alloc::Layout::from_size_align(self.len, page_size).unwrap();
            unsafe {
                region::protect(self.ptr, self.len, region::Protection::READ_WRITE)
                    .expect("unable to unprotect memory");
                alloc::dealloc(self.ptr, layout)
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for PtrLen {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::{VirtualFree, MEM_RELEASE};
        if !self.ptr.is_null() && !self.from_arena {
            // Standalone VirtualAlloc region: MEM_RELEASE takes the allocation base and zero length.
            let released = unsafe { VirtualFree(self.ptr.cast(), 0, MEM_RELEASE) };
            debug_assert_ne!(released, 0);
        }
    }
}

/// Type of branch protection to apply to executable memory.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum BranchProtection {
    /// No protection.
    None,
    /// Use the Branch Target Identification extension of the Arm architecture.
    BTI,
}

/// JIT memory manager. This manages pages of suitably aligned and
/// accessible memory. Memory will be leaked by default to have
/// function pointers remain valid for the remainder of the
/// program's life.
pub(crate) struct Memory {
    allocations: Vec<PtrLen>,
    already_protected: usize,
    current: PtrLen,
    position: usize,
    branch_protection: BranchProtection,
    #[cfg(unix)]
    arena: Option<Arc<UnixArena>>,
    #[cfg(target_os = "windows")]
    anchor: Arc<AtomicUsize>,
    #[cfg(target_os = "windows")]
    arena: Option<Arc<WindowsArena>>,
}

unsafe impl Send for Memory {}

impl Memory {
    #[cfg(any(not(any(unix, target_os = "windows")), all(test, target_os = "windows")))]
    pub(crate) fn new(branch_protection: BranchProtection) -> Self {
        Self {
            allocations: Vec::new(),
            already_protected: 0,
            current: PtrLen::new(),
            position: 0,
            branch_protection,
            #[cfg(unix)]
            arena: UnixArena::new().map(Arc::new),
            #[cfg(target_os = "windows")]
            anchor: Arc::new(AtomicUsize::new(0)),
            #[cfg(target_os = "windows")]
            arena: WindowsArena::new().map(Arc::new),
        }
    }

    #[cfg(unix)]
    pub(crate) fn new_with_unix_arena(
        branch_protection: BranchProtection,
        arena: Option<Arc<UnixArena>>,
    ) -> Self {
        Self {
            allocations: Vec::new(),
            already_protected: 0,
            current: PtrLen::new(),
            position: 0,
            branch_protection,
            arena,
        }
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn new_with_anchor(
        branch_protection: BranchProtection,
        anchor: Arc<AtomicUsize>,
        arena: Option<Arc<WindowsArena>>,
    ) -> Self {
        Self {
            allocations: Vec::new(),
            already_protected: 0,
            current: PtrLen::new(),
            position: 0,
            branch_protection,
            anchor,
            arena,
        }
    }

    fn finish_current(&mut self) {
        self.allocations
            .push(mem::replace(&mut self.current, PtrLen::new()));
        self.position = 0;
    }

    pub(crate) fn allocate(&mut self, size: usize, align: u64) -> io::Result<*mut u8> {
        let align = usize::try_from(align).expect("alignment too big");
        if self.position % align != 0 {
            self.position += align - self.position % align;
            debug_assert!(self.position % align == 0);
        }

        if size <= self.current.len - self.position {
            // TODO: Ensure overflow is not possible.
            let ptr = unsafe { self.current.ptr.add(self.position) };
            self.position += size;
            return Ok(ptr);
        }

        self.finish_current();

        // TODO: Allocate more at a time.
        #[cfg(target_os = "windows")]
        {
            self.current = PtrLen::with_size_near(size, &self.anchor, self.arena.as_deref())?;
        }
        #[cfg(unix)]
        {
            self.current = PtrLen::with_unix_arena(size, self.arena.as_deref())?;
        }
        #[cfg(not(any(unix, target_os = "windows")))]
        {
            self.current = PtrLen::with_size(size)?;
        }
        self.position = size;

        Ok(self.current.ptr)
    }

    /// Set all memory allocated in this `Memory` up to now as readable and executable.
    pub(crate) fn set_readable_and_executable(&mut self) -> ModuleResult<()> {
        self.finish_current();

        // Clear all the newly allocated code from cache if the processor requires it
        //
        // Do this before marking the memory as R+X, technically we should be able to do it after
        // but there are some CPU's that have had errata about doing this with read only memory.
        for &PtrLen { ptr, len, .. } in self.non_protected_allocations_iter() {
            unsafe {
                icache_coherence::clear_cache(ptr as *const c_void, len)
                    .expect("Failed cache clear")
            };
        }

        let set_region_readable_and_executable = |ptr, len| -> ModuleResult<()> {
            if self.branch_protection == BranchProtection::BTI {
                #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
                if std::arch::is_aarch64_feature_detected!("bti") {
                    let prot = libc::PROT_EXEC | libc::PROT_READ | /* PROT_BTI */ 0x10;

                    unsafe {
                        if libc::mprotect(ptr as *mut libc::c_void, len, prot) < 0 {
                            return Err(ModuleError::Backend(
                                anyhow::Error::new(io::Error::last_os_error())
                                    .context("unable to make memory readable+executable"),
                            ));
                        }
                    }

                    return Ok(());
                }
            }

            unsafe {
                region::protect(ptr, len, region::Protection::READ_EXECUTE).map_err(|e| {
                    ModuleError::Backend(
                        anyhow::Error::new(e).context("unable to make memory readable+executable"),
                    )
                })?;
            }
            Ok(())
        };

        for &PtrLen { ptr, len, .. } in self.non_protected_allocations_iter() {
            set_region_readable_and_executable(ptr, len)?;
        }

        // Flush any in-flight instructions from the pipeline
        icache_coherence::pipeline_flush_mt().expect("Failed pipeline flush");

        self.already_protected = self.allocations.len();
        Ok(())
    }

    /// Set all memory allocated in this `Memory` up to now as readonly.
    pub(crate) fn set_readonly(&mut self) -> ModuleResult<()> {
        self.finish_current();

        for &PtrLen { ptr, len, .. } in self.non_protected_allocations_iter() {
            unsafe {
                region::protect(ptr, len, region::Protection::READ).map_err(|e| {
                    ModuleError::Backend(
                        anyhow::Error::new(e).context("unable to make memory readonly"),
                    )
                })?;
            }
        }

        self.already_protected = self.allocations.len();
        Ok(())
    }

    /// Iterates non protected memory allocations that are of not zero bytes in size.
    fn non_protected_allocations_iter(&self) -> impl Iterator<Item = &PtrLen> {
        let iter = self.allocations[self.already_protected..].iter();

        #[cfg(all(not(target_os = "windows"), feature = "selinux-fix"))]
        return iter.filter(|&PtrLen { ref map, from_arena, len, .. }| {
            *len != 0 && (*from_arena || map.is_some())
        });

        #[cfg(any(target_os = "windows", not(feature = "selinux-fix")))]
        return iter.filter(|&PtrLen { len, .. }| *len != 0);
    }

    /// Frees all allocated memory regions that would be leaked otherwise.
    /// Likely to invalidate existing function pointers, causing unsafety.
    pub(crate) unsafe fn free_memory(&mut self) {
        self.allocations.clear();
        self.already_protected = 0;
        #[cfg(any(unix, target_os = "windows"))]
        {
            self.current = PtrLen::new();
            self.arena = None;
        }
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        // leak memory to guarantee validity of function pointers
        mem::replace(&mut self.allocations, Vec::new())
            .into_iter()
            .for_each(mem::forget);
        #[cfg(any(unix, target_os = "windows"))]
        if let Some(arena) = self.arena.take() {
            mem::forget(arena);
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
#[test]
fn explicit_free_releases_finalized_windows_code_pages() {
    use std::mem::MaybeUninit;
    use windows_sys::Win32::System::Memory::{VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_FREE};

    let mut memory = Memory::new(BranchProtection::None);
    let address = memory.allocate(64, 16).unwrap();
    memory.set_readable_and_executable().unwrap();
    unsafe { memory.free_memory() };
    let mut info = MaybeUninit::<MEMORY_BASIC_INFORMATION>::uninit();
    let size = unsafe { VirtualQuery(address.cast(), info.as_mut_ptr(), size_of_val(&info)) };
    assert_ne!(size, 0);
    assert_eq!(unsafe { info.assume_init() }.State, MEM_FREE);
}
