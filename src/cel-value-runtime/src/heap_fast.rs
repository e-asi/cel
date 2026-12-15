//! Process-local native Heap snapshots. A header with the high reference-count
//! bit set has a private prefix and a typed payload. Wire Binary values retain
//! their ordinary allocation layout and can never select this representation.
use super::*;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    sync::{
        atomic::{AtomicPtr, AtomicU64, Ordering},
        Mutex, OnceLock,
    },
};

pub(super) const SNAPSHOT: u64 = 1 << 63;
const HEADER: usize = 24;

fn retained_header(header: u64) -> Option<u64> {
    let count = header & !SNAPSHOT;
    if count == 0 || count == !SNAPSHOT {
        return None;
    }
    Some(header + 1)
}

#[repr(C)]
struct Prefix {
    plan: &'static Plan,
    // Loaded by the generated release helper at header - sizeof(pointer).
    destroy: unsafe extern "C" fn(*mut u8),
}
#[cfg(target_pointer_width = "64")]
const _: () = assert!(
    size_of::<Prefix>() == 16
        && std::mem::offset_of!(Prefix, destroy) == 8
        && std::mem::offset_of!(Plan, digest) == 0
);
/// Each active child owns one reference. Containers whose elements own
/// references need their typed destructor when their last owner disappears.
struct Child {
    offset: usize,
    guards: Box<[(usize, u32, u8)]>,
    container: Option<Box<ValueShape>>,
}
impl Child {
    unsafe fn active(&self, data: *const u8) -> bool {
        self.guards.iter().all(|&(off, tag, width)| {
            if width == 4 { ptr::read_unaligned(data.add(off).cast::<u32>()) == tag }
            else { u32::from(*data.add(off)) == tag }
        })
    }

    fn collect(
        shape: &ValueShape,
        base: usize,
        guards: &mut Vec<(usize, u32, u8)>,
        children: &mut Vec<Self>,
    ) -> Result<()> {
        if !shape.contains_heap() {
            return Ok(());
        }
        match shape {
            ValueShape::HeapText
            | ValueShape::Atom
            | ValueShape::Binary
            | ValueShape::Vector(_)
            | ValueShape::Slice(_)
            | ValueShape::Map(_) => {
                let typed = matches!(
                    shape,
                    ValueShape::Vector(c) | ValueShape::Slice(c) | ValueShape::Map(c)
                        if c.contains_heap()
                );
                children.push(Child {
                    offset: base,
                    guards: guards.clone().into_boxed_slice(),
                    container: typed.then(|| Box::new(shape.clone())),
                });
            }
            ValueShape::Struct { fields, .. } => {
                for (i, (_, child)) in fields.iter().enumerate() {
                    let (off, _) = shape.field_slot(i).map_err(|_| ())?;
                    Self::collect(child, base + off, guards, children)?;
                }
            }
            ValueShape::Array(child, len) => {
                let stride = child.layout().map_err(|_| ())?.size;
                for i in 0..*len {
                    Self::collect(child, base + i * stride, guards, children)?;
                }
            }
            ValueShape::Enum { .. } | ValueShape::Result(_, _) | ValueShape::Option(_) => {
                let tag_width = shape.tag_size() as u8;
                let mut variant = |v| -> Result<()> {
                    let slot = shape.variant_slot(v).map_err(|_| ())?;
                    if let (Some(payload), Some(offset)) = (slot.payload, slot.payload_offset) {
                        guards.push((base, slot.tag, tag_width));
                        Self::collect(payload, base + offset, guards, children)?;
                        guards.pop();
                    }
                    Ok(())
                };
                match shape {
                    ValueShape::Enum { variants, .. } => {
                        for i in 0..variants.len() {
                            variant(SumVariant::Named(i as u32))?;
                        }
                    }
                    ValueShape::Option(_) => variant(SumVariant::Some)?,
                    _ => {
                        variant(SumVariant::Ok)?;
                        variant(SumVariant::Err)?;
                    }
                }
            }
            _ => return Err(()),
        }
        Ok(())
    }
}

