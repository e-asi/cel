//! Shared nonblocking reader / queued-write owners. An idle serial submitter
//! may perform one bounded write under a flight gate; all partial or congested
//! work returns here. Admission/handshake stays on the administrative path;
//! guest code never runs here.
use super::*;
use crate::node::NodeName;
use mio::{net::TcpStream as Socket, Events, Interest, Poll, Token, Waker};
use std::collections::{HashMap, VecDeque};
use std::io::{IoSlice, Read, Write};
use std::sync::{
    atomic::AtomicUsize,
    mpsc::{self, Receiver, SyncSender, TrySendError},
    Arc,
};

const WAKE: Token = Token(0);
const MEMORY: usize = 128 * 1024 * 1024;
const TURN_BYTES: usize = 512 * 1024;
const TURN_CALLS: usize = 32;
const INITIAL_FRAME_CHUNK: usize = 256 * 1024;
const WRITE_SLICE_CAP: usize = 64;
pub(crate) struct BufferPermit {
    used: Arc<AtomicUsize>,
    bytes: usize,
}
impl BufferPermit {
    fn reserve(used: &Arc<AtomicUsize>, bytes: usize) -> Result<Self> {
        used.try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            n.checked_add(bytes).filter(|n| *n <= MEMORY)
        })
        .map_err(|_| TransportError::Backpressure(Backpressure::Allocation))?;
        Ok(Self {
            used: Arc::clone(used),
            bytes,
        })
    }
    fn grow(&mut self, add: usize) -> Result<()> {
        if add == 0 {
            return Ok(());
        }
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                n.checked_add(add).filter(|n| *n <= MEMORY)
            })
            .map_err(|_| TransportError::Backpressure(Backpressure::Allocation))?;
        self.bytes = self.bytes.saturating_add(add);
        Ok(())
    }
}
impl Drop for BufferPermit {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Stats {
    pub active: usize,
    pub polls: u64,
    pub read_calls: u64,
    pub write_calls: u64,
    pub idle_completions: u64,
    pub send_bytes: usize,
    pub receive_bytes: usize,
}
struct Control {
    sender: SyncSender<Command>,
    wake: Waker,
    closed: AtomicBool,
    send_bytes: Arc<AtomicUsize>,
    receive_bytes: Arc<AtomicUsize>,
    active: AtomicUsize,
    polls: AtomicU64,
    read_calls: AtomicU64,
    write_calls: AtomicU64,
    idle_completions: AtomicU64,
}
#[derive(Clone)]
pub(crate) struct Handle {
    control: Arc<Control>,
}
impl Handle {
    pub fn wake(&self) {
        let _ = self.control.wake.wake();
    }
    pub fn stats(&self) -> Stats {
        let c = &self.control;
        Stats {
            active: c.active.load(Ordering::Acquire),
            polls: c.polls.load(Ordering::Relaxed),
            read_calls: c.read_calls.load(Ordering::Relaxed),
            write_calls: c.write_calls.load(Ordering::Relaxed),
            idle_completions: c.idle_completions.load(Ordering::Relaxed),
            send_bytes: c.send_bytes.load(Ordering::Acquire),
            receive_bytes: c.receive_bytes.load(Ordering::Acquire),
        }
    }
    /// Exclusive one-way handoff before any data I/O. Commands are queued before
    /// the caller can publish this lease to RPC producers.
    pub fn adopt(&self, id: u64, connection: Arc<PeerConnection>) -> Result<()> {
        if self.control.closed.load(Ordering::Acquire) {
            return Err(disconnected(Operation::Configure, 0));
        }
        let mut relay = connection.reactor.lock().unwrap_or_else(|e| e.into_inner());
        if id == 0
            || relay.is_some()
            || !connection.credit_stream.load(Ordering::Acquire)
            || connection.stats().sent_frames != 0
            || connection.stats().received_frames != 0
        {
            return Err(TransportError::Rejected(RejectReason::SessionMismatch));
        }
        let _send = connection.send.try_lock().map_err(|_| {
            TransportError::Backpressure(Backpressure::DirectionBusy(Direction::Send))
        })?;
        let _receive = connection.receive.try_lock().map_err(|_| {
            TransportError::Backpressure(Backpressure::DirectionBusy(Direction::Receive))
        })?;
        connection.ensure_open(Operation::Configure)?;
        let stream = connection
            .control
            .try_clone()
            .map_err(|e| support::io_error(e, Operation::Configure, 0))?;
        stream
            .set_read_timeout(None)
            .and_then(|()| stream.set_write_timeout(None))
            .and_then(|()| stream.set_nonblocking(true))
            .map_err(|e| support::io_error(e, Operation::Configure, 0))?;
        if self
            .control
            .sender
            .try_send(Command::Add {
                id,
                connection: Arc::clone(&connection),
                stream: Socket::from_std(stream),
            })
            .is_err()
        {
            return connection.fail(TransportError::Backpressure(Backpressure::Allocation));
        }
        *relay = Some(Relay {
            handle: self.clone(),
            id,
            pending: Arc::new(AtomicUsize::new(0)),
        });
        self.wake();
        Ok(())
    }
}
#[derive(Clone)]
pub(crate) struct Relay {
    handle: Handle,
    id: u64,
    pending: Arc<AtomicUsize>,
}
// Reserved under connection.send before publication; retained until socket
// accounting finishes. A zero count lets a submitting thread own ONE bounded
// nonblocking write without racing or overtaking any reactor write.
struct WriteFlight(Arc<AtomicUsize>);
impl Drop for WriteFlight {
    fn drop(&mut self) { self.0.fetch_sub(1, Ordering::AcqRel); }
}
pub(crate) struct Immediate { ack: Ack, result: std::result::Result<Receipts,BatchFailure> }
impl Immediate {
    // Must run outside peer.state and connection.send: releasing reply custody
    // and reporting a failed write may acquire these locks again.
    pub fn complete(self) { match self.result {Ok(receipts)=>self.ack.success(receipts),Err(error)=>self.ack.complete(Err(error))} }
}
impl Relay {
    pub fn wake(&self) {
        self.handle.wake();
    }
    pub fn send(
        &self,
        connection: &PeerConnection,
        messages: Vec<Message>,
    ) -> std::result::Result<Vec<SendReceipt>, BatchFailure> {
        let began = crate::perf::Marker::new();
        if messages.is_empty(){return connection.ensure_open(Operation::Send).map(|()|vec![]).map_err(|error|BatchFailure{error,completed:vec![],partial:false});}
        let (sender,receiver)=mpsc::sync_channel(1);
        if let Err(failure)=self.submit(connection,messages,Ack::Channel(sender)){return Err(failure.failure);}
        let result=receiver.recv().unwrap_or_else(|_|Err(BatchFailure{error:disconnected(Operation::Send,0),completed:vec![],partial:false}));
        began.record(crate::perf::Stage::SocketAck);result
    }
    /// Submit and wait using a producer-owned cell, preserving batch pacing.
    pub fn send_reusing(&self,connection:&PeerConnection,messages:Vec<Message>,receipt:&mut super::receipt::Receipt)->BatchResult{
        let began=crate::perf::Marker::new();
        if messages.is_empty(){return connection.ensure_open(Operation::Send).map(|()|vec![]).map_err(|error|BatchFailure{error,completed:vec![],partial:false});}
        let ack=Ack::Receipt(receipt.arm());
        if let Err(failure)=self.submit(connection,messages,ack){failure.ack.complete(Err(failure.failure));}
        let result=receipt.wait().unwrap_or_else(||Err(BatchFailure{error:disconnected(Operation::Send,0),completed:vec![],partial:false}));
        began.record(crate::perf::Stage::SocketAck);result
    }
    /// Enqueue only; completion runs on the socket owner after exact writes.
    /// A rejected submission has performed no I/O and returns every payload
    /// and its untouched completion so the producer can retain/requeue it.
    pub fn submit(&self,connection:&PeerConnection,messages:Vec<Message>,ack:Ack)->std::result::Result<(),SubmissionFailure>{
        self.submit_inner(connection, messages, ack, false, |slices| (&connection.control).write_vectored(slices)).map(|done| {
            debug_assert!(done.is_none());
        })
    }
    pub fn submit_idle(&self, connection: &PeerConnection, messages: Vec<Message>, ack: Ack) -> std::result::Result<Option<Immediate>, SubmissionFailure> {
        self.submit_inner(connection, messages, ack, true, |slices| (&connection.control).write_vectored(slices))
    }
    fn submit_inner(&self,connection:&PeerConnection,mut messages:Vec<Message>,ack:Ack,idle:bool, write_once: impl FnOnce(&[IoSlice<'_>])->io::Result<usize>)->std::result::Result<Option<Immediate>,SubmissionFailure>{
        let mut ack=Some(ack);
        let before = |error| BatchFailure {
            error,
            completed: vec![],
            partial: false,
        };
        // Bounded preparation, admission and at most one nonblocking write run
        // under this lock; never wait for readiness or a completion. Serialize
        // control/data reservations instead of failing on transient contention.
        // The blocking standalone transport keeps its try-lock API.
        let _direction=match connection.send.lock(){Ok(guard)=>guard,Err(_)=>return Err(SubmissionFailure{failure:before(disconnected(Operation::Send,0)),messages,ack:ack.take().unwrap()})};
        let actor_stream = connection.actor_stream.load(Ordering::Acquire);
        let idle = idle && actor_stream && self.pending.load(Ordering::Acquire) == 0;
        // Zero-hop idle scatter/gather fast path for single actor-stream frames up to 16 KiB:
        // avoids BufferPermit, WriteFlight, PendingWrite, and double Instant::now() on the 97%
        // steady-state path while holding `connection.send` with `pending == 0` (reactor idle).
        let mut pre_written: usize = 0;
        if idle && messages.len() == 1 && !connection.options.write_timeout.is_zero() {
            let msg = &messages[0];
            let size = msg.payload.len();
            let total = FRAME_PREFIX + ENVELOPE + size;
            if connection.is_open()
                && msg.origin == connection.info.local.id
                && msg.destination.owner == connection.info.peer.id
                && size <= connection.send_limits.max_frame_bytes as usize
                && total <= 16 * 1024
                && self.handle.control.send_bytes.load(Ordering::Acquire).saturating_add(total) <= MEMORY
            {
                if let Ok(envelope) = support::frame_header_profile(connection.info.key, size, true) {
                    let slices = [IoSlice::new(&envelope), IoSlice::new(&msg.payload)];
                    self.handle.control.write_calls.fetch_add(1, Ordering::Relaxed);
                    let measured = crate::perf::Marker::new();
                    let result = write_once(&slices);
                    measured.record(crate::perf::Stage::IdleWrite);
                    match result {
                        Ok(count) if count == total => {
                            let next_frames = connection.counters.sent_frames.load(Ordering::Acquire).saturating_add(1);
                            let next_bytes = connection.counters.sent_bytes.load(Ordering::Acquire).saturating_add(total as u64);
                            connection.counters.sent_frames.store(next_frames, Ordering::Release);
                            connection.counters.sent_bytes.store(next_bytes, Ordering::Release);
                            self.handle.control.idle_completions.fetch_add(1, Ordering::Relaxed);
                            let receipt = SendReceipt {
                                session: connection.info.key,
                                frame_number: next_frames,
                                message_bytes: size,
                                wire_bytes: total,
                            };
                            return Ok(Some(Immediate {
                                ack: ack.take().unwrap(),
                                result: Ok(Receipts::One(receipt)),
                            }));
                        }
                        Ok(0) => {
                            let error = disconnected(Operation::Send, 0);
                            let _ = connection.close();
                            self.wake();
                            return Ok(Some(Immediate {
                                ack: ack.take().unwrap(),
                                result: Err(BatchFailure { error, completed: vec![], partial: false }),
                            }));
                        }
                        Ok(count) => {
                            pre_written = count;
                        }
                        Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                        Err(error) => {
                            let error = support::io_error(error, Operation::Send, 0);
                            let _ = connection.close();
                            self.wake();
                            return Ok(Some(Immediate {
                                ack: ack.take().unwrap(),
                                result: Err(BatchFailure { error, completed: vec![], partial: false }),
                            }));
                        }
                    }
                }
            }
        }
        let prepared=(||{
        connection.ensure_open(Operation::Send).map_err(before)?;
        if messages.is_empty()||messages.len()>MAX_BATCH_MESSAGES{return Err(before(TransportError::Rejected(RejectReason::Limits)));}
        let mut bytes = 0usize;
        for message in &messages {
            if message.origin != connection.info.local.id
                || message.destination.owner != connection.info.peer.id
            {
                return Err(before(TransportError::Rejected(
                    RejectReason::OutgoingRoute,
                )));
            }
            let size = if connection.actor_stream.load(Ordering::Acquire) { 0 } else { crate::HEADER }
                .checked_add(message.payload.len())
                .ok_or_else(|| before(TransportError::Rejected(RejectReason::Limits)))?;
            if size > connection.send_limits.max_frame_bytes as usize {
                return Err(before(TransportError::Backpressure(
                    Backpressure::FrameBytes {
                        size,
                        limit: connection.send_limits.max_frame_bytes as usize,
                    },
                )));
            }
            bytes = bytes
                .checked_add(FRAME_PREFIX + ENVELOPE + size)
                .ok_or_else(|| before(TransportError::Rejected(RejectReason::Limits)))?;
        }
        let permit =
            BufferPermit::reserve(&self.handle.control.send_bytes, bytes).map_err(before)?;
        let mut frames = Frames::new(messages.len());
        for message in &messages {
            let actor = connection.actor_stream.load(Ordering::Acquire);
            let header = if actor { Vec::new() } else {
                crate::encode_header(message, connection.integrity())
                    .map_err(|e| before(TransportError::Rejected(RejectReason::Codec(e))))?.to_vec()
            };
            let envelope =
                support::frame_header_profile(connection.info.key, header.len() + message.payload.len(), actor)
                    .map_err(before)?;
            let prefix = if actor { FramePrefix::Inline(envelope) } else {
                let mut prefix = Vec::with_capacity(envelope.len() + header.len());
                prefix.extend_from_slice(&envelope);
                prefix.extend_from_slice(&header);
                FramePrefix::Encoded(prefix)
            };
            frames.push_back(Frame{message_bytes:header.len()+message.payload.len(),prefix,payload:Vec::new(),offset:0});
        }
        let deadline = support::deadline(connection.options.write_timeout).map_err(before)?;
        // All fallible preparation precedes payload transfer.
        for (frame,message) in frames.iter_mut().zip(messages.iter_mut()){frame.payload=std::mem::take(&mut message.payload);}
        self.pending.fetch_add(1, Ordering::AcqRel);
        Ok(PendingWrite{frames,deadline,ack:ack.take().unwrap(),queued_at:crate::perf::Marker::new(),completed:Receipts::default(),written:0,completed_bytes:0,_permit:permit,_flight:Some(WriteFlight(Arc::clone(&self.pending)))})
        })();
        let write = match prepared {
            Ok(mut write) => {
                if pre_written > 0 {
                    write.advance_connection(pre_written, connection);
                }
                write
            }
            Err(failure) => {
                if pre_written > 0 {
                    let _ = connection.close();
                    self.wake();
                    return Ok(Some(Immediate {
                        ack: ack.take().unwrap(),
                        result: Err(BatchFailure {
                            error: copy_error(&failure.error, Operation::Send, pre_written),
                            completed: vec![],
                            partial: true,
                        }),
                    }));
                }
                return Err(SubmissionFailure { failure, messages, ack: ack.take().unwrap() });
            }
        };
        let command = Command::Write {
            peer: connection.info.peer.name.clone(),
            id: self.id,
            write,
        };
        match self.handle.control.sender.try_send(command) {
            Ok(()) => {}
            Err(error) => {
                let (command,error)=match error{TrySendError::Full(command)=>(command,TransportError::Backpressure(Backpressure::Allocation)),TrySendError::Disconnected(command)=>(command,disconnected(Operation::Send,0))};
                let Command::Write{mut write,..}=command else{unreachable!()};
                // Once any byte was written the message must never return to
                // the producer for replay. Queue saturation seals this session
                // and reports the exact partial frame instead.
                if write.written != 0 {
                    let _ = connection.close();
                    self.wake();
                    let error = TransportError::Io {
                        operation: Operation::Send,
                        transferred: write.written,
                        source: io::Error::new(io::ErrorKind::BrokenPipe, format!("reactor rejected a partial write: {error}")),
                    };
                    return Ok(Some(write.immediate_error(&error)));
                }
                for message in &mut messages {message.payload=write.frames.pop_front().unwrap().payload;}
                return Err(SubmissionFailure{failure:before(error),messages,ack:write.ack});
            },
        }
        self.wake();
        Ok(None)
    }
}
pub(crate) type BatchResult=std::result::Result<Vec<SendReceipt>,BatchFailure>;
pub(crate) enum Ack{Channel(SyncSender<BatchResult>),Receipt(super::receipt::ReceiptAck),Actor(Box<crate::rpc::WriteCompletion>),#[cfg(test)]Callback(Box<dyn FnOnce(BatchResult)+Send>)}
impl Ack{fn complete(self,result:BatchResult){match self{Self::Channel(sender)=>{let _=sender.try_send(result);},Self::Receipt(receipt)=>receipt.complete(result),Self::Actor(callback)=>callback.complete(result),#[cfg(test)]Self::Callback(callback)=>callback(result)}}}
impl Ack {
    fn success(self,receipts:Receipts) {
        match self {
            Self::Actor(callback)=>{debug_assert_eq!(receipts.len(),1);callback.success();},
            other=>other.complete(Ok(receipts.into_vec())),
        }
    }
}
pub(crate) struct SubmissionFailure{pub failure:BatchFailure,pub messages:Vec<Message>,pub ack:Ack}
enum FramePrefix { Inline([u8;FRAME_PREFIX+ENVELOPE]), Encoded(Vec<u8>) }
impl std::ops::Deref for FramePrefix {
    type Target=[u8];
    fn deref(&self)->&[u8]{match self{Self::Inline(bytes)=>bytes,Self::Encoded(bytes)=>bytes}}
}
struct Frame {
    prefix: FramePrefix,
    message_bytes: usize,
    payload: Vec<u8>,
    offset: usize,
}
impl Frame {
    fn len(&self) -> usize {
        self.prefix.len() + self.payload.len()
    }
}
// Serial messages retain their frame and receipt inline. Allocate a queue
// only for an actual batch; the partial-write path uses the same container.
struct Frames { first:Option<Frame>, rest:VecDeque<Frame> }
impl Frames {
    fn new(capacity:usize)->Self{Self{first:None,rest:VecDeque::with_capacity(capacity.saturating_sub(1))}}
    fn is_empty(&self)->bool{self.first.is_none()&&self.rest.is_empty()}
    fn push_back(&mut self,frame:Frame){if self.is_empty(){self.first=Some(frame);}else{self.rest.push_back(frame);}}
    fn front(&self)->Option<&Frame>{self.first.as_ref().or_else(||self.rest.front())}
    fn front_mut(&mut self)->Option<&mut Frame>{self.first.as_mut().or_else(||self.rest.front_mut())}
    fn pop_front(&mut self)->Option<Frame>{self.first.take().or_else(||self.rest.pop_front())}
    fn iter(&self)->impl Iterator<Item=&Frame>{self.first.iter().chain(self.rest.iter())}
    fn iter_mut(&mut self)->impl Iterator<Item=&mut Frame>{self.first.iter_mut().chain(self.rest.iter_mut())}
}
#[cfg(test)]
impl FromIterator<Frame> for Frames {
    fn from_iter<I:IntoIterator<Item=Frame>>(iter:I)->Self{let mut out=Self::new(0);for frame in iter{out.push_back(frame);}out}
}
#[derive(Default)]
enum Receipts { #[default] Empty, One(SendReceipt), Many(Vec<SendReceipt>) }
impl Receipts {
    fn len(&self)->usize{match self{Self::Empty=>0,Self::One(_)=>1,Self::Many(values)=>values.len()}}
    fn push(&mut self,receipt:SendReceipt){
        match self {
            Self::Empty=>*self=Self::One(receipt),
            Self::One(_)=>{let Self::One(first)=std::mem::take(self) else{unreachable!()};let mut values=Vec::with_capacity(4);values.push(first);values.push(receipt);*self=Self::Many(values);},
            Self::Many(values)=>values.push(receipt),
        }
    }
    fn into_vec(self)->Vec<SendReceipt>{match self{Self::Empty=>vec![],Self::One(value)=>vec![value],Self::Many(values)=>values}}
}
struct PendingWrite {
    frames: Frames,
    deadline: Instant,
    ack: Ack,
    queued_at: crate::perf::Marker,
    completed: Receipts,
    written: usize,
    completed_bytes: usize,
    _permit: BufferPermit,
    _flight: Option<WriteFlight>,
}
impl PendingWrite {
    fn advance_connection(&mut self, count: usize, connection: &PeerConnection) -> usize {
        // The flight gate excludes submitters while the reactor owns writes;
        // the reactor itself is single-threaded. Counters remain continuous
        // when a connection switches between immediate and queued writes.
        let mut frames = connection.counters.sent_frames.load(Ordering::Acquire);
        let mut bytes = connection.counters.sent_bytes.load(Ordering::Acquire);
        let leftover = self.advance(count, connection.info.key, &mut frames, &mut bytes);
        connection.counters.sent_frames.store(frames, Ordering::Release);
        connection.counters.sent_bytes.store(bytes, Ordering::Release);
        leftover
    }
    fn immediate_error(self, error: &TransportError) -> Immediate {
        Immediate { ack: self.ack, result: Err(BatchFailure {
            error: copy_error(error, Operation::Send, self.written),
            partial: self.written > self.completed_bytes,
            completed: self.completed.into_vec(),
        }) }
    }
    fn advance(&mut self, count: usize, key: SessionKey, frames: &mut u64, bytes: &mut u64) -> usize {
        let mut advance = count;
        while let Some(frame) = self.frames.front_mut() {
            let remaining = frame.len() - frame.offset;
            if advance < remaining {
                frame.offset += advance;
                advance = 0;
                break;
            }
            advance -= remaining;
            let frame = self.frames.pop_front().unwrap();
            let wire = frame.len();
            *frames = frames.saturating_add(1);
            *bytes = bytes.saturating_add(wire as u64);
            self.completed_bytes += wire;
            self.completed.push(SendReceipt {
                session: key,
                frame_number: *frames,
                message_bytes: frame.message_bytes,
                wire_bytes: wire,
            });
        }
        self.written += count - advance;
        advance
    }
    fn fail(self, error: &TransportError) {
        let result = BatchFailure {
            error: copy_error(error, Operation::Send, self.written),
            partial: self.written > self.completed_bytes,
            completed: self.completed.into_vec(),
        };
        self.ack.complete(Err(result));
    }
}
// Keep the queued write inline: boxing would add an allocation to each send.
#[expect(clippy::large_enum_variant)]
enum Command {
    Add {
        id: u64,
        connection: Arc<PeerConnection>,
        stream: Socket,
    },
    Write {
        peer: NodeName,
        id: u64,
        write: PendingWrite,
    },
}
pub(crate) enum Event {
    Actor {
        peer: NodeName,
        id: u64,
        frame: Vec<u8>,
        offset: usize,
        _permit: BufferPermit,
    },
    Message {
        peer: NodeName,
        id: u64,
        message: Message,
        _permit: BufferPermit,
    },
    Closed {
        peer: NodeName,
        id: u64,
        error: TransportError,
    },
}
trait EventSink {
    fn emit(&mut self, event: Event);
    fn emitted(&self) -> bool;
    fn eager(&self)->bool{false}
    fn ready(&self)->bool{false}
}
impl EventSink for Vec<Event> {
    fn emit(&mut self, event: Event) { self.push(event); }
    fn emitted(&self) -> bool { !self.is_empty() }
}
struct Dispatch<F> { deliver: F, emitted: bool }
impl<F: FnMut(Event)> EventSink for Dispatch<F> {
    fn emit(&mut self, event: Event) { self.emitted = true; (self.deliver)(event); }
    fn emitted(&self) -> bool { self.emitted }
}
struct Until<F,P>{deliver:F,ready:P,emitted:bool}
impl<F:FnMut(Event),P:Fn()->bool> EventSink for Until<F,P>{
    fn emit(&mut self,event:Event){self.emitted=true;(self.deliver)(event);}
    fn emitted(&self)->bool{self.emitted}
    fn eager(&self)->bool{true}
    fn ready(&self)->bool{(self.ready)()}
}
struct Reading {
    prefix: [u8; FRAME_PREFIX],
    prefix_at: usize,
    body: Vec<u8>,
    body_at: usize,
    body_expected: usize,
    deadline: Option<Instant>,
    permit: Option<BufferPermit>,
}
impl Reading {
    fn new() -> Self {
        Self {
            prefix: [0; FRAME_PREFIX],
            prefix_at: 0,
            body: vec![],
            body_at: 0,
            body_expected: 0,
            deadline: None,
            permit: None,
        }
    }
    fn ensure_window(&mut self, needed_end: usize) -> Result<()> {
        let target = needed_end.min(self.body_expected);
        if target <= self.body.len() {
            return Ok(());
        }
        let grown = self
            .body
            .len()
            .saturating_mul(2)
            .max(INITIAL_FRAME_CHUNK)
            .max(target)
            .min(self.body_expected);
        let add = grown - self.body.len();
        if let Some(permit) = self.permit.as_mut() {
            permit.grow(add)?;
        }
        self.body
            .try_reserve(add)
            .map_err(|_| TransportError::Backpressure(Backpressure::Allocation))?;
        self.body.resize(grown, 0);
        Ok(())
    }
}
struct Active {
    id: u64,
    connection: Arc<PeerConnection>,
    stream: Socket,
    reading: Reading,
    writes: VecDeque<PendingWrite>,
    read_frames: u64,
    read_bytes: u64,
    writable: bool,
    read_ready: bool,
    write_ready: bool,
    queued: bool,
}
pub(crate) struct Reactor {
    poll: Poll,
    events: Events,
    handle: Handle,
    commands: Receiver<Command>,
    next: usize,
    active: HashMap<Token, Active>,
    ids: HashMap<(NodeName, u64), Token>,
    dirty: VecDeque<Token>,
    scratch: [u8; 64 * 1024],
}
impl Reactor {
    pub fn new() -> io::Result<Self> {
        Self::with_budgets(Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)))
    }
    pub fn new_shared(other: &Handle) -> io::Result<Self> {
        Self::with_budgets(
            Arc::clone(&other.control.send_bytes),
            Arc::clone(&other.control.receive_bytes),
        )
    }
    fn with_budgets(
        send_bytes: Arc<AtomicUsize>,
        receive_bytes: Arc<AtomicUsize>,
    ) -> io::Result<Self> {
        let poll = Poll::new()?;
        let (sender, commands) = mpsc::sync_channel(64);
        let handle = Handle {
            control: Arc::new(Control {
                sender,
                wake: Waker::new(poll.registry(), WAKE)?,
                closed: AtomicBool::new(false),
                send_bytes,
                receive_bytes,
                active: AtomicUsize::new(0),
                polls: AtomicU64::new(0),
                read_calls: AtomicU64::new(0),
                write_calls: AtomicU64::new(0),
                idle_completions: AtomicU64::new(0),
            }),
        };
        Ok(Self {
            poll,
            events: Events::with_capacity(64),
            handle,
            commands,
            next: 1,
            active: HashMap::new(),
            ids: HashMap::new(),
            dirty: VecDeque::new(),
            scratch: [0; 64 * 1024],
        })
    }
    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }
    fn queue(&mut self, token: Token) {
        if let Some(active)=self.active.get_mut(&token) {
            if !active.queued { active.queued=true;self.dirty.push_back(token); }
        }
    }
    fn retire(&mut self, token: Token, error: TransportError, out: &mut impl EventSink) {
        let Some(mut active) = self.active.remove(&token) else {
            return;
        };
        self.dirty.retain(|queued| *queued != token);
        let peer = active.connection.info.peer.name.clone();
        self.ids.remove(&(peer.clone(), active.id));
        let _ = self.poll.registry().deregister(&mut active.stream);
        let _ = active.connection.close();
        for write in active.writes.drain(..) {
            write.fail(&error);
        }
        self.handle
            .control
            .active
            .store(self.active.len(), Ordering::Release);
        out.emit(Event::Closed {
            peer,
            id: active.id,
            error,
        });
    }
    fn commands(&mut self, out: &mut impl EventSink) {
        for _ in 0..64 {
            let Ok(command) = self.commands.try_recv() else {
                break;
            };
            match command {
                Command::Add {
                    id,
                    connection,
                    mut stream,
                } => {
                    let peer = connection.info.peer.name.clone();
                    let old = self
                        .ids
                        .iter()
                        .find(|((name, _), _)| name == &peer)
                        .map(|(_, token)| *token);
                    if let Some(old) = old {
                        self.retire(old, disconnected(Operation::Configure, 0), out);
                    }
                    let token = Token(self.next);
                    let result = (|| {
                        if self.active.len() >= 4096 {
                            return Err(TransportError::Backpressure(Backpressure::Allocation));
                        }
                        self.next = self
                            .next
                            .checked_add(1)
                            .ok_or(TransportError::Rejected(RejectReason::Limits))?;
                        connection.ensure_open(Operation::Configure)?;
                        self.poll
                            .registry()
                            .register(&mut stream, token, Interest::READABLE)
                            .map_err(|e| support::io_error(e, Operation::Configure, 0))
                    })();
                    if let Err(error) = result {
                        let _ = connection.close();
                        out.emit(Event::Closed { peer, id, error });
                        continue;
                    }
                    self.ids.insert((peer, id), token);
                    self.active.insert(
                        token,
                        Active {
                            id,
                            connection,
                            stream,
                            reading: Reading::new(),
                            writes: VecDeque::new(),
                            read_frames: 0,
                            read_bytes: 0,
                            writable: false,
                            read_ready: true,
                            write_ready: false,
                            queued: false,
                        },
                    );
                    self.handle
                        .control
                        .active
                        .store(self.active.len(), Ordering::Release);
                    self.queue(token);
                }
                Command::Write { peer, id, write } => {
                    write.queued_at.record(crate::perf::Stage::SocketQueue);
                    let Some(token) = self.ids.get(&(peer, id)).copied() else {
                        write.fail(&disconnected(Operation::Send, 0));
                        continue;
                    };
                    let active = self.active.get_mut(&token).unwrap();
                    active.writes.push_back(write);
                    active.write_ready = true;
                    self.queue(token);
                }
            }
        }
    }
    #[cfg(test)]
    pub fn poll(&mut self, timeout: Duration) -> io::Result<Vec<Event>> {
        let mut out = vec![];
        self.poll_to(timeout, &mut out)?;
        Ok(out)
    }
    /// Deliver each validated frame before draining further socket readiness.
    /// This dispatches protocol/mailbox work only, never guest Handler code.
    pub fn poll_dispatch(&mut self, timeout: Duration, deliver: impl FnMut(Event)) -> io::Result<()> {
        self.poll_to(timeout, &mut Dispatch { deliver, emitted: false })
    }
    pub fn poll_dispatch_until(&mut self,timeout:Duration,deliver:impl FnMut(Event),ready:impl Fn()->bool)->io::Result<()>{
        self.poll_to(timeout,&mut Until{deliver,ready,emitted:false})
    }
    fn poll_to(&mut self, timeout: Duration, out: &mut impl EventSink) -> io::Result<()> {
        self.commands(out);
        let now = Instant::now();
        let closed = self
            .active
            .iter()
            .filter_map(|(token, active)| {
                let error = if !active.connection.is_open() {
                    Some(disconnected(Operation::Close, 0))
                } else if active.reading.deadline.is_some_and(|at| at <= now) {
                    Some(TransportError::Timeout {
                        operation: Operation::Receive,
                        transferred: active.reading.prefix_at + active.reading.body_at,
                    })
                } else if active
                    .writes
                    .front()
                    .is_some_and(|write| write.deadline <= now)
                {
                    Some(TransportError::Timeout {
                        operation: Operation::Send,
                        transferred: active.writes.front().unwrap().written,
                    })
                } else {
                    None
                };
                error.map(|error| (*token, error))
            })
            .collect::<Vec<_>>();
        for (token, error) in closed {
            self.retire(token, error, out);
        }
        if out.ready(){return Ok(());}
        // A cooperative reader retained readiness after its previous complete
        // frame. Try that bounded turn before another kernel poll; WouldBlock
        // clears readiness and the next call can block normally.
        if out.eager(){
            if self.dirty.is_empty()&&self.active.len()==1{
                // A cooperative serial consumer can find data that arrived
                // while its caller encoded/submitted the next request. One
                // bounded nonblocking turn can avoid an unnecessary poll.
                let token=*self.active.keys().next().unwrap();
                self.active.get_mut(&token).unwrap().read_ready=true;self.queue(token);
            }
            if !self.dirty.is_empty(){
                self.service_dirty(out);
                if out.emitted()||out.ready(){return Ok(());}
                // A retained WouldBlock token is not an event. Continue into
                // the blocking poll instead of reacquiring ownership outside.
            }
        }
        let deadline = self
            .active
            .values()
            .flat_map(|a| {
                a.reading
                    .deadline
                    .into_iter()
                    .chain(a.writes.front().map(|w| w.deadline))
            })
            .min();
        let wait = if !self.dirty.is_empty() || out.emitted() {
            Duration::ZERO
        } else {
            deadline.map_or(timeout, |at| {
                timeout.min(at.saturating_duration_since(Instant::now()))
            })
        };
        self.handle.control.polls.fetch_add(1, Ordering::Relaxed);
        match self.poll.poll(&mut self.events, Some(wait)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(()),
            Err(e) => return Err(e),
        }
        for event in self.events.iter() {
            let token=event.token();if token==WAKE { continue; }
            if let Some(active) = self.active.get_mut(&token) {
                active.read_ready |= event.is_readable() || event.is_read_closed() || event.is_error();
                active.write_ready |= event.is_writable() || event.is_write_closed() || event.is_error();
                if !active.queued { active.queued=true;self.dirty.push_back(token); }
            }
        }
        self.commands(out);
        self.service_dirty(out);
        Ok(())
    }
    fn service_dirty(&mut self,out:&mut impl EventSink){
        // One bounded turn per ready peer. Truncated edge-triggered work stays dirty.
        let turns = self.dirty.len().min(32);
        for _ in 0..turns {
            let Some(token) = self.dirty.pop_front() else {
                break;
            };
            let Some(active) = self.active.get_mut(&token) else {
                continue;
            };
            active.queued=false;
            let progress = service(active, &self.handle.control, out, &mut self.scratch);
            match progress {
                Ok(more) => {
                    let writable = !active.writes.is_empty();
                    if writable != active.writable {
                        let interest = if writable {
                            Interest::READABLE.add(Interest::WRITABLE)
                        } else {
                            Interest::READABLE
                        };
                        if let Err(error) =
                            self.poll
                                .registry()
                                .reregister(&mut active.stream, token, interest)
                        {
                            self.retire(
                                token,
                                support::io_error(error, Operation::Configure, 0),
                                out,
                            );
                            continue;
                        }
                        active.writable = writable;
                    }
                    if more {
                        self.queue(token);
                    }
                }
                Err(error) => self.retire(token, error, out),
            }
        }
    }
}
impl Drop for Reactor {
    fn drop(&mut self) {
        self.handle.control.closed.store(true, Ordering::Release);
        let mut ignored = vec![];
        for token in self.active.keys().copied().collect::<Vec<_>>() {
            self.retire(token, disconnected(Operation::Close, 0), &mut ignored);
        }
        while let Ok(command) = self.commands.try_recv() {
            match command {
                Command::Write { write, .. } => write.fail(&disconnected(Operation::Send, 0)),
                Command::Add { connection, .. } => {
                    let _ = connection.close();
                }
            }
        }
    }
}
fn disconnected(operation: Operation, transferred: usize) -> TransportError {
    TransportError::Disconnected {
        operation,
        transferred,
    }
}
fn copy_error(error: &TransportError, operation: Operation, transferred: usize) -> TransportError {
    match error {
        TransportError::Timeout { .. } => TransportError::Timeout {
            operation,
            transferred,
        },
        TransportError::Rejected(reason) => TransportError::Rejected(reason.clone()),
        TransportError::Backpressure(reason) => TransportError::Backpressure(*reason),
        TransportError::Io { source, .. } => TransportError::Io {
            operation,
            transferred,
            source: io::Error::new(source.kind(), source.to_string()),
        },
        _ => disconnected(operation, transferred),
    }
}
fn complete_frame(active: &mut Active, out: &mut impl EventSink) -> Result<()> {
    let read = &mut active.reading;
    let actor = active.connection.actor_stream.load(Ordering::Acquire);
    support::frame_payload_profile(&read.body, active.connection.info.key, actor)?;
    let wire = FRAME_PREFIX + read.body.len();
    let frame = std::mem::take(&mut read.body);
    let event = if actor {
        Event::Actor { peer: active.connection.info.peer.name.clone(), id: active.id,
            frame, offset: ENVELOPE, _permit: read.permit.take().unwrap() }
    } else {
    let message = crate::decode_owned_frame(frame, ENVELOPE, active.connection.integrity())
        .map_err(|e| TransportError::Rejected(RejectReason::Codec(e)))?;
    if message.origin != active.connection.info.peer.id
        || message.destination.owner != active.connection.info.local.id
    {
        return Err(TransportError::Rejected(RejectReason::IncomingRoute));
    }
    Event::Message { peer: active.connection.info.peer.name.clone(), id: active.id,
        message, _permit: read.permit.take().unwrap() }
    };
    active.read_frames = active.read_frames.saturating_add(1);
    active.read_bytes = active.read_bytes.saturating_add(wire as u64);
    active
        .connection
        .counters
        .received_frames
        .store(active.read_frames, Ordering::Release);
    active
        .connection
        .counters
        .received_bytes
        .store(active.read_bytes, Ordering::Release);
    *read = Reading::new();
    out.emit(event);
    Ok(())
}
/// A socket read may contain several small frames or any partial prefix/body.
/// Validate the declared length before allocating, retaining the frame deadline.
fn consume(
    active: &mut Active,
    control: &Control,
    mut input: &[u8],
    out: &mut impl EventSink,
) -> Result<()> {
    while !input.is_empty() {
        let read = &mut active.reading;
        if read.deadline.is_none() {
            read.deadline = Some(Instant::now() + active.connection.options.read_timeout);
        }
        if read.deadline.is_some_and(|at| Instant::now() >= at) {
            return Err(TransportError::Timeout {
                operation: Operation::Receive,
                transferred: read.prefix_at + read.body_at,
            });
        }
        if read.prefix_at < FRAME_PREFIX {
            let count = (FRAME_PREFIX - read.prefix_at).min(input.len());
            read.prefix[read.prefix_at..read.prefix_at + count].copy_from_slice(&input[..count]);
            read.prefix_at += count;
            input = &input[count..];
            if read.prefix_at < FRAME_PREFIX {
                continue;
            }
            let length = u32::from_le_bytes(read.prefix) as usize;
            let minimum = if active.connection.actor_stream.load(Ordering::Acquire) { 1 } else { crate::HEADER };
            if length < ENVELOPE + minimum
                || length > ENVELOPE + active.connection.info.local_limits.max_frame_bytes as usize
            {
                return Err(TransportError::Rejected(RejectReason::FrameLength));
            }
            read.body_expected = length;
            let initial = length.min(INITIAL_FRAME_CHUNK);
            read.permit = Some(BufferPermit::reserve(&control.receive_bytes, initial)?);
            read.body
                .try_reserve(initial)
                .map_err(|_| TransportError::Backpressure(Backpressure::Allocation))?;
            read.body.resize(initial, 0);
        }
        let count = (read.body_expected - read.body_at).min(input.len());
        read.ensure_window(read.body_at + count)?;
        read.body[read.body_at..read.body_at + count].copy_from_slice(&input[..count]);
        read.body_at += count;
        input = &input[count..];
        if read.body_at == read.body_expected {
            complete_frame(active, out)?;
        }
    }
    Ok(())
}
fn service(
    active: &mut Active,
    control: &Control,
    out: &mut impl EventSink,
    scratch: &mut [u8],
) -> Result<bool> {
    active.connection.ensure_open(Operation::Receive)?;
    let mut more = false;
    let (mut bytes, mut calls) = (0, 0);
    while active.read_ready && calls < TURN_CALLS && bytes < TURN_BYTES {
        let read = &mut active.reading;
        if read.deadline.is_some_and(|at| Instant::now() >= at) {
            return Err(TransportError::Timeout {
                operation: Operation::Receive,
                transferred: read.prefix_at + read.body_at,
            });
        }
        // Small frames share a reusable read-ahead buffer. Large remaining
        // bodies are filled directly to avoid another full-payload copy.
        let direct =
            read.prefix_at == FRAME_PREFIX && read.body_expected - read.body_at >= scratch.len();
        let target = if direct {
            let left = read.body_expected - read.body_at;
            let take = left.min(TURN_BYTES - bytes);
            read.ensure_window(read.body_at + take)?;
            &mut read.body[read.body_at..read.body_at + take]
        } else {
            let take = scratch.len().min(TURN_BYTES - bytes);
            &mut scratch[..take]
        };
        calls += 1;
        control.read_calls.fetch_add(1, Ordering::Relaxed);
        let measured=crate::perf::Marker::new();let result=active.stream.read(target);measured.record(crate::perf::Stage::SocketRead);
        match result {
            Ok(0) => {
                return Err(disconnected(
                    Operation::Receive,
                    read.prefix_at + read.body_at,
                ))
            }
            Ok(count) => {
                bytes += count;
                if direct {
                    read.body_at += count;
                    if read.body_at == read.body_expected {
                        complete_frame(active, out)?;
                    }
                } else {
                    consume(active, control, &scratch[..count], out)?;
                }
                // Every byte from this read was consumed, including coalesced
                // frames and partial next headers. Defer only the NEXT read.
                if out.ready(){more=true;break;}
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                active.read_ready = false;
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(support::io_error(
                    error,
                    Operation::Receive,
                    read.prefix_at + read.body_at,
                ))
            }
        }
    }
    if active.read_ready && (calls >= TURN_CALLS || bytes >= TURN_BYTES) {
        more = true;
    }
    bytes = 0;
    calls = 0;
    while active.write_ready
        && !active.writes.is_empty()
        && calls < TURN_CALLS
        && bytes < TURN_BYTES
    {
        let now = Instant::now();
        let front = active.writes.front().unwrap();
        if now >= front.deadline {
            return Err(TransportError::Timeout {
                operation: Operation::Send,
                transferred: front.written,
            });
        }
        let mut slices: [IoSlice<'_>; WRITE_SLICE_CAP] = [IoSlice::new(&[]); WRITE_SLICE_CAP];
        let mut slice_count = 0;
        let mut left = TURN_BYTES - bytes;
        'gather: for (w_idx, write) in active.writes.iter().enumerate() {
            if w_idx > 0 && now >= write.deadline {
                break;
            }
            let offset = write.frames.front().map_or(0, |f| f.offset);
            for (index, frame) in write.frames.iter().enumerate() {
                let mut at = if index == 0 { offset } else { 0 };
                for part in [&frame.prefix[..], &frame.payload[..]] {
                    if at >= part.len() {
                        at -= part.len();
                        continue;
                    }
                    let take = (part.len() - at).min(left);
                    if take > 0 {
                        if slice_count == WRITE_SLICE_CAP {
                            break 'gather;
                        }
                        slices[slice_count] = IoSlice::new(&part[at..at + take]);
                        slice_count += 1;
                        left -= take;
                    }
                    at = 0;
                    if left == 0 {
                        break 'gather;
                    }
                }
            }
        }
        calls += 1;
        control.write_calls.fetch_add(1, Ordering::Relaxed);
        match active.stream.write_vectored(&slices[..slice_count]) {
            Ok(0) => {
                let written = active.writes.front().unwrap().written;
                return Err(disconnected(Operation::Send, written));
            }
            Ok(count) => {
                bytes += count;
                let mut remaining = count;
                while remaining > 0 {
                    let write = active.writes.front_mut().unwrap();
                    remaining = write.advance_connection(remaining, &active.connection);
                    if write.frames.is_empty() {
                        let write = active.writes.pop_front().unwrap();
                        write.ack.success(write.completed);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                active.write_ready = false;
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                let written = active.writes.front().unwrap().written;
                return Err(support::io_error(error, Operation::Send, written));
            }
        }
    }
    if active.writes.is_empty() {
        active.write_ready = false;
    }
    if active.write_ready
        && !active.writes.is_empty()
        && (calls >= TURN_CALLS || bytes >= TURN_BYTES)
    {
        more = true;
    }
    Ok(more)
}

#[cfg(test)]
#[path = "transport_reactor_tests.rs"]
mod tests;
