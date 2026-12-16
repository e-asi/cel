//! MPSC linked inbox with lazy stub allocation and bounded node recycling.
//! The steady-state producer uses a head exchange followed by link publication.
//! Allocation and first-use initialization are not formally wait-free.
//! The scheduler's consumer never spins on an incomplete producer publication.
use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::cell::{Cell, RefCell, UnsafeCell};
use std::ptr::{self, NonNull};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

const NODE_POOL_CAP: usize = 512;
const RETURN_BATCH: usize = 64;
const MAX_CACHED_NODE_BYTES: usize = 4096;

// Retired storage has no live T. There is exactly one owner of each
// allocation, either a pool or the allocator caller.
struct NodePool {
    buckets: Vec<(Layout, Vec<*mut u8>)>,
    total: usize,
}
impl NodePool {
    #[inline]
    fn take(&mut self, layout: Layout) -> Option<*mut u8> {
        for (b_layout, ptrs) in &mut self.buckets {
            if *b_layout == layout {
                if let Some(p) = ptrs.pop() {
                    self.total -= 1;
                    return Some(p);
                }
                return None;
            }
        }
        None
    }
    #[inline]
    fn push(&mut self, ptr: *mut u8, layout: Layout) -> bool {
        if self.total >= NODE_POOL_CAP {
            return false;
        }
        for (b_layout, ptrs) in &mut self.buckets {
            if *b_layout == layout {
                ptrs.push(ptr);
                self.total += 1;
                return true;
            }
        }
        self.buckets.push((layout, vec![ptr]));
        self.total += 1;
        true
    }
}
impl Drop for NodePool {
    fn drop(&mut self) {
        for (layout, mut ptrs) in self.buckets.drain(..) {
            for ptr in ptrs.drain(..) {
                unsafe { dealloc(ptr, layout) };
            }
        }
        self.total = 0;
    }
}
thread_local! {
    static NODE_POOL: RefCell<NodePool> = const { RefCell::new(NodePool { buckets: Vec::new(), total: 0 }) };
}

#[inline]
fn alloc_raw_node_in_pool(layout: Layout, recycle: &Recycle, pool: &mut NodePool) -> *mut u8 {
    if let Some(p) = pool.take(layout).or_else(|| recycle.take_into_pool(layout, pool)) {
        return p;
    }
    let p = unsafe { alloc(layout) };
    if p.is_null() { handle_alloc_error(layout); }
    p
}

#[inline]
fn alloc_data_node<T>(value: T, recycle: &Recycle) -> *mut DataNode<T> {
    let layout = Layout::new::<DataNode<T>>();
    let raw = if layout.size() <= MAX_CACHED_NODE_BYTES {
        NODE_POOL.try_with(|pool| {
            // Only this worker's cache is touched on the mailbox hot path.
            let mut pool = pool.borrow_mut();
            pool.take(layout).or_else(|| recycle.take_into_pool(layout, &mut pool))
        }).ok().flatten().or_else(|| recycle.take(layout))
    } else { None };
    let ptr = match raw {
        Some(p) => p as *mut DataNode<T>,
        None => {
            let p = unsafe { alloc(layout) };
            if p.is_null() { handle_alloc_error(layout); }
            p as *mut DataNode<T>
        }
    };
    unsafe {
        ptr.write(DataNode {
            header: NodeHeader { next: AtomicPtr::new(ptr::null_mut()), boundary: Cell::new(0) },
            value: Some(value),
        });
    }
    ptr
}

#[inline]
unsafe fn free_data_node<T>(ptr: *mut DataNode<T>) {
    unsafe { ptr::drop_in_place(&mut (*ptr).value) };
    cache_raw_node(ptr.cast(), Layout::new::<DataNode<T>>());
}