#[repr(C)]
pub(super) struct Plan {
    // LLVM compares this digest when unboxing a local snapshot.
    digest: [u8; 16],
    operation: u8,
    size: usize,
    tag: u8,
    offset: usize,
    out_size: usize,
    shape: ValueShape,
    children: Vec<Child>,
    allocation: Allocation,
}
impl Plan {
    unsafe fn retain(&self, data: *const u8) {
        for child in &self.children {
            if child.active(data) {
                let pointer = ptr::read_unaligned(data.add(child.offset).cast::<*mut u64>());
                if !pointer.is_null() && !is_vm_cell_handle_ptr(pointer.cast()) {
                    // An invalid retain is fatal, just like LLVM's heap.retain.
                    // Continuing would publish a child without owning a reference.
                    AtomicU64::from_ptr(pointer)
                        .try_update(Ordering::AcqRel, Ordering::Acquire, retained_header)
                        .unwrap_or_else(|_| std::process::abort());
                }
            }
        }
    }
}

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("CEL_HEAP_FAST").map_or(true, |v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "off" | "false" | "no"
            )
        })
    }) && !meter::is_active()
}

// Plans contain only immutable layout data. Their lifetime covers every node
// and compiled code image. Caller-provided name addresses are never cache keys.
const MAX_CACHED_PLANS: usize = 4096;

pub(super) unsafe fn resolve(name: *const u8, len: usize) -> Option<&'static Plan> {
    static PLANS: OnceLock<Mutex<HashMap<String, &'static Plan>>> = OnceLock::new();
    if name.is_null() || len > heap_codec::MAX_SCHEMA * 2 + 64 {
        return None;
    }
    let name = std::str::from_utf8(slice::from_raw_parts(name, len)).ok()?;
    if !(name.starts_with("__cel_heap_wire_pack_")
        || name.starts_with("__cel_heap_wire_unpack_"))
    {
        return None;
    }
    let mut plans = PLANS.get_or_init(Default::default).lock().ok()?;
    if let Some(&p) = plans.get(name) {
        return Some(p);
    }
    if plans.len() >= MAX_CACHED_PLANS {
        return None;
    }
    let prepared = heap_codec::Prepared::new(name).ok()?;
    let shape = prepared.shape();
    if prepared.operation_code() > 1 || celc_mir::owned_boundary::contains_carrier(shape) {
        return None;
    }
    let size = shape.layout().ok()?.size;
    if size == 0 || size > max_work() {
        return None;
    }
    let result = prepared.result_shape()?;
    let slot = result.variant_slot(SumVariant::Ok).ok()?;
    let mut children = Vec::new();
    Child::collect(shape, 0, &mut Vec::new(), &mut children).ok()?;
    let plan = Plan {
        digest: *prepared.digest(),
        operation: prepared.operation_code(),
        size,
        tag: slot.tag as u8,
        offset: slot.payload_offset?,
        out_size: result.layout().ok()?.size,
        children,
        shape: shape.clone(),
        allocation: Allocation::for_payload(size),
    };
    let plan = Box::leak(Box::new(plan));
    plans.insert(name.to_owned(), plan);
    Some(plan)
}

unsafe fn plan_of(blob: *const u8) -> &'static Plan {
    (*blob.cast::<Prefix>().sub(1)).plan
}

// Reuse empty small blocks across successive lists. Each class holds at most
// 16 KiB per thread. Large blocks and overflow go straight back to malloc.
const CLASSES: [usize; 4] = [64, 128, 256, 512];
#[derive(Clone, Copy)]
struct Allocation {
    bytes: usize,
    bin: Option<usize>,
}
#[derive(Clone, Copy, Default)]
struct Bin {
    head: *mut c_void,
    count: usize,
}
#[derive(Default)]
struct NodeCache([Bin; CLASSES.len()]);
impl Bin {
    unsafe fn pop(&mut self) -> *mut c_void {
        let block = self.head;
        if !block.is_null() {
            self.head = block.cast::<*mut c_void>().read();
            self.count -= 1;
        }
        block
    }
}
impl Drop for NodeCache {
    fn drop(&mut self) {
        for bin in &mut self.0 {
            while bin.count != 0 {
                unsafe {
                    system_free(bin.pop());
                }
            }
        }
    }
}
thread_local! {static CACHE:RefCell<NodeCache>=RefCell::new(NodeCache::default());}
impl Allocation {
    fn for_payload(size: usize) -> Self {
        let bytes = size_of::<Prefix>() + HEADER + size;
        let bin = CLASSES.iter().position(|&bound| bytes <= bound);
        Self {
            bytes: bin.map_or(bytes, |i| CLASSES[i]),
            bin,
        }
    }
    unsafe fn take(self) -> *mut c_void {
        if let Some(i) = self.bin {
            let p = CACHE
                .try_with(|cache| cache.borrow_mut().0[i].pop())
                .unwrap_or(ptr::null_mut());
            if !p.is_null() {
                return p;
            }
        }
        system_malloc(self.bytes)
    }
    unsafe fn put(self, p: *mut c_void) {
        if let Some(i) = self.bin {
            let stored = CACHE
                .try_with(|cache| {
                    let bin = &mut cache.borrow_mut().0[i];
                    if bin.count >= 16 * 1024 / self.bytes {
                        return false;
                    }
                    p.cast::<*mut c_void>().write(bin.head);
                    bin.head = p;
                    bin.count += 1;
                    true
                })
                .unwrap_or(false);
            if stored {
                return;
            }
        }
        system_free(p);
    }
}

