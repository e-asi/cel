//! Generational resource slots. A read protects only the observed entry.
//! Other entries and later generations retire independently.

use arc_swap::{ArcSwapOption, Guard};
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

pub(super) const MAX_SLOTS: usize = super::MAX_RESOURCES;
const SLOT_MASK: u64 = (MAX_SLOTS as u64) - 1;
const SLOT_BITS: u32 = 20;
const PAGE_SHIFT: usize = 10;
const PAGE_SIZE: usize = 1 << PAGE_SHIFT;
const PAGE_MASK: usize = PAGE_SIZE - 1;
const NUM_PAGES: usize = MAX_SLOTS >> PAGE_SHIFT;
pub(super) const MAX_GENERATION: u64 = u64::MAX >> SLOT_BITS;

const _: () = assert!(MAX_SLOTS == (1 << SLOT_BITS));
const _: () = assert!(NUM_PAGES * PAGE_SIZE == MAX_SLOTS);

pub(super) fn encode_handle(slot: usize, gen_tag: u64) -> u64 {
    debug_assert!(slot < MAX_SLOTS);
    debug_assert!((1..=MAX_GENERATION).contains(&gen_tag));
    (gen_tag << SLOT_BITS) | slot as u64
}

pub(super) fn slot_index(id: u64) -> usize {
    (id & SLOT_MASK) as usize
}

type Cleanup<T> = Box<dyn FnOnce(T) + Send + Sync>;

pub(crate) struct SlotEntry<T> {
    pub(crate) id: u64,
    pub(crate) owner: AtomicU64,
    closed: AtomicBool,
    // Taken only with exclusive ownership, either by try_unwrap or in Drop.
    value: Option<T>,
    cleanup: OnceLock<Cleanup<T>>,
}

impl<T> SlotEntry<T> {
    #[inline]
    pub(crate) fn value(&self) -> &T {
        self.value.as_ref().expect("live slot has a value")
    }

    #[inline]
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn closed_ptr(&self) -> *const u8 {
        &self.closed as *const AtomicBool as *const u8
    }
}

// A checked, non-empty ArcSwap guard. Expose the entry, never its Arc.
// On swap ArcSwap pays any outstanding readers of this specific allocation
// before returning the detached Arc. try_unwrap and last-reader cleanup
// below therefore work unchanged, including for nested/fallback guards.
struct SlotRead<T>(Guard<Option<Arc<SlotEntry<T>>>>);

impl<T> Deref for SlotRead<T> {
    type Target = SlotEntry<T>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.0.as_deref().expect("validated slot read")
    }
}

impl<T> Drop for SlotEntry<T> {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup(self.value.take().expect("retired slot has a value"));
        }
    }
}

// Shutdown waits until last-reader callbacks have finished handing large
// tables to the destructor worker. Ordinary lookup never touches this lock.
#[derive(Default)]
struct Pending {
    count: Mutex<usize>,
    idle: Condvar,
}

struct Completion(Arc<Pending>);

impl Pending {
    fn start(self: &Arc<Self>) -> Completion {
        *self.count.lock().unwrap_or_else(|p| p.into_inner()) += 1;
        Completion(Arc::clone(self))
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        let mut count = self.0.count.lock().unwrap_or_else(|p| p.into_inner());
        *count -= 1;
        if *count == 0 {
            self.0.idle.notify_all();
        }
    }
}

type SlotPage<T> = Box<[ArcSwapOption<SlotEntry<T>>]>;

pub(super) struct SlotDirectory<T> {
    pages: Box<[OnceLock<SlotPage<T>>]>,
    pending: Arc<Pending>,
}

impl<T> Default for SlotDirectory<T> {
    fn default() -> Self {
        let pages: Box<[OnceLock<SlotPage<T>>]> = (0..NUM_PAGES).map(|_| OnceLock::new()).collect();
        Self {
            pages,
            pending: Arc::default(),
        }
    }
}

impl<T> SlotDirectory<T> {
    #[inline]
    fn get_slot(&self, slot: usize) -> Option<&ArcSwapOption<SlotEntry<T>>> {
        let page = self.pages.get(slot >> PAGE_SHIFT)?.get()?;
        Some(&page[slot & PAGE_MASK])
    }

