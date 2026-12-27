//! Stackless continuation state-machine host API (#40: lock-free atomic status observation
//! and `resume_exclusive` fast path avoiding per-frame `Mutex` overhead).
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use cel_code_lifetime::CodeImage;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Start,
    Continue,
    Reply { request_id: u64, body: Vec<u8> },
    Timeout { request_id: u64 },
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Yield,
    Waiting { request_id: u64 },
    Complete(Vec<u8>),
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ready,
    Waiting(u64),
    Done,
    Cancelled,
    Failed,
}

const STATUS_READY: u8 = 0;
const STATUS_WAITING: u8 = 1;
const STATUS_DONE: u8 = 2;
const STATUS_CANCELLED: u8 = 3;
const STATUS_FAILED: u8 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeError {
    WrongEvent,
    Finished,
    Panicked,
}

pub trait Continuation: Send + 'static {
    fn resume(&mut self, event: Event, budget: &mut Budget) -> Step;
    fn on_cancel(&mut self) {}
    fn checkpoint(&self) -> Option<Vec<u8>> {
        None
    }
}

#[derive(Debug)]
pub struct Budget {
    remaining: u32,
}

impl Budget {
    #[inline]
    pub fn new(limit: u32) -> Self {
        Self { remaining: limit }
    }
    #[inline]
    pub fn poll(&mut self) -> bool {
        if self.remaining == 0 {
            false
        } else {
            self.remaining -= 1;
            true
        }
    }
    #[inline]
    pub fn remaining(&self) -> u32 {
        self.remaining
    }
}

struct FrameState {
    status: Status,
    started: bool,
    continuation: Box<dyn Continuation>,
}

pub struct Frame {
    // Drop in field order: continuation MUST be destroyed before code guard.
    inner: Mutex<FrameState>,
    atomic_tag: AtomicU8,
    waiting_req: AtomicU64,
    code: Arc<CodeImage>,
}

impl Frame {
    pub fn new(code: Arc<CodeImage>, continuation: impl Continuation) -> Self {
        Self {
            inner: Mutex::new(FrameState {
                status: Status::Ready,
                started: false,
                continuation: Box::new(continuation),
            }),
            atomic_tag: AtomicU8::new(STATUS_READY),
            waiting_req: AtomicU64::new(0),
            code,
        }
    }

    pub fn from_waiting(
        code: Arc<CodeImage>,
        continuation: impl Continuation,
        request_id: u64,
    ) -> Result<Self, ResumeError> {
        if request_id == 0 {
            return Err(ResumeError::WrongEvent);
        }
        Ok(Self {
            inner: Mutex::new(FrameState {
                status: Status::Waiting(request_id),
                started: true,
                continuation: Box::new(continuation),
            }),
            atomic_tag: AtomicU8::new(STATUS_WAITING),
            waiting_req: AtomicU64::new(request_id),
            code,
        })
    }

    pub fn from_yielded(code: Arc<CodeImage>, continuation: impl Continuation) -> Self {
        Self {
            inner: Mutex::new(FrameState {
                status: Status::Ready,
                started: true,
                continuation: Box::new(continuation),
            }),
            atomic_tag: AtomicU8::new(STATUS_READY),
            waiting_req: AtomicU64::new(0),
            code,
        }
    }

    #[inline]
    fn sync_atomic_status(&self, status: Status) {
        match status {
            Status::Ready => {
                self.waiting_req.store(0, Ordering::Relaxed);
                self.atomic_tag.store(STATUS_READY, Ordering::Release);
            }
            Status::Waiting(req) => {
                self.waiting_req.store(req, Ordering::Release);
                self.atomic_tag.store(STATUS_WAITING, Ordering::Release);
            }
            Status::Done => self.atomic_tag.store(STATUS_DONE, Ordering::Release),
            Status::Cancelled => self.atomic_tag.store(STATUS_CANCELLED, Ordering::Release),
            Status::Failed => self.atomic_tag.store(STATUS_FAILED, Ordering::Release),
        }
    }

    pub fn checkpoint_waiting(&self) -> Option<Vec<u8>> {
        if self.atomic_tag.load(Ordering::Acquire) != STATUS_WAITING {
            return None;
        }
        let frame = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !matches!(frame.status, Status::Waiting(_)) {
            return None;
        }
        frame.continuation.checkpoint()
    }

    #[inline]
    pub fn code_image(&self) -> Arc<CodeImage> {
        Arc::clone(&self.code)
    }

    #[inline]
    pub fn code_version(&self) -> u64 {
        self.code.version
    }

    /// Lock-free status inspection (#40).
    #[inline]
    pub fn status(&self) -> Status {
        match self.atomic_tag.load(Ordering::Acquire) {
            STATUS_READY => Status::Ready,
            STATUS_WAITING => Status::Waiting(self.waiting_req.load(Ordering::Acquire)),
            STATUS_DONE => Status::Done,
            STATUS_CANCELLED => Status::Cancelled,
            _ => Status::Failed,
        }
    }

    /// Lock-free hot-upgrade boundary check (#40).
    #[inline]
    pub fn is_upgrade_boundary(&self) -> bool {
        matches!(
            self.atomic_tag.load(Ordering::Acquire),
            STATUS_DONE | STATUS_CANCELLED | STATUS_FAILED
        )
    }

