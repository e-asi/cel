//! 64-byte `#[repr(C, align(8))] Envelope` supporting zero-heap inline scalars (`<= 40B`),
//! zero-heap inline managed values with in-place destructor (`<= 32B`, e.g. `String`, `SharedBytes`,
//! `ExitReason`), and boxed large payloads (`> 32B` managed / `> 40B` `Copy`).

use crate::pid::{ExitReason, MonitorRef, Pid};
use std::any::TypeId;
use std::mem::{align_of, needs_drop, size_of, ManuallyDrop};
use std::ptr;

/// Hardware jump-table tag for unified mailbox dispatch (`0..=6`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvelopeKind {
    GenCall = 0,
    GenCast = 1,
    UserInfo = 2,
    SysExit = 3,
    SysDown = 4,
    SysControl = 5,
    GenReply = 6,
}

impl EnvelopeKind {
    #[inline(always)]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::GenCall),
            1 => Some(Self::GenCast),
            2 => Some(Self::UserInfo),
            3 => Some(Self::SysExit),
            4 => Some(Self::SysDown),
            5 => Some(Self::SysControl),
            6 => Some(Self::GenReply),
            _ => None,
        }
    }

    /// System control & fault-propagation signals exempt from `max_mailbox_len` overflow rejection.
    #[inline(always)]
    pub const fn is_system_signal(self) -> bool {
        matches!(self, Self::SysExit | Self::SysDown | Self::SysControl)
    }
}

const INLINE_COPY_MAX: usize = 40;
const INLINE_MANAGED_MAX: usize = 32;
pub const TAG_INLINE_WORDS56: u8 = 0xFC;
pub const TAG_INLINE_TAGGED64: u8 = 0xFD;
const TAG_INLINE_MANAGED: u8 = 0xFE;
const TAG_HEAP_BOXED: u8 = 0xFF;

type InlineDropFn = unsafe fn(*mut u8);
type BoxDropFn = unsafe fn(*mut u8);

/// Stable 32-bit runtime type tag derived from Rust `TypeId` (or Cel schema fingerprint).
#[inline(always)]
pub fn type_tag_of<T: 'static>() -> u32 {
    use std::hash::{Hash, Hasher};
    let mut h = rustc_hash::FxHasher::default();
    TypeId::of::<T>().hash(&mut h);
    let v = h.finish();
    let folded = (v as u32) ^ ((v >> 32) as u32);
    if folded == 0 { 1 } else { folded }
}

unsafe fn drop_inline_in_place<T>(ptr: *mut u8) {
    // SAFETY: `ptr` points to an initialized `T` aligned to `<= 8` inside `payload[0..32]`.
    unsafe { ptr::drop_in_place(ptr.cast::<T>()) };
}

unsafe fn drop_heap_box<T>(ptr: *mut u8) {
    // SAFETY: `ptr` was created via `Box::into_raw(Box::new(val))`.
    unsafe { drop(Box::from_raw(ptr.cast::<T>())) };
}

/// 64-byte compact message envelope (`align(8)` so embedding inside `80B MsgNode`
/// and `96B WheelNode<BizTimer>` incurs zero 64-byte alignment padding bloat).
#[repr(C, align(8))]
pub struct Envelope {
    pub kind: u8,
    pub inline_len: u8,
    pub variant_tag: u16,
    pub type_tag_id: u32,
    pub sender_or_mref: u64,
    pub reply_token: u64,
    pub payload: [u8; 40],
}

const _: () = assert!(size_of::<Envelope>() == 64);
const _: () = assert!(align_of::<Envelope>() == 8);

impl std::fmt::Debug for Envelope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Envelope")
            .field("kind", &self.kind)
            .field("inline_len", &self.inline_len)
            .field("variant_tag", &self.variant_tag)
            .field("type_tag_id", &self.type_tag_id)
            .field("sender_or_mref", &self.sender_or_mref)
            .field("reply_token", &self.reply_token)
            .finish()
    }
}

// SAFETY: `Envelope` can only be constructed from `T: Send + 'static`.
unsafe impl Send for Envelope {}