fn cache_raw_node(ptr: *mut u8, layout: Layout) {
    let recycled = layout.size() <= MAX_CACHED_NODE_BYTES &&
        NODE_POOL.try_with(|pool| {
            pool.borrow_mut().push(ptr, layout)
        }).unwrap_or(false);
    if !recycled { unsafe { dealloc(ptr, layout) }; }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushError { Full, Closed }

#[repr(align(64))]
struct CachePadded<T>(T);
#[repr(C)]
struct NodeHeader {
    next: AtomicPtr<NodeHeader>,
    // Only the exclusive consumer accesses this field after head publication.
    boundary: Cell<u64>,
}

#[derive(Clone, Copy)]
pub(crate) struct DrainBoundary(u64);
#[repr(C)]
struct DataNode<T> { header: NodeHeader, value: Option<T> }

/// Transfer a bounded chain of retired allocations from the exclusive
/// consumer to one producer. Each exchange takes the entire chain. There is
/// no compare-and-exchange on a node pointer that can be recycled (ABA).
const RECYCLE_SLOTS: usize = 8;

struct Recycle {
    stub: CachePadded<NodeHeader>,
    returned: CachePadded<[AtomicPtr<NodeHeader>; RECYCLE_SLOTS]>,
    pub_cursor: Cell<usize>,
    pending: Cell<*mut NodeHeader>,
    pending_count: Cell<usize>,
}

impl Recycle {
    fn new() -> Self {
        Self {
            stub: CachePadded(NodeHeader { next: AtomicPtr::new(ptr::null_mut()), boundary: Cell::new(0) }),
            returned: CachePadded([const { AtomicPtr::new(ptr::null_mut()) }; RECYCLE_SLOTS]),
            pub_cursor: Cell::new(0),
            pending: Cell::new(ptr::null_mut()),
            pending_count: Cell::new(0),
        }
    }

    #[cold]
    fn take_into_pool(&self, layout: Layout, pool: &mut NodePool) -> Option<*mut u8> {
        for slot in &self.returned.0 {
            if slot.load(Ordering::Relaxed).is_null() { continue; }
            let first = slot.swap(ptr::null_mut(), Ordering::AcqRel);
            if first.is_null() { continue; }
            let mut node = unsafe { (*first).next.load(Ordering::Relaxed) };
            while !node.is_null() {
                let next = unsafe { (*node).next.load(Ordering::Relaxed) };
                if !pool.push(node.cast(), layout) {
                    unsafe { dealloc(node.cast(), layout) };
                }
                node = next;
            }
            return Some(first.cast());
        }
        None
    }

    #[cold]
    fn take(&self, layout: Layout) -> Option<*mut u8> {
        for slot in &self.returned.0 {
            if slot.load(Ordering::Relaxed).is_null() { continue; }
            let first = slot.swap(ptr::null_mut(), Ordering::AcqRel);
            if first.is_null() { continue; }
            let mut node = unsafe { (*first).next.load(Ordering::Relaxed) };
            while !node.is_null() {
                let next = unsafe { (*node).next.load(Ordering::Relaxed) };
                cache_raw_node(node.cast(), layout);
                node = next;
            }
            return Some(first.cast());
        }
        None
    }

    /// The caller exclusively owns the consumer and the detached node.
    #[inline]
    unsafe fn retire<T>(&self, node: *mut NodeHeader) {
        let layout = Layout::new::<DataNode<T>>();
        unsafe { ptr::drop_in_place(&mut (*node.cast::<DataNode<T>>()).value) };
        if layout.size() <= MAX_CACHED_NODE_BYTES {
            if self.pending_count.get() == RETURN_BATCH { self.publish(); }
            if self.pending_count.get() < RETURN_BATCH {
                unsafe { (*node).next.store(self.pending.replace(node), Ordering::Relaxed) };
                let count = self.pending_count.get() + 1;
                self.pending_count.set(count);
                if count == RETURN_BATCH { self.publish(); }
                return;
            }
        }
        cache_raw_node(node.cast(), layout);
    }

    #[inline]
    fn publish(&self) {
        // Only the consumer stores a non-null pointer, and producers only
        // clear it, so a null observation is sufficient to publish here.
        let start = self.pub_cursor.get();
        for step in 0..RECYCLE_SLOTS {
            let idx = (start + step) & (RECYCLE_SLOTS - 1);
            if self.returned.0[idx].load(Ordering::Relaxed).is_null() {
                self.pending_count.set(0);
                self.returned.0[idx].store(self.pending.replace(ptr::null_mut()), Ordering::Release);
                self.pub_cursor.set((idx + 1) & (RECYCLE_SLOTS - 1));
                return;
            }
        }
    }

    fn drain(&self, layout: Layout) {
        for slot in &self.returned.0 {
            let mut node = slot.swap(ptr::null_mut(), Ordering::AcqRel);
            while !node.is_null() {
                let next = unsafe { (*node).next.load(Ordering::Relaxed) };
                unsafe { dealloc(node.cast(), layout) };
                node = next;
            }
        }
        let mut node = self.pending.replace(ptr::null_mut());
        self.pending_count.set(0);
        while !node.is_null() {
            let next = unsafe { (*node).next.load(Ordering::Relaxed) };
            unsafe { dealloc(node.cast(), layout) };
            node = next;
        }
    }
}

struct ConsumerState {
    tail: UnsafeCell<*mut NodeHeader>,
    tail_is_stub: UnsafeCell<bool>,
    issued_boundary: Cell<u64>,
    consumed_boundary: Cell<u64>,
}

pub(crate) struct MpscInbox<T> {
    head: CachePadded<AtomicPtr<NodeHeader>>,
    consumer: CachePadded<ConsumerState>,
    initialized: OnceLock<NonNull<Recycle>>,
    len: AtomicUsize,
    capacity: usize,
    closed: AtomicBool,
    _marker: std::marker::PhantomData<T>,
}

unsafe impl<T: Send> Send for MpscInbox<T> {}
unsafe impl<T: Send> Sync for MpscInbox<T> {}

impl<T> MpscInbox<T> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            head: CachePadded(AtomicPtr::new(ptr::null_mut())),
            consumer: CachePadded(ConsumerState {
                tail: UnsafeCell::new(ptr::null_mut()),
                tail_is_stub: UnsafeCell::new(true),
                issued_boundary: Cell::new(0),
                consumed_boundary: Cell::new(0),
            }),
            initialized: OnceLock::new(),
            len: AtomicUsize::new(0),
            capacity,
            closed: AtomicBool::new(false),
            _marker: std::marker::PhantomData,
        }
    }

    #[inline]
    fn ensure_initialized(&self) -> &Recycle {
        let recycle = self.initialized.get_or_init(|| {
            let recycle = NonNull::from(Box::leak(Box::new(Recycle::new())));
            let stub = unsafe { &raw mut (*recycle.as_ptr()).stub.0 };
            // No consumer reads tail before observing the once-cell fence.
            // No producer exchanges head until initialization completes.
            unsafe { *self.consumer.0.tail.get() = stub; }
            self.head.0.store(stub, Ordering::Release);
            recycle
        });
        // The inbox owns this allocation until its last owner drops it.
        unsafe { recycle.as_ref() }
    }

    /// Caller must hold exclusive consumer access.
    /// Fast consumer-only check for an already-linked next node without touching `head`.
    #[inline]
    pub(crate) unsafe fn has_ready_consumer(&self) -> bool {
        if self.initialized.get().is_some() {
            let tail = unsafe { *self.consumer.0.tail.get() };
            return !unsafe { (*tail).next.load(Ordering::Acquire) }.is_null();
        }
        false
    }

    #[inline]
    pub(crate) unsafe fn is_empty_consumer(&self) -> bool {
        if self.initialized.get().is_some() {
            let tail = unsafe { *self.consumer.0.tail.get() };
            // Ready work does not need to touch the producer-owned cache line.
            let next_null = unsafe { (*tail).next.load(Ordering::Acquire).is_null() };
            return next_null && tail == self.head.0.load(Ordering::SeqCst);
        }
        // Even if the once-cell read missed initialization, observe the head
        // after the ordered token clear. A published head may still be linking.
        self.head.0.load(Ordering::SeqCst).is_null()
    }

    #[inline]
    pub(crate) unsafe fn pending_consumer(&self) -> usize {
        if self.capacity > 0 { self.len.load(Ordering::Acquire) }
        else { usize::from(!unsafe { self.is_empty_consumer() }) }
    }

    pub(crate) fn close(&self) { self.closed.store(true, Ordering::Release); }

    /// Caller has exclusive consumer access and has stopped new admissions.
    pub(crate) unsafe fn release_retired_consumer(&self) {
        if let Some(recycle) = self.initialized.get() {
            unsafe { recycle.as_ref() }.drain(Layout::new::<DataNode<T>>());
        }
    }

    /// Never acquires the Actor execution lock.
    #[inline]
    pub(crate) fn push(&self, value: T) -> Result<(), (PushError, T)> {
        if self.closed.load(Ordering::Acquire) { return Err((PushError::Closed, value)); }
        if self.capacity > 0 && self.len.try_update(
            Ordering::AcqRel, Ordering::Acquire,
            |n| (n < self.capacity).then_some(n + 1)
        ).is_err() { return Err((PushError::Full, value)); }
        let recycle = self.ensure_initialized();
        let node = alloc_data_node(value, recycle) as *mut NodeHeader;
        let prev = self.head.0.swap(node, Ordering::SeqCst);
        // The consumer cannot retire prev until this link is published.
        unsafe { (*prev).next.store(node, Ordering::Release); }
        Ok(())
    }

    /// Publish a private chain under the same head exchange as a single
    /// direct message. The final node fences the whole chain for prefix reads.
    /// Only the unbounded, pre-admitted scalar path can use this entry.
    pub(crate) fn push_unbounded_chain(&self, values: impl ExactSizeIterator<Item=T>) -> Result<usize, PushError> {
        self.push_unbounded_chain_with(values, || {})
    }

    #[cfg(test)]
    pub(crate) fn push_paused_chain_for_test(&self, values: impl ExactSizeIterator<Item=T>, hook:impl FnOnce()) -> Result<(), PushError> {
        self.push_unbounded_chain_with(values,hook).map(|_| ())
    }

    #[inline]
    pub(crate) unsafe fn note_popped_unbounded(&self, popped: usize, empty: bool) {
        if self.capacity == 0 && self.len.load(Ordering::Relaxed) != 0 {
            if empty {
                self.len.store(0, Ordering::Relaxed);
            } else if popped > 0 {
                let _ = self.len.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    Some(n.saturating_sub(popped))
                });
            }
        }
    }

    #[inline]
    fn push_unbounded_chain_with(&self, values: impl ExactSizeIterator<Item=T>, after_exchange: impl FnOnce()) -> Result<usize, PushError> {
        debug_assert_eq!(self.capacity, 0);
        let count = values.len();
        debug_assert!((1..=64).contains(&count));
        if self.closed.load(Ordering::Acquire) { return Err(PushError::Closed); }
        let recycle = self.ensure_initialized();

        struct PrivateChain<T> { first:*mut NodeHeader, last:*mut NodeHeader, marker:std::marker::PhantomData<T> }
        impl<T> Drop for PrivateChain<T> {
            fn drop(&mut self) {
                let mut node = self.first;
                while !node.is_null() {
                    unsafe {
                        let next = (*node).next.load(Ordering::Relaxed);
                        free_data_node(node as *mut DataNode<T>);
                        node = next;
                    }
                }
            }
        }
        struct RawBatch { ptrs: [*mut u8; 64], used: usize, len: usize, layout: Layout }
        impl Drop for RawBatch {
            fn drop(&mut self) {
                for i in self.used..self.len {
                    cache_raw_node(self.ptrs[i], self.layout);
                }
            }
        }
        let layout = Layout::new::<DataNode<T>>();
        let mut batch = RawBatch { ptrs: [ptr::null_mut(); 64], used: 0, len: 0, layout };
        if count <= 64 && layout.size() <= MAX_CACHED_NODE_BYTES {
            let _ = NODE_POOL.try_with(|pool| {
                let mut pool = pool.borrow_mut();
                for slot in &mut batch.ptrs[..count] {
                    *slot = alloc_raw_node_in_pool(layout, recycle, &mut pool);
                    batch.len += 1;
                }
            });
        }
        let mut chain = PrivateChain::<T>{first:ptr::null_mut(),last:ptr::null_mut(),marker:std::marker::PhantomData};
        for value in values {
            let node = if batch.used < batch.len {
                let ptr = batch.ptrs[batch.used] as *mut DataNode<T>;
                batch.used += 1;
                unsafe {
                    ptr.write(DataNode {
                        header: NodeHeader { next: AtomicPtr::new(ptr::null_mut()), boundary: Cell::new(0) },
                        value: Some(value),
                    });
                }
                ptr as *mut NodeHeader
            } else {
                alloc_data_node(value, recycle) as *mut NodeHeader
            };
            if chain.last.is_null() { chain.first = node; }
            else { unsafe { (*chain.last).next.store(node,Ordering::Relaxed); } }
            chain.last = node;
        }
        drop(batch);
        if chain.first.is_null(){return Ok(self.len.load(Ordering::Relaxed));}
        let first = chain.first;
        let last = chain.last;
        chain.first = ptr::null_mut();
        let prev = self.head.0.swap(last, Ordering::SeqCst);
        // RAII link keeps the publication valid even if a test hook unwinds.
        struct Link { prev: *mut NodeHeader, first: *mut NodeHeader }
        impl Drop for Link {
            fn drop(&mut self) { unsafe { (*self.prev).next.store(self.first, Ordering::Release); } }
        }
        let link=Link{prev,first};
        after_exchange();
        drop(link);
        Ok(self.len.fetch_add(count, Ordering::Relaxed).saturating_add(count))
    }

    /// Nonblocking single-consumer receive. None may mean a producer has
    /// exchanged head but not linked it yet. Check is_empty_consumer.
    /// Caller must hold exclusive consumer access.
    #[inline]
    pub(crate) unsafe fn pop_ready(&self) -> Option<T> {
        let recycle = unsafe { self.initialized.get()?.as_ref() };
        let tail = unsafe { *self.consumer.0.tail.get() };
        let next = unsafe { (*tail).next.load(Ordering::Acquire) };
        if next.is_null() { return None; }
        unsafe {
            let marker = (*next).boundary.get();
            if marker != 0 { self.consumer.0.consumed_boundary.set(marker); }
            let was_stub = *self.consumer.0.tail_is_stub.get();
            *self.consumer.0.tail.get() = next;
            *self.consumer.0.tail_is_stub.get() = false;
            let value = (*(next as *mut DataNode<T>)).value.take();
            if !was_stub { recycle.retire::<T>(tail); }
            if self.capacity > 0 { self.len.fetch_sub(1, Ordering::AcqRel); }
            value
        }
    }

    /// Conditionally pop the next ready item only if `pred` returns true.
    /// Leaves the queue untouched when `pred` returns false.
    /// Caller must hold exclusive consumer access.
    #[inline]
    pub(crate) unsafe fn pop_ready_if(&self, pred: impl FnOnce(&T) -> bool) -> Option<T> {
        let recycle = unsafe { self.initialized.get()?.as_ref() };
        let tail = unsafe { *self.consumer.0.tail.get() };
        let next = unsafe { (*tail).next.load(Ordering::Acquire) };
        if next.is_null() { return None; }
        unsafe {
            let slot = &mut (*(next as *mut DataNode<T>)).value;
            let val_ref = slot.as_ref()?;
            if !pred(val_ref) { return None; }
            let marker = (*next).boundary.get();
            if marker != 0 { self.consumer.0.consumed_boundary.set(marker); }
            let was_stub = *self.consumer.0.tail_is_stub.get();
            *self.consumer.0.tail.get() = next;
            *self.consumer.0.tail_is_stub.get() = false;
            let value = slot.take();
            if !was_stub { recycle.retire::<T>(tail); }
            if self.capacity > 0 { self.len.fetch_sub(1, Ordering::AcqRel); }
            value
        }
    }

    /// Ordered admission may wait for a previously exchanged head.
    /// The normal scheduler path uses pop_ready, not this method.
    pub(crate) unsafe fn pop(&self) -> Option<T> {
        let mut spins = 0;
        loop {
            if let Some(value) = unsafe { self.pop_ready() } { return Some(value); }
            if unsafe { self.is_empty_consumer() } { return None; }
            if spins < 32 { std::hint::spin_loop(); spins += 1; }
            else { std::thread::yield_now(); }
        }
    }

    /// Mark the latest published head while holding exclusive consumer access.
    /// Tokens follow FIFO order and remain valid when another consumer drains
    /// and recycles that node before the caller reacquires the execution lock.
    pub(crate) unsafe fn snapshot_boundary(&self) -> DrainBoundary {
        let head = self.head.0.load(Ordering::Acquire);
        if head.is_null() || head == unsafe { *self.consumer.0.tail.get() } {
            return DrainBoundary(self.consumer.0.consumed_boundary.get());
        }
        let marker = unsafe { &(*head).boundary };
        if marker.get() == 0 {
            let next = self.consumer.0.issued_boundary.get().checked_add(1).expect("drain boundary exhausted");
            self.consumer.0.issued_boundary.set(next);
            marker.set(next);
        }
        DrainBoundary(marker.get())
    }

    /// The caller holds exclusive consumer access for the duration of this pass.
    pub(crate) unsafe fn try_drain_until(&self, boundary: DrainBoundary, mut consume: impl FnMut(T)) -> bool {
        while self.consumer.0.consumed_boundary.get() < boundary.0 {
            let Some(value) = (unsafe { self.pop_ready() }) else { return false; };
            consume(value);
        }
        true
    }

    /// This snapshot does not survive the current exclusive access. Comparing
    /// live pointers here needs no persistent marker.
    pub(crate) unsafe fn try_drain_snapshot(&self, mut consume: impl FnMut(T)) -> bool {
        let head = self.head.0.load(Ordering::Acquire);
        if head.is_null() { return true; }
        while unsafe { *self.consumer.0.tail.get() } != head {
            let Some(value) = (unsafe { self.pop_ready() }) else { return false; };
            consume(value);
        }
        true
    }
    /// Fold exactly the prefix present at entry, not messages published
    /// later by unrelated producers. Caller holds exclusive consumer access.
    #[cfg(test)]
    pub(crate) unsafe fn drain_snapshot(&self, mut consume: impl FnMut(T)) {
        if self.initialized.get().is_none() { return; }
        let boundary = self.head.0.load(Ordering::Acquire);
        while unsafe { *self.consumer.0.tail.get() } != boundary {
            if let Some(value) = unsafe { self.pop() } { consume(value); }
            else { break; }
        }
    }
}