    #[inline]
    fn get_or_alloc_slot(&self, slot: usize) -> &ArcSwapOption<SlotEntry<T>> {
        let page = self.pages[slot >> PAGE_SHIFT]
            .get_or_init(|| (0..PAGE_SIZE).map(|_| ArcSwapOption::empty()).collect());
        &page[slot & PAGE_MASK]
    }

    #[inline]
    pub(super) fn read(&self, id: u64) -> Option<impl Deref<Target = SlotEntry<T>> + '_> {
        let guard = self.get_slot(slot_index(id))?.load();
        if guard.as_ref()?.id == id {
            Some(SlotRead(guard))
        } else {
            None
        }
    }

    #[inline]
    pub(super) fn clone_arc(&self, id: u64) -> Option<Arc<SlotEntry<T>>> {
        let guard = self.get_slot(slot_index(id))?.load();
        let entry = guard.as_ref()?;
        if entry.id == id && !entry.is_closed() {
            Some(Arc::clone(entry))
        } else {
            None
        }
    }

    pub(super) fn install(&self, slot: usize, id: u64, owner: u64, value: T) {
        let entry = Arc::new(SlotEntry {
            id,
            owner: AtomicU64::new(owner),
            closed: AtomicBool::new(false),
            value: Some(value),
            cleanup: OnceLock::new(),
        });
        let old = self.get_or_alloc_slot(slot).swap(Some(entry));
        assert!(old.is_none(), "installing into occupied slot {slot}");
    }

    pub(super) fn update_owner(&self, id: u64, new_owner: u64) {
        if let Some(entry) = self.read(id) {
            entry.owner.store(new_owner, Ordering::Release);
        }
    }

    // Writers are serialized by Resources. Once the swap completes no new
    // lookup can acquire this generation. Keep a reference across lock release.
    pub(super) fn detach_slot(&self, slot: usize, id: u64) -> Arc<SlotEntry<T>> {
        let entry = self.get_slot(slot).expect("retiring unallocated page").swap(None).expect("retiring empty slot");
        assert_eq!(entry.id, id);
        entry.closed.store(true, Ordering::Release);
        entry
    }

    // Called outside Resources: both immediate disposal and the last-reader
    // callback can take its write lock. The closer keeps a strong reference
    // until the callback is installed, even if a racing reader exits first.
    pub(super) fn retire_detached(
        &self,
        entry: Arc<SlotEntry<T>>,
        on_defer: impl FnOnce(T) + Send + Sync + 'static,
    ) -> Option<T> {
        match Arc::try_unwrap(entry) {
            Ok(mut entry) => entry.value.take(),
            Err(entry) => {
                let completion = self.pending.start();
                let cleanup: Cleanup<T> = Box::new(move |value| {
                    let _completion = completion;
                    on_defer(value);
                });
                assert!(entry.cleanup.set(cleanup).is_ok(), "retiring slot twice");
                None
            }
        }
    }

    pub(super) fn drain_all(&self) {
        let count = self.pending.count.lock().unwrap_or_else(|p| p.into_inner());
        drop(
            self.pending
                .idle
                .wait_while(count, |n| *n != 0)
                .unwrap_or_else(|p| p.into_inner()),
        );
    }

    #[cfg(test)]
    fn take_or_defer(
        &self,
        slot: usize,
        id: u64,
        cleanup: impl FnOnce(T) + Send + Sync + 'static,
    ) -> Option<T> {
        self.retire_detached(self.detach_slot(slot, id), cleanup)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Arc;

    #[test]
    fn uncontended_read_does_not_increment_the_entry_refcount() {
        let dir = SlotDirectory::default();
        let id = encode_handle(0, 1);
        dir.install(0, id, 1, 42);
        let probe = dir.get_slot(0).unwrap().load_full().unwrap();
        let baseline = Arc::strong_count(&probe);
        let first = dir.read(id).unwrap();
        let second = dir.read(id).unwrap();
        assert_eq!(Arc::strong_count(&probe), baseline);
        assert_eq!((*first.value(), *second.value()), (42, 42));
        drop((first, second));
        assert_eq!(Arc::strong_count(&probe), baseline);
    }

    #[test]
    fn slot_directory_defers_reclamation_while_reader_pinned() {
        let dir = SlotDirectory::<Arc<AtomicUsize>>::default();
        let dropped = Arc::new(AtomicUsize::new(0));
        let id = encode_handle(3, 7);
        dir.install(3, id, 42, Arc::clone(&dropped));

        let entry = dir.read(id).unwrap();
        assert_eq!(entry.owner.load(Ordering::Acquire), 42);

        let flag = Arc::clone(&dropped);
        let immediate = dir.take_or_defer(3, id, move |val| {
            assert!(Arc::ptr_eq(&val, &flag));
            flag.fetch_add(1, Ordering::Relaxed);
        });
        assert!(
            immediate.is_none(),
            "must defer while reader guard is active"
        );
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        // Existing pinned reference remains readable safely until guard drops.
        assert_eq!(entry.id, id);

        drop(entry);
        dir.drain_all();
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn slot_directory_concurrent_reads_and_close_never_uaf_or_aba() {
        let dir = Arc::new(SlotDirectory::<(u64, Arc<AtomicUsize>)>::default());
        let reclaimed = Arc::new(AtomicUsize::new(0));
        let active_ids: Vec<AtomicU64> = (0..16).map(|_| AtomicU64::new(0)).collect();
        let done = Arc::new(AtomicBool::new(false));
        let writers_done = Arc::new(AtomicUsize::new(0));

        std::thread::scope(|s| {
            for r in 0..4 {
                let dir = &dir;
                let active_ids = &active_ids;
                let done = &done;
                s.spawn(move || {
                    let mut idx = r;
                    while !done.load(Ordering::Acquire) {
                        let slot = idx % 16;
                        let id = active_ids[slot].load(Ordering::Acquire);
                        if id != 0 {
                            if let Some(entry) = dir.read(id) {
                                assert_eq!(entry.id, id);
                                assert_eq!(entry.value().0, id);
                            }
                        }
                        idx = idx.wrapping_add(1);
                    }
                });
            }

            for w in 0..2 {
                let dir = &dir;
                let active_ids = &active_ids;
                let reclaimed = &reclaimed;
                let done = &done;
                let writers_done = &writers_done;
                s.spawn(move || {
                    let mut gen = 1u64;
                    for round in 0..1000usize {
                        let slot = (w * 8) + (round % 8);
                        gen += 1;
                        let id = encode_handle(slot, gen);
                        dir.install(slot, id, w as u64, (id, Arc::clone(reclaimed)));
                        active_ids[slot].store(id, Ordering::Release);
                        std::thread::yield_now();
                        active_ids[slot].store(0, Ordering::Release);
                        let flag = Arc::clone(reclaimed);
                        if let Some((v_id, _)) = dir.take_or_defer(slot, id, move |(v_id, f)| {
                            assert_eq!(v_id, id);
                            f.fetch_add(1, Ordering::Relaxed);
                        }) {
                            assert_eq!(v_id, id);
                            flag.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    if writers_done.fetch_add(1, Ordering::AcqRel) + 1 == 2 {
                        done.store(true, Ordering::Release);
                    }
                });
            }
        });
        dir.drain_all();
        assert_eq!(reclaimed.load(Ordering::Relaxed), 2000);
    }

    #[test]
    fn paged_directory_supports_wait_free_slots_beyond_4096() {
        let dir = SlotDirectory::<u64>::default();
        for &slot in &[0usize, 1023, 1024, 4096, 10_000, MAX_SLOTS - 1] {
            let id = encode_handle(slot, (slot as u64) + 1);
            dir.install(slot, id, 1, slot as u64 * 7);
            assert_eq!(*dir.read(id).unwrap().value(), slot as u64 * 7);
            assert_eq!(*dir.clone_arc(id).unwrap().value(), slot as u64 * 7);
            let removed = dir.take_or_defer(slot, id, |_| {});
            assert_eq!(removed, Some(slot as u64 * 7));
            assert!(dir.read(id).is_none());
        }
    }
}