    fn step_state(frame: &mut FrameState, event: Event, budget: u32) -> Result<Step, ResumeError> {
        let accepts = match (frame.status, &event) {
            (Status::Ready, Event::Start) if !frame.started => true,
            (Status::Ready, Event::Continue) if frame.started => true,
            (Status::Ready, Event::Cancel) => true,
            (
                Status::Waiting(expected),
                Event::Reply { request_id, .. } | Event::Timeout { request_id },
            ) if expected == *request_id => true,
            (Status::Waiting(_), Event::Cancel) => true,
            (Status::Done | Status::Cancelled | Status::Failed, _) => {
                return Err(ResumeError::Finished)
            }
            _ => false,
        };
        if !accepts {
            return Err(ResumeError::WrongEvent);
        }
        if event == Event::Cancel {
            let cleanup = catch_unwind(AssertUnwindSafe(|| frame.continuation.on_cancel()));
            frame.status = Status::Cancelled;
            return cleanup
                .map(|_| Step::Failed("cancelled".into()))
                .map_err(|_| ResumeError::Panicked);
        }
        if matches!(event, Event::Start) {
            frame.started = true;
        }
        let mut budget = Budget::new(budget);
        let next = catch_unwind(AssertUnwindSafe(|| {
            frame.continuation.resume(event, &mut budget)
        }))
        .map_err(|_| ResumeError::Panicked);
        match next {
            Ok(step) => {
                frame.status = match &step {
                    Step::Yield => Status::Ready,
                    Step::Waiting { request_id } => Status::Waiting(*request_id),
                    Step::Complete(_) => Status::Done,
                    Step::Failed(_) => Status::Failed,
                };
                Ok(step)
            }
            Err(err) => {
                frame.status = Status::Failed;
                Err(err)
            }
        }
    }

    /// Zero-lock resume fast path when caller holds `&mut Frame` exclusively (#40).
    pub fn resume_exclusive(&mut self, event: Event, budget: u32) -> Result<Step, ResumeError> {
        let frame = self.inner.get_mut().unwrap_or_else(|p| p.into_inner());
        let res = Self::step_state(frame, event, budget);
        let status = frame.status;
        self.sync_atomic_status(status);
        res
    }

    pub fn resume(&self, event: Event, budget: u32) -> Result<Step, ResumeError> {
        let mut frame = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let res = Self::step_state(&mut frame, event, budget);
        self.sync_atomic_status(frame.status);
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Await {
        stage: u8,
    }
    impl Continuation for Await {
        fn resume(&mut self, event: Event, _budget: &mut Budget) -> Step {
            match (self.stage, event) {
                (0, Event::Start) => {
                    self.stage = 1;
                    Step::Waiting { request_id: 8 }
                }
                (1, Event::Reply { request_id: 8, body }) => {
                    self.stage = 2;
                    Step::Complete(body)
                }
                _ => Step::Failed("unexpected".into()),
            }
        }
    }
    struct YieldOnce {
        step: usize,
    }
    impl Continuation for YieldOnce {
        fn resume(&mut self, event: Event, _budget: &mut Budget) -> Step {
            match (self.step, event) {
                (0, Event::Start) => {
                    self.step = 1;
                    Step::Yield
                }
                (1, Event::Continue) => {
                    self.step = 2;
                    Step::Complete(vec![1])
                }
                _ => Step::Failed("invalid resume event".into()),
            }
        }
    }
    #[test]
    fn prevents_start_replay_after_reduction_yield() {
        let code = Arc::new(CodeImage::new(1, [2u8; 32], 1, ()));
        let frame = Frame::new(code, YieldOnce { step: 0 });
        assert_eq!(frame.resume(Event::Continue, 1), Err(ResumeError::WrongEvent));
        assert_eq!(frame.resume(Event::Start, 1), Ok(Step::Yield));
        assert_eq!(frame.resume(Event::Start, 1), Err(ResumeError::WrongEvent));
        assert_eq!(frame.resume(Event::Continue, 1), Ok(Step::Complete(vec![1])));
    }
    #[test]
    fn restored_waiting_frame_accepts_correlated_reply_not_start() {
        let image = Arc::new(CodeImage::new(1, [5; 32], 1, ()));
        let frame = Frame::from_waiting(image, Await { stage: 1 }, 8).unwrap();
        assert_eq!(frame.status(), Status::Waiting(8));
        assert_eq!(frame.resume(Event::Start, 1), Err(ResumeError::WrongEvent));
        assert_eq!(
            frame.resume(
                Event::Reply {
                    request_id: 9,
                    body: vec![]
                },
                1
            ),
            Err(ResumeError::WrongEvent)
        );
        assert_eq!(
            frame.resume(
                Event::Reply {
                    request_id: 8,
                    body: vec![7]
                },
                1
            ),
            Ok(Step::Complete(vec![7]))
        );
    }
    #[test]
    fn waiting_frame_pins_old_code() {
        let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
        let frame = Frame::new(image.clone(), Await { stage: 0 });
        assert_eq!(
            frame.resume(Event::Start, 5).unwrap(),
            Step::Waiting { request_id: 8 }
        );
        assert_eq!(
            frame.resume(
                Event::Reply {
                    request_id: 9,
                    body: vec![]
                },
                5
            ),
            Err(ResumeError::WrongEvent)
        );
        assert!(!frame.is_upgrade_boundary());
        assert_eq!(
            frame
                .resume(
                    Event::Reply {
                        request_id: 8,
                        body: vec![1]
                    },
                    5
                )
                .unwrap(),
            Step::Complete(vec![1])
        );
        assert!(frame.is_upgrade_boundary());
        drop(image);
        assert_eq!(frame.code_version(), 1);
    }
}