impl<T> Drop for MpscInbox<T> {
    fn drop(&mut self) {
        while unsafe { self.pop() }.is_some() {}
        let tail = *self.consumer.0.tail.get_mut();
        if !*self.consumer.0.tail_is_stub.get_mut() {
            unsafe { free_data_node(tail as *mut DataNode<T>); }
        }
        if let Some(recycle) = self.initialized.take() {
            let recycle = unsafe { Box::from_raw(recycle.as_ptr()) };
            recycle.drain(Layout::new::<DataNode<T>>());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn vyukov_mpsc_handles_multi_producer_stress_without_loss() {
        let inbox = Arc::new(MpscInbox::<u64>::new(0));
        let threads = 4u64;
        let per_thread = 10_000u64;
        std::thread::scope(|scope| {
            for t in 0..threads {
                let inbox = Arc::clone(&inbox);
                scope.spawn(move || {
                    for i in 0..per_thread {
                        inbox.push(t * per_thread + i).unwrap();
                    }
                });
            }
        });
        let mut seen = Vec::with_capacity((threads * per_thread) as usize);
        while let Some(v) = unsafe { inbox.pop() } {
            seen.push(v);
        }
        assert_eq!(seen.len(), (threads * per_thread) as usize);
        seen.sort_unstable();
        for (i, &v) in seen.iter().enumerate() {
            assert_eq!(v, i as u64);
        }
        assert!(unsafe { inbox.is_empty_consumer() });
    }

    #[test]
    fn retired_nodes_are_reused_by_a_send_only_thread() {
        let inbox = &MpscInbox::new(0);
        let (sent, received) = std::sync::mpsc::channel();
        let (drained, ready) = std::sync::mpsc::channel();
        let recycled = std::thread::scope(|scope| {
            scope.spawn(move || {
                for value in 0..=RETURN_BATCH { inbox.push(value).unwrap(); }
                sent.send(()).unwrap();
                ready.recv().unwrap();
                inbox.push(RETURN_BATCH + 1).unwrap();
            });
            received.recv().unwrap();
            for value in 0..=RETURN_BATCH {
                assert_eq!(unsafe { inbox.pop_ready() }, Some(value));
            }
            let recycled = inbox.initialized.get().map(|recycle| unsafe { recycle.as_ref() })
                .unwrap().returned.0[0].load(Ordering::Acquire);
            assert!(!recycled.is_null());
            drained.send(()).unwrap();
            recycled
        });
        assert_eq!(inbox.head.0.load(Ordering::Acquire), recycled);
        assert_eq!(unsafe { inbox.pop_ready() }, Some(RETURN_BATCH + 1));
        assert!(unsafe { inbox.is_empty_consumer() });
    }

    #[test]
    fn vyukov_mpsc_lazy_first_use_and_preempted_publisher_are_safe() {
        let inbox = MpscInbox::<u64>::new(0);
        assert!(inbox.initialized.get().is_none());
        assert!(unsafe { inbox.is_empty_consumer() });
        assert_eq!(unsafe { inbox.pop_ready() }, None);
        let recycle = inbox.ensure_initialized();
        let node = alloc_data_node(7u64, recycle) as *mut NodeHeader;
        let previous = inbox.head.0.swap(node, Ordering::AcqRel);
        assert_eq!(unsafe { inbox.pop_ready() }, None);
        assert!(!unsafe { inbox.is_empty_consumer() });
        unsafe { (*previous).next.store(node, Ordering::Release); }
        assert_eq!(unsafe { inbox.pop_ready() }, Some(7));
        assert!(unsafe { inbox.is_empty_consumer() });
    }

    #[test]
    fn vyukov_mpsc_concurrent_consumer_preserves_each_producer_fifo() {
        let inbox = Arc::new(MpscInbox::<(usize,usize)>::new(0));
        const PRODUCERS: usize = 4;
        const MESSAGES: usize = 20_000;
        let mut next = [0usize; PRODUCERS];
        std::thread::scope(|scope| {
            for producer in 0..PRODUCERS {
                let inbox = Arc::clone(&inbox);
                scope.spawn(move || {
                    for sequence in 0..MESSAGES { inbox.push((producer,sequence)).unwrap(); }
                });
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            for _ in 0..PRODUCERS * MESSAGES {
                loop {
                    assert!(std::time::Instant::now() < deadline, "inbox lost a publication");
                    if let Some((producer, sequence)) = unsafe { inbox.pop_ready() } {
                        assert_eq!(sequence, next[producer]);
                        next[producer] += 1;
                        break;
                    }
                    std::thread::yield_now();
                }
            }
        });
        assert_eq!(next, [MESSAGES; PRODUCERS]);
        assert!(unsafe { inbox.is_empty_consumer() });
    }

    #[test]
    fn vyukov_mpsc_nonblocking_snapshot_retries_unlinked_publication() {
        let inbox = MpscInbox::<u64>::new(0);
        inbox.push(1).unwrap();
        let node = alloc_data_node(2u64, inbox.ensure_initialized()) as *mut NodeHeader;
        let previous = inbox.head.0.swap(node, Ordering::AcqRel);
        inbox.push(3).unwrap();
        let mut values = Vec::new();
        assert!(!unsafe { inbox.try_drain_snapshot(|value| values.push(value)) });
        assert_eq!(values, vec![1]);
        unsafe { (*previous).next.store(node, Ordering::Release); }
        assert!(unsafe { inbox.try_drain_snapshot(|value| values.push(value)) });
        assert_eq!(values, vec![1, 2, 3]);
        assert!(unsafe { inbox.is_empty_consumer() });
    }
    #[test]
    fn snapshot_retry_recognizes_a_boundary_passed_by_another_consumer() {
        let inbox = MpscInbox::new(0);
        inbox.push(1).unwrap();
        let first = unsafe { inbox.snapshot_boundary() };
        inbox.push(2).unwrap();
        let second = unsafe { inbox.snapshot_boundary() };
        // The worker takes the actor lock between admission attempts.
        assert_eq!(unsafe { inbox.pop_ready() }, Some(1));
        assert_eq!(unsafe { inbox.pop_ready() }, Some(2));
        inbox.push(3).unwrap();
        assert!(unsafe { inbox.try_drain_until(first, |_| panic!("consumed a later message")) });
        assert!(unsafe { inbox.try_drain_until(second, |_| panic!("consumed a later message")) });
        assert_eq!(unsafe { inbox.pop_ready() }, Some(3));
    }

    #[test]
    fn vyukov_mpsc_snapshot_does_not_consume_later_appends() {
        let inbox = MpscInbox::<u64>::new(0);
        inbox.push(1).unwrap();
        inbox.push(2).unwrap();
        let mut seen = vec![];
        unsafe { inbox.drain_snapshot(|value| {
            seen.push(value);
            if value == 1 { inbox.push(3).unwrap(); }
        }); }
        assert_eq!(seen, vec![1,2]);
        assert_eq!(unsafe { inbox.pop_ready() }, Some(3));
        assert!(unsafe { inbox.is_empty_consumer() });
    }

    #[test]
    fn vyukov_mpsc_enforces_explicit_capacity_backpressure() {
        let inbox = MpscInbox::<u64>::new(2);
        assert!(inbox.push(1).is_ok());
        assert!(inbox.push(2).is_ok());
        assert_eq!(inbox.push(3), Err((PushError::Full, 3)));
        assert_eq!(unsafe { inbox.pop() }, Some(1));
        assert!(inbox.push(3).is_ok());
        assert_eq!(unsafe { inbox.pop() }, Some(2));
        assert_eq!(unsafe { inbox.pop() }, Some(3));
        assert_eq!(unsafe { inbox.pop() }, None);
        assert!(unsafe { inbox.is_empty_consumer() });
    }
}

#[cfg(test)]
mod chain_tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    #[test]
    fn interrupted_chain_keeps_the_original_ordinary_admission_boundary() {
        let q=Arc::new(MpscInbox::new(0));
        q.push(0).unwrap();
        let entered=Arc::new(Barrier::new(2));
        let release=Arc::new(Barrier::new(2));
        let prod=std::thread::spawn({
            let q=q.clone(); let entered=entered.clone(); let release=release.clone();
            move || q.push_unbounded_chain_with(1..5,|| {entered.wait(); release.wait();}).unwrap()
        });
        entered.wait();
        let cut=unsafe{q.snapshot_boundary()};
        q.push_unbounded_chain(9..11).unwrap();
        let mut before=vec![];
        assert!(!unsafe{q.try_drain_until(cut,|v|before.push(v))});
        assert_eq!(before,[0]);
        release.wait();
        prod.join().unwrap();
        assert!(unsafe{q.try_drain_until(cut,|v|before.push(v))});
        assert_eq!(before,[0,1,2,3,4]);
        assert_eq!(unsafe{q.pop_ready()},Some(9));
        assert_eq!(unsafe{q.pop_ready()},Some(10));
        assert!(unsafe{q.is_empty_consumer()});
    }

    #[test]
    fn concurrent_chains_preserve_per_producer_fifo_and_individual_delivery() {
        let q=Arc::new(MpscInbox::new(0));
        let mut threads=vec![];
        for id in 0..4 {
            let q=Arc::clone(&q);
            threads.push(std::thread::spawn(move || {
                for base in (0..400).step_by(8) {
                    q.push_unbounded_chain((base..base+8).map(|seq|(id,seq))).unwrap();
                }
            }));
        }
        let mut expected=[0;4];
        while expected.iter().sum::<usize>()<1600 {
            let (id,seq)=unsafe{q.pop()}.unwrap_or_else(||loop {
                if let Some(pair)=unsafe{q.pop()}{break pair;}
                std::thread::yield_now();
            });
            assert_eq!(expected[id],seq);
            expected[id]+=1;
        }
        for t in threads {t.join().unwrap();}
        assert!(unsafe{q.is_empty_consumer()});
    }
}