unsafe fn alloc(plan: &'static Plan) -> *mut u8 {
    let prefix = plan.allocation.take().cast::<Prefix>();
    if prefix.is_null() {
        return ptr::null_mut();
    }
    prefix.write(Prefix { plan, destroy });
    let blob = prefix.add(1).cast::<u8>();
    blob.cast::<u64>().write(SNAPSHOT | 1);
    blob.add(8).cast::<u64>().write(plan.size as u64);
    blob.add(16).cast::<u64>().write(plan.size as u64);
    blob
}

/// The compiler provides a zero-initialized, pointer-aligned atomic site per
/// static pack intrinsic. A null result selects its checked general codec.
/// # Safety
/// The site and name belong to the same CodeImage and identify one immutable
/// pack intrinsic. The caller initializes and retains the payload immediately.
#[no_mangle]
pub unsafe extern "C" fn cel_heap_alloc_site_v1(
    site: &AtomicPtr<Plan>,
    name: *const u8,
    len: usize,
) -> *mut u8 {
    if !enabled() {
        return ptr::null_mut();
    }
    let cached = site.load(Ordering::Acquire);
    let plan = if let Some(p) = cached.as_ref() {
        p
    } else {
        let Some(p) = resolve(name, len) else {
            return ptr::null_mut();
        };
        if p.operation != 0 {
            return ptr::null_mut();
        }
        site.store(ptr::from_ref(p).cast_mut(), Ordering::Release);
        p
    };
    alloc(plan)
}

#[no_mangle]
pub extern "C" fn cel_heap_snapshot_enabled_v1() -> bool {
    enabled()
}

// Final snapshots form their own allocation-free worklist. When a child loses
// its last owner during destruction it is queued, even through a Vec or Map.
thread_local! {
    static PENDING: Cell<*mut u8> = const { Cell::new(ptr::null_mut()) };
    static DRAINING: Cell<bool> = const { Cell::new(false) };
}

#[inline]
unsafe fn enqueue_snapshot(head: &Cell<*mut u8>, node: *mut u8) {
    node.cast::<*mut u8>().write(head.replace(node));
}

pub(super) unsafe extern "C" fn destroy(blob: *mut u8) {
    PENDING.with(|head| {
        enqueue_snapshot(head, blob);
        DRAINING.with(|draining| {
            if draining.replace(true) {
                return;
            }
            struct DrainGuard<'a>(&'a Cell<bool>);
            impl Drop for DrainGuard<'_> {
                fn drop(&mut self) {
                    self.0.set(false);
                }
            }
            let _guard = DrainGuard(draining);
            while !head.get().is_null() {
                let node = head.get();
                head.set(node.cast::<*mut u8>().read());
                let plan = plan_of(node);
                let data = node.add(HEADER);
                for child in &plan.children {
                    if child.active(data) {
                        let source = data.add(child.offset);
                        if let Some(shape) = child.container.as_deref() {
                            native::release(shape, source);
                        } else {
                            // We already own the worklist. A direct child
                            // needs neither another TLS lookup nor re-entry.
                            let pointer = source.cast::<*mut u8>().read_unaligned();
                            match native::release_heap_ref(pointer) {
                                Some(native::LastHeapOwner::Snapshot) => enqueue_snapshot(head, pointer),
                                Some(native::LastHeapOwner::Plain) => super::free(pointer.cast()),
                                None => {}
                            }
                        }
                    }
                }
                plan.allocation.put(node.cast::<Prefix>().sub(1).cast());
            }
        })
    })
}

