//! Guest ABI adapter (#40: thread-local reusable output buffers eliminating per-turn 8 KiB
//! allocation and zero-initialization overhead).
use std::cell::RefCell;
use std::sync::Arc;
use cel_abi::{ActorHandle, ByteSpan, GuestStatus, MutableByteSpan};
use cel_app::{GuestError, GuestProgram};
use cel_code_lifetime::CodeImage;
use cel_loader::NativeCode;
use cel_runtime::ActorId;
use cel_schema::{decode, encode, Schema, Value};

const INITIAL_BUFFER_BYTES: usize = 4096;
const MAX_TLS_RETAIN_BYTES: usize = 64 * 1024;

struct ScratchPair {
    state_buf: Vec<u8>,
    reply_buf: Vec<u8>,
}

thread_local! {
    static NATIVE_SCRATCH: RefCell<Option<ScratchPair>> = const { RefCell::new(None) };
}

#[inline]
fn ensure_len_unzeroed(buf: &mut Vec<u8>, required: usize) {
    if buf.len() < required {
        buf.resize(required, 0);
    }
}

fn span(v: &[u8]) -> ByteSpan {
    ByteSpan {
        ptr: v.as_ptr(),
        len: v.len(),
    }
}

fn output(v: &mut [u8]) -> MutableByteSpan {
    MutableByteSpan {
        ptr: v.as_mut_ptr(),
        capacity: v.len(),
        written: 0,
    }
}

fn next_capacity(current: usize, requested: usize) -> Result<usize, GuestError> {
    let doubled = current.saturating_mul(2);
    let next = requested.max(doubled);
    if next == 0 {
        return Err(GuestError::Rejected);
    }
    Ok(next)
}

struct ScratchLease(Option<ScratchPair>);

impl ScratchLease {
    fn acquire() -> Self {
        let pair = NATIVE_SCRATCH
            .try_with(|cell| cell.borrow_mut().take())
            .ok()
            .flatten()
            .unwrap_or_else(|| ScratchPair {
                state_buf: vec![0u8; INITIAL_BUFFER_BYTES],
                reply_buf: vec![0u8; INITIAL_BUFFER_BYTES],
            });
        Self(Some(pair))
    }
}

impl Drop for ScratchLease {
    fn drop(&mut self) {
        if let Some(mut pair) = self.0.take() {
            if pair.state_buf.capacity() > MAX_TLS_RETAIN_BYTES {
                pair.state_buf = vec![0u8; INITIAL_BUFFER_BYTES];
            }
            if pair.reply_buf.capacity() > MAX_TLS_RETAIN_BYTES {
                pair.reply_buf = vec![0u8; INITIAL_BUFFER_BYTES];
            }
            let _ = NATIVE_SCRATCH.try_with(|cell| {
                let mut slot = cell.borrow_mut();
                if slot.is_none() {
                    *slot = Some(pair);
                }
            });
        }
    }
}

fn execute(
    image: &CodeImage,
    actor: Option<ActorId>,
    state: &Value,
    message: Option<&Value>,
    migrate: bool,
) -> Result<(Value, Option<Value>), GuestError> {
    let native = image.resource::<NativeCode>().ok_or(GuestError::Version)?;
    let state_bytes = encode(state)?;
    let message_bytes = message.map(encode).transpose()?.unwrap_or_default();
    let mut state_capacity = INITIAL_BUFFER_BYTES;
    let mut reply_capacity = INITIAL_BUFFER_BYTES;
    let mut lease = ScratchLease::acquire();
    let scratch = lease.0.as_mut().expect("active scratch");

    for _ in 0..4 {
        ensure_len_unzeroed(&mut scratch.state_buf, state_capacity);
        ensure_len_unzeroed(&mut scratch.reply_buf, reply_capacity);
        let mut state_out = output(&mut scratch.state_buf[..state_capacity]);
        let mut reply_out = output(&mut scratch.reply_buf[..reply_capacity]);
        let status = unsafe {
            native.with_v1(|api| {
                if migrate {
                    match api.migrate {
                        Some(func) => func(api.context, span(&state_bytes), &mut state_out),
                        None => GuestStatus::Failed as i32,
                    }
                } else {
                    match api.handle {
                        Some(func) => {
                            let actor = actor.ok_or(GuestError::Version);
                            match actor {
                                Ok(actor) => func(
                                    api.context,
                                    ActorHandle {
                                        slot: actor.slot,
                                        generation: actor.generation,
                                    },
                                    span(&state_bytes),
                                    span(&message_bytes),
                                    &mut state_out,
                                    &mut reply_out,
                                ),
                                Err(_) => GuestStatus::Invalid as i32,
                            }
                        }
                        None => GuestStatus::Failed as i32,
                    }
                }
            })
        }
        .map_err(|_| GuestError::Version)?;
        if status == GuestStatus::BufferTooSmall as i32 {
            let prev_state = state_capacity;
            let prev_reply = reply_capacity;
            state_capacity = next_capacity(state_capacity, state_out.written)?;
            if !migrate {
                reply_capacity = next_capacity(reply_capacity, reply_out.written)?;
            }
            if state_capacity <= prev_state && (migrate || reply_capacity <= prev_reply) {
                return Err(GuestError::Rejected);
            }
            continue;
        }
        if status != GuestStatus::Ok as i32 {
            return Err(GuestError::Rejected);
        }
        if state_out.written > state_capacity || (!migrate && reply_out.written > reply_capacity) {
            return Err(GuestError::Rejected);
        }
        let new_state = decode(&scratch.state_buf[..state_out.written])?;
        let response = if migrate {
            None
        } else {
            Some(decode(&scratch.reply_buf[..reply_out.written])?)
        };
        return Ok((new_state, response));
    }
    Err(GuestError::Rejected)
}

pub fn make_native_program(
    image: Arc<CodeImage>,
    schema: Schema,
) -> Result<Arc<GuestProgram>, GuestError> {
    let pin = Arc::clone(&image);
    Ok(Arc::new(GuestProgram::new(
        image,
        schema,
        move |actor, state, message| {
            let (next, response) = execute(&pin, Some(actor), state, Some(message), false)?;
            *state = next;
            response.ok_or(GuestError::Rejected)
        },
    )?))
}

pub fn migrate_native(target: &Arc<CodeImage>, old: &Value) -> Result<Value, GuestError> {
    execute(target, None, old, None, true).map(|v| v.0)
}

#[cfg(test)]
mod buffer_retry_tests {
    use super::*;

    #[test]
    fn next_capacity_doubles_and_rejects_zero() {
        assert_eq!(next_capacity(4096, 8192).unwrap(), 8192);
        assert_eq!(next_capacity(4096, 5000).unwrap(), 8192);
        assert_eq!(next_capacity(4096, 20000).unwrap(), 20000);
        assert!(next_capacity(0, 0).is_err());
    }
}