impl Drop for Envelope {
    #[inline]
    fn drop(&mut self) {
        match self.inline_len {
            TAG_INLINE_MANAGED => {
                let mut raw_fn = [0u8; 8];
                raw_fn.copy_from_slice(&self.payload[32..40]);
                let drop_fn: InlineDropFn = unsafe { std::mem::transmute(raw_fn) };
                unsafe { drop_fn(self.payload.as_mut_ptr()) };
                self.inline_len = 0;
            }
            TAG_HEAP_BOXED => {
                let mut raw_ptr = [0u8; 8];
                let mut raw_fn = [0u8; 8];
                raw_ptr.copy_from_slice(&self.payload[0..8]);
                raw_fn.copy_from_slice(&self.payload[8..16]);
                let ptr = usize::from_ne_bytes(raw_ptr) as *mut u8;
                let drop_fn: BoxDropFn = unsafe { std::mem::transmute(raw_fn) };
                if !ptr.is_null() {
                    unsafe { drop_fn(ptr) };
                }
                self.inline_len = 0;
            }
            _ => {}
        }
    }
}

impl Envelope {
    /// Construct an envelope from any `T: Send + 'static` with automatic zero-heap inline
    /// placement whenever `T` fits (`<= 40B` trivial-drop or `<= 32B` managed with `align <= 8`).
    #[inline]
    pub fn new_typed<T: Send + 'static>(
        kind: EnvelopeKind,
        variant_tag: u16,
        sender_or_mref: u64,
        reply_token: u64,
        value: T,
    ) -> Self {
        Self::with_custom_tag(
            kind,
            variant_tag,
            type_tag_of::<T>(),
            sender_or_mref,
            reply_token,
            value,
        )
    }

    #[inline]
    pub fn with_custom_tag<T: Send + 'static>(
        kind: EnvelopeKind,
        variant_tag: u16,
        type_tag_id: u32,
        sender_or_mref: u64,
        reply_token: u64,
        value: T,
    ) -> Self {
        let mut payload = [0u8; 40];
        let inline_len = if !needs_drop::<T>()
            && size_of::<T>() <= INLINE_COPY_MAX
            && align_of::<T>() <= 8
        {
            let sz = size_of::<T>();
            if sz > 0 {
                unsafe {
                    ptr::copy_nonoverlapping(
                        (&raw const value).cast::<u8>(),
                        payload.as_mut_ptr(),
                        sz,
                    );
                }
            }
            std::mem::forget(value);
            sz as u8
        } else if size_of::<T>() <= INLINE_MANAGED_MAX && align_of::<T>() <= 8 {
            let val = ManuallyDrop::new(value);
            let sz = size_of::<T>();
            if sz > 0 {
                unsafe {
                    ptr::copy_nonoverlapping(
                        (&raw const *val).cast::<u8>(),
                        payload.as_mut_ptr(),
                        sz,
                    );
                }
            }
            let drop_fn: InlineDropFn = drop_inline_in_place::<T>;
            let raw_fn: [u8; 8] = unsafe { std::mem::transmute(drop_fn) };
            payload[32..40].copy_from_slice(&raw_fn);
            TAG_INLINE_MANAGED
        } else {
            let ptr = Box::into_raw(Box::new(value)).cast::<u8>();
            let drop_fn: BoxDropFn = drop_heap_box::<T>;
            payload[0..8].copy_from_slice(&(ptr as usize).to_ne_bytes());
            let raw_fn: [u8; 8] = unsafe { std::mem::transmute(drop_fn) };
            payload[8..16].copy_from_slice(&raw_fn);
            let kib = size_of::<T>().div_ceil(1024).clamp(1, u32::MAX as usize) as u32;
            payload[16..20].copy_from_slice(&kib.to_ne_bytes());
            TAG_HEAP_BOXED
        };

        Self {
            kind: kind as u8,
            inline_len,
            variant_tag,
            type_tag_id,
            sender_or_mref,
            reply_token,
            payload,
        }
    }

    #[inline(always)]
    pub fn envelope_kind(&self) -> Option<EnvelopeKind> {
        EnvelopeKind::from_u8(self.kind)
    }

    #[inline(always)]
    pub fn is_system_signal(&self) -> bool {
        self.envelope_kind().is_some_and(EnvelopeKind::is_system_signal)
    }

    /// Out-of-line heap KiB hint (`0` for `<= 40B` inline payloads so fast messages touch only Line 0).
    #[inline(always)]
    pub fn boxed_kib_hint(&self) -> u32 {
        if self.inline_len == TAG_HEAP_BOXED {
            let mut raw = [0u8; 4];
            raw.copy_from_slice(&self.payload[16..20]);
            u32::from_ne_bytes(raw).max(1)
        } else {
            0
        }
    }

    /// Borrow payload as `&T` without consuming the envelope (used during selective `receive`
    /// pattern & guard inspection before deciding whether to splice the `MsgNode` out of the mailbox).
    #[inline]
    pub fn peek<T: 'static>(&self) -> Option<&T> {
        if self.type_tag_id != type_tag_of::<T>() {
            return None;
        }
        unsafe { Some(self.peek_unchecked::<T>()) }
    }

    #[inline]
    pub fn peek_with_tag<T: 'static>(&self, expected_tag: u32) -> Option<&T> {
        if self.type_tag_id != expected_tag {
            return None;
        }
        unsafe { Some(self.peek_unchecked::<T>()) }
    }

    #[inline]
    pub fn try_take_with_tag<T: 'static>(self, expected_tag: u32) -> Result<T, Self> {
        if self.type_tag_id != expected_tag {
            return Err(self);
        }
        Ok(unsafe { self.take_unchecked::<T>() })
    }

    /// Borrow payload assuming caller already verified `type_tag_id` / static `Pid<M>` contract.
    ///
    /// # Safety
    /// The envelope must currently store an initialized `T`.
    #[inline(always)]
    pub unsafe fn peek_unchecked<T>(&self) -> &T {
        match self.inline_len {
            TAG_HEAP_BOXED => {
                let mut raw_ptr = [0u8; 8];
                raw_ptr.copy_from_slice(&self.payload[0..8]);
                let ptr = usize::from_ne_bytes(raw_ptr) as *const T;
                unsafe { &*ptr }
            }
            _ => unsafe { &*self.payload.as_ptr().cast::<T>() },
        }
    }

    /// Move `T` out of the envelope in O(1) when matched by `receive` or `gen_server` loop.
    #[inline]
    pub fn try_take<T: 'static>(self) -> Result<T, Self> {
        if self.type_tag_id != type_tag_of::<T>() {
            return Err(self);
        }
        Ok(unsafe { self.take_unchecked::<T>() })
    }

    /// Move `T` out without re-checking `type_tag_id`.
    ///
    /// # Safety
    /// The envelope must have been constructed with `T`.
    #[inline(always)]
    pub unsafe fn take_unchecked<T>(mut self) -> T {
        let mode = self.inline_len;
        // Disarm `Drop` before moving ownership out.
        self.inline_len = 0;
        match mode {
            TAG_HEAP_BOXED => {
                let mut raw_ptr = [0u8; 8];
                raw_ptr.copy_from_slice(&self.payload[0..8]);
                let ptr = usize::from_ne_bytes(raw_ptr) as *mut T;
                unsafe { *Box::from_raw(ptr) }
            }
            _ => unsafe { ptr::read(self.payload.as_ptr().cast::<T>()) },
        }
    }

    /// System `EXIT` signal envelope (`Info::Exit(from, reason)`).
    #[inline]
    pub fn sys_exit(from: Pid, reason: ExitReason) -> Self {
        Self::new_typed(EnvelopeKind::SysExit, 0, from.raw(), 0, reason)
    }

    /// System `DOWN` monitor notification envelope (`Info::Down(mref, dead_pid, reason)`).
    #[inline]
    pub fn sys_down(mref: MonitorRef, dead_pid: Pid, reason: ExitReason) -> Self {
        Self::new_typed(
            EnvelopeKind::SysDown,
            0,
            mref.raw(),
            dead_pid.raw(),
            reason,
        )
    }

    /// System supervisor `'shutdown'` intercept envelope.
    #[inline]
    pub fn sys_parent_shutdown(parent: Pid, reason: ExitReason) -> Self {
        Self::new_typed(EnvelopeKind::SysControl, 1, parent.raw(), 0, reason)
    }

    /// Pack up to 7 arbitrary 64-bit words (or 8 words when `words[0] <= 0x0FFF` and `slot_len <= 15`)
    /// directly inside the 64-byte `UserInfo` envelope (`sender_or_mref`, `reply_token`, `payload[0..40]`,
    /// and `variant_tag`) with zero heap allocation and a no-op `Drop`.
    #[inline(always)]
    pub fn try_user_info_small_words(
        type_tag_id: u32,
        slot_len: u8,
        active_len: u8,
        words: &[u64],
    ) -> Option<Self> {
        let aw = active_len as usize;
        if words.len() < aw {
            return None;
        }
        if aw <= 7 {
            let mut payload = [0u8; 40];
            let s0 = if aw >= 1 { words[0] } else { 0 };
            let s1 = if aw >= 2 { words[1] } else { 0 };
            if aw > 2 {
                let rem = aw - 2;
                unsafe {
                    ptr::copy_nonoverlapping(
                        words.as_ptr().add(2).cast::<u8>(),
                        payload.as_mut_ptr(),
                        rem * 8,
                    );
                }
            }
            return Some(Self {
                kind: EnvelopeKind::UserInfo as u8,
                inline_len: TAG_INLINE_WORDS56,
                variant_tag: (slot_len as u16) | ((active_len as u16) << 8),
                type_tag_id,
                sender_or_mref: s0,
                reply_token: s1,
                payload,
            });
        }
        if aw == 8 && words[0] <= 0x0FFF && slot_len <= 15 {
            let mut payload = [0u8; 40];
            unsafe {
                ptr::copy_nonoverlapping(
                    words.as_ptr().add(3).cast::<u8>(),
                    payload.as_mut_ptr(),
                    40,
                );
            }
            return Some(Self {
                kind: EnvelopeKind::UserInfo as u8,
                inline_len: TAG_INLINE_TAGGED64,
                variant_tag: (words[0] as u16) | ((slot_len as u16) << 12),
                type_tag_id,
                sender_or_mref: words[1],
                reply_token: words[2],
                payload,
            });
        }
        None
    }

    #[inline(always)]
    pub fn try_read_small_words(&self, out: &mut [u64; 12]) -> Option<(u8, u8)> {
        match self.inline_len {
            TAG_INLINE_WORDS56 => {
                let slot_len = (self.variant_tag & 0xFF) as u8;
                let active_len = (self.variant_tag >> 8) as u8;
                let aw = (active_len as usize).min(7);
                if aw >= 1 {
                    out[0] = self.sender_or_mref;
                }
                if aw >= 2 {
                    out[1] = self.reply_token;
                }
                if aw > 2 {
                    unsafe {
                        ptr::copy_nonoverlapping(
                            self.payload.as_ptr(),
                            out.as_mut_ptr().add(2).cast::<u8>(),
                            (aw - 2) * 8,
                        );
                    }
                }
                Some((slot_len, active_len))
            }
            TAG_INLINE_TAGGED64 => {
                let word0 = u64::from(self.variant_tag & 0x0FFF);
                let slot_len = (self.variant_tag >> 12) as u8;
                out[0] = word0;
                out[1] = self.sender_or_mref;
                out[2] = self.reply_token;
                unsafe {
                    ptr::copy_nonoverlapping(
                        self.payload.as_ptr(),
                        out.as_mut_ptr().add(3).cast::<u8>(),
                        40,
                    );
                }
                Some((slot_len, 8))
            }
            _ => None,
        }
    }

    /// User unstructured message (`target ! msg`).
    #[inline]
    pub fn user_info<T: Send + 'static>(sender: Pid, msg: T) -> Self {
        Self::new_typed(EnvelopeKind::UserInfo, 0, sender.raw(), 0, msg)
    }

    /// Typed `gen_server:cast` envelope.
    #[inline]
    pub fn gen_cast<T: Send + 'static>(variant_tag: u16, msg: T) -> Self {
        Self::new_typed(EnvelopeKind::GenCast, variant_tag, 0, 0, msg)
    }

    /// Typed `gen_server:call` request envelope (`reply_token` carries `[caller_gen:28 | seq:34]`).
    #[inline]
    pub fn gen_call<T: Send + 'static>(
        caller: Pid,
        reply_token: u64,
        variant_tag: u16,
        req: T,
    ) -> Self {
        Self::new_typed(
            EnvelopeKind::GenCall,
            variant_tag,
            caller.raw(),
            reply_token,
            req,
        )
    }

    /// Fallback `gen_server` reply envelope for large (`> 24B`) return payloads.
    #[inline]
    pub fn gen_reply<R: Send + 'static>(reply_token: u64, resp: R) -> Self {
        Self::new_typed(EnvelopeKind::GenReply, 0, 0, reply_token, resp)
    }
}