pub(super) unsafe fn materialize(blob: *const u8, budget: &mut Budget) -> Result<Vec<u8>> {
    let plan = plan_of(blob);
    let value = decode(&plan.shape, blob.add(HEADER), budget)?;
    celc_mir::value_wire::encode_digested(&plan.shape, &plan.digest, &value).map_err(|_| ())
}

pub(super) unsafe fn execute(plan: &'static Plan, input: *const u8, output: *mut u8) -> Result<()> {
    if plan.operation == 0 {
        let blob = alloc(plan);
        if blob.is_null() {
            return Err(());
        }
        ptr::copy_nonoverlapping(input, blob.add(HEADER), plan.size);
        plan.retain(input);
        ptr::write_bytes(output, 0, plan.out_size);
        ptr::write_unaligned(output.add(plan.offset).cast::<*mut u8>(), blob);
    } else {
        let blob = ptr::read_unaligned(input.cast::<*const u8>());
        if blob.is_null()
            || is_vm_cell_handle_ptr(blob)
            || crate::load_refs(blob).map_or(true, |r| r & SNAPSHOT == 0)
            || plan_of(blob).digest != plan.digest
        {
            return Err(());
        }
        ptr::write_bytes(output, 0, plan.out_size);
        let dst = output.add(plan.offset);
        ptr::copy_nonoverlapping(blob.add(HEADER), dst, plan.size);
        plan.retain(dst);
    }
    *output = plan.tag;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn prepared(shape: &ValueShape, unpack: bool) -> &'static Plan {
        let name = heap_codec::name(shape, unpack).unwrap();
        unsafe { resolve(name.as_ptr(), name.len()).unwrap() }
    }
    unsafe fn boxed(plan: &'static Plan, value: *const u8) -> *mut u8 {
        let mut out = [0u64; 2];
        execute(plan, value, out.as_mut_ptr().cast()).unwrap();
        assert_eq!(out[0], 0);
        out[1] as *mut u8
    }
    unsafe fn drop_binary(p: &*mut u8) {
        native::release(&ValueShape::Binary, ptr::from_ref(p).cast())
    }

    #[test]
    fn retain_preserves_the_snapshot_tag_and_rejects_zero_and_overflow() {
        let max_count = !SNAPSHOT;
        for tag in [0, SNAPSHOT] {
            assert_eq!(retained_header(tag), None);
            assert_eq!(retained_header(tag | 1), Some(tag | 2));
            assert_eq!(
                retained_header(tag | (max_count - 1)),
                Some(tag | max_count)
            );
            assert_eq!(retained_header(tag | max_count), None);
        }
    }

    #[test]
    fn shared_branches_and_deep_snapshot_chains_release_their_last_child_iteratively() {
        unsafe {
            let leaf = boxed(
                prepared(&ValueShape::U64, false),
                ptr::from_ref(&42u64).cast(),
            );
            let link = prepared(&ValueShape::Binary, false);
            let mut head = boxed(link, ptr::from_ref(&leaf).cast());
            for _ in 0..30_000 {
                let next = boxed(link, ptr::from_ref(&head).cast());
                drop_binary(&head);
                head = next;
            }
            let pair = ValueShape::Struct {
                name: "Pair".into(),
                fields: vec![
                    ("a".into(), ValueShape::Binary),
                    ("b".into(), ValueShape::Binary),
                ],
            };
            let root = boxed(prepared(&pair, false), [head, head].as_ptr().cast());
            assert_eq!(head.cast::<u64>().read(), SNAPSHOT | 3);
            drop_binary(&head);
            assert_eq!(leaf.cast::<u64>().read(), SNAPSHOT | 2);
            drop_binary(&root);
            assert_eq!(leaf.cast::<u64>().read(), SNAPSHOT | 1);
            drop_binary(&leaf);
            CACHE.with(|c| {
                assert!(c
                    .borrow()
                    .0
                    .iter()
                    .zip(CLASSES)
                    .all(|(bin, size)| bin.count * size <= 16 * 1024))
            });
        }
    }

    #[test]
    fn a_snapshot_owns_the_active_vector_and_its_strings_until_the_last_reference() {
        unsafe {
            let vec_shape = ValueShape::Vector(Box::new(ValueShape::HeapText));
            let wrapped = ValueShape::Option(Box::new(ValueShape::Result(
                Box::new(vec_shape.clone()),
                Box::new(ValueShape::HeapText),
            )));
            let value = Value::Some(Box::new(Value::Ok(Box::new(Value::Vector {
                elements: vec![Value::Text("live".into())].into(),
                capacity: 1,
            }))));
            let input = native::Buffer::encode(wrapped.clone(), &value).unwrap();
            let some = wrapped.variant_slot(SumVariant::Some).unwrap();
            let inner = some.payload.unwrap();
            let off = some.payload_offset.unwrap()
                + inner
                    .variant_slot(SumVariant::Ok)
                    .unwrap()
                    .payload_offset
                    .unwrap();
            let vector = input.as_ptr().add(off).cast::<*mut u8>().read_unaligned();
            let text = vector.add(24).cast::<*mut u64>().read_unaligned();
            text.write(text.read() + 1); // Keep a witness to the last vector's child.
            let handle = boxed(prepared(&wrapped, false), input.as_ptr());
            drop(input);
            assert_eq!(vector.cast::<u64>().read(), 1);
            let plan = prepared(&wrapped, true);
            let mut out = native::Buffer::empty(
                heap_codec::Prepared::new(&heap_codec::name(&wrapped, true).unwrap())
                    .unwrap()
                    .result_shape()
                    .unwrap()
                    .clone(),
            )
            .unwrap();
            execute(plan, ptr::from_ref(&handle).cast(), out.as_mut_ptr()).unwrap();
            assert_eq!(out.accept().unwrap(), Value::Ok(Box::new(value)));
            drop_binary(&handle);
            assert_eq!(vector.cast::<u64>().read(), 1);
            drop(out);
            assert_eq!(text.read(), 1);
            native::release(&ValueShape::HeapText, ptr::from_ref(&text).cast());
        }
    }

    #[test]
    fn active_meter_bypasses_cached_sites_and_charges_for_portable_unpack() {
        unsafe {
            unsafe extern "C" fn charge(ctx: *mut c_void, n: u64) -> u32 {
                *ctx.cast::<u64>() += n;
                0
            }
            unsafe extern "C" fn emit(_: *mut c_void, _: *const u8, _: u64) -> u32 {
                0
            }
            let pack = prepared(&ValueShape::U64, false);
            let local = boxed(pack, ptr::from_ref(&19u64).cast());
            let input = ptr::from_ref(&local).cast();
            let name = heap_codec::name(&ValueShape::U64, true).unwrap();
            let site = AtomicPtr::new(ptr::from_ref(pack).cast_mut());
            let mut fuel = 0u64;
            let mut peak = 0;
            let mut out = [0u64; 2];
            assert_eq!(
                meter::cel_native_begin_v2(
                    charge,
                    emit,
                    ptr::from_mut(&mut fuel).cast(),
                    max_work() as u64,
                    0,
                    64
                ),
                0
            );
            let enabled = cel_heap_snapshot_enabled_v1();
            let allocation = cel_heap_alloc_site_v1(&site, ptr::null(), 0);
            let status = cel_heap_codec_v1(
                name.as_ptr(),
                name.len(),
                1,
                &input,
                out.as_mut_ptr().cast(),
            );
            let end = meter::cel_native_end_v1(1, &mut peak);
            drop_binary(&local);
            assert!(!enabled && allocation.is_null());
            assert_eq!((status, end, out), (0, 0, [0, 19]));
            assert!(fuel > 0 && peak > 0);
        }
    }

    #[test]
    fn ordinary_binary_with_a_snapshot_like_prefix_roundtrips_verbatim() {
        let v = Value::Bytes([b"CELFAST1".as_slice(), &[0; 32]].concat().into());
        let mut b = native::Buffer::encode(ValueShape::Binary, &v).unwrap();
        assert_eq!(unsafe { b.accept() }.unwrap(), v);
    }
}
