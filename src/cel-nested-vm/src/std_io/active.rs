use super::*;
use std::sync::atomic::AtomicU32;

enum Mode {
    Passive,
    Once,
    Always,
    Count(u64),
}
enum Packet {
    Raw,
    Line,
    Frame2,
    Frame4,
}
struct SocketEvent {
    socket: u64,
    kind: u64,
    body: celc_mir::sum_layout::SharedBytes,
}
impl SocketEvent {
    fn into_args(self) -> Vec<Value> {
        vec![
            Value::U64(self.socket),
            Value::U64(self.kind),
            Value::Bytes(self.body),
        ]
    }
    fn from_args(args: Vec<Value>) -> Self {
        let mut it = args.into_iter();
        let socket = match it.next() {
            Some(Value::U64(v)) => v,
            _ => 0,
        };
        let kind = match it.next() {
            Some(Value::U64(v)) => v,
            _ => 0,
        };
        let body = match it.next() {
            Some(Value::Bytes(b)) => b,
            _ => Default::default(),
        };
        Self { socket, kind, body }
    }
}
struct ReceiverState {
    actor: Weak<ScheduledActor>,
    options: crate::owned_async::Options,
    handler: u32,
    mode: Mode,
    packet: Packet,
    limit: usize,
    read: Option<u64>,
    events: VecDeque<SocketEvent>,
    queued_bytes: usize,
    scheduled: bool,
}
impl ReceiverState {
    fn charge(&self) -> usize {
        if matches!(self.mode, Mode::Passive) {
            self.queued_bytes
        } else {
            self.limit.max(self.queued_bytes)
        }
    }
    fn schedule(&mut self, handle: u64, ready: &mut VecDeque<u64>) {
        if !self.scheduled {
            self.scheduled = true;
            ready.push_back(handle);
        }
    }
    fn expired(&self, now: Instant) -> bool {
        self.options.deadline.is_some_and(|at| at <= now)
            || self
                .options
                .shared
                .as_ref()
                .is_some_and(|b| b.failure().is_some())
    }
    fn push(&mut self, socket: u64, kind: u64, body: Vec<u8>) {
        self.queued_bytes += body.len();
        self.events.push_back(SocketEvent {
            socket,
            kind,
            body: body.into(),
        });
    }
    fn data(&mut self, socket: u64, bytes: Vec<u8>) {
        self.push(socket, 0, bytes);
        match &mut self.mode {
            Mode::Once => self.mode = Mode::Passive,
            Mode::Count(n) if *n == 1 => {
                self.mode = Mode::Passive;
                self.push(socket, 1, vec![]);
            }
            Mode::Count(n) => *n -= 1,
            _ => {}
        }
    }
}
struct DirectActiveHook {
    handle: u64,
    actor_id: u64,
    direct: Weak<sockets::DirectTcp>,
    actor: Weak<ScheduledActor>,
    handler: AtomicU32,
    limit: AtomicUsize,
    /// 0 = passive, u64::MAX = always (`active: true`), 1..u64::MAX-1 = `once` / `count(N)`
    credit: AtomicU64,
    emit_passive_notice: AtomicBool,
    draining: AtomicBool,
}

impl DirectActiveHook {
    fn new(
        handle: u64,
        actor_id: u64,
        direct: &Arc<sockets::DirectTcp>,
        actor: &Arc<ScheduledActor>,
        handler: u32,
        limit: usize,
        credit: u64,
        emit_passive_notice: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            handle,
            actor_id,
            direct: Arc::downgrade(direct),
            actor: Arc::downgrade(actor),
            handler: AtomicU32::new(handler),
            limit: AtomicUsize::new(limit),
            credit: AtomicU64::new(credit),
            emit_passive_notice: AtomicBool::new(emit_passive_notice),
            draining: AtomicBool::new(false),
        })
    }

    fn reconfigure(&self, handler: u32, limit: usize, credit: u64, emit_passive_notice: bool) {
        self.handler.store(handler, Ordering::Release);
        self.limit.store(limit, Ordering::Release);
        self.emit_passive_notice
            .store(emit_passive_notice, Ordering::Release);
        self.credit.store(credit, Ordering::Release);
    }

    fn is_active(&self) -> bool {
        self.credit.load(Ordering::Acquire) != 0
    }

    fn stop(&self) {
        self.credit.store(0, Ordering::Release);
        if let Some(direct) = self.direct.upgrade() {
            direct.cancel_direct_reader();
            direct.clear_hook();
        }
    }

    fn drive(self: &Arc<Self>) {
        if self.draining.swap(true, Ordering::AcqRel) {
            return;
        }
        loop {
            let cur_credit = self.credit.load(Ordering::Acquire);
            if cur_credit == 0 {
                break;
            }
            let Some(direct) = self.direct.upgrade() else {
                self.credit.store(0, Ordering::Release);
                break;
            };
            if direct.is_closed() || direct.is_materialized() {
                self.credit.store(0, Ordering::Release);
                break;
            }
            let Some(actor) = self.actor.upgrade().filter(|a| !a.is_closed()) else {
                self.credit.store(0, Ordering::Release);
                break;
            };
            let handler = self.handler.load(Ordering::Acquire);
            let limit = self.limit.load(Ordering::Acquire).max(1);
            let ticket = sockets::DirectReadTicket {
                invocation: self.handle,
                ordinal: 1,
            };
            let hook_clone = Arc::clone(self);
            match direct.try_read_or_arm_with(
                self.actor_id,
                limit,
                ticket,
                move || hook_clone as Arc<dyn sockets::DirectReadHook>,
                || None,
                celc_mir::sum_layout::SharedBytes::from_slice_pooled,
            ) {
                sockets::DirectReadArmWith::Immediate(bytes) => {
                    if bytes.is_empty() {
                        self.credit.store(0, Ordering::Release);
                        let args = crate::owned_async::DirectArgs::Many(vec![
                            Value::U64(self.handle),
                            Value::U64(2),
                            Value::Bytes(Default::default()),
                        ]);
                        let _ = actor.try_send_direct(handler, args, None);
                        break;
                    }
                    let args = crate::owned_async::DirectArgs::Many(vec![
                        Value::U64(self.handle),
                        Value::U64(0),
                        Value::Bytes(bytes),
                    ]);
                    if actor.try_send_direct(handler, args, None).is_err() {
                        // Mailbox backpressure or actor closed: stop arming so TCP
                        // receive window naturally applies backpressure.
                        break;
                    }
                    if cur_credit != u64::MAX {
                        let prev = self.credit.fetch_update(
                            Ordering::AcqRel,
                            Ordering::Acquire,
                            |c| if c == 0 || c == u64::MAX { None } else { Some(c - 1) },
                        );
                        match prev {
                            Ok(p) if p <= 1 => {
                                if self.emit_passive_notice.load(Ordering::Acquire) {
                                    let notice = crate::owned_async::DirectArgs::Many(vec![
                                        Value::U64(self.handle),
                                        Value::U64(1),
                                        Value::Bytes(Default::default()),
                                    ]);
                                    let _ = actor.try_send_direct(handler, notice, None);
                                }
                                break;
                            }
                            Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                }
                sockets::DirectReadArmWith::Armed | sockets::DirectReadArmWith::Fallback => break,
            }
        }
        self.draining.store(false, Ordering::Release);
    }
}

impl sockets::DirectReadHook for DirectActiveHook {
    fn on_direct_read(&self, _ticket: sockets::DirectReadTicket, _timed_out: bool, readable: bool) {
        if !readable || self.credit.load(Ordering::Acquire) == 0 {
            return;
        }
        // Re-upgrade self via DirectTcp's hook is unnecessary: drive directly using
        // a temporary Arc-free path? We only need `self` to re-arm; fetch the Arc
        // stored in the shard or drive once on the poller thread.
        let Some(direct) = self.direct.upgrade() else {
            self.credit.store(0, Ordering::Release);
            return;
        };
        if direct.is_closed() || direct.is_materialized() {
            self.credit.store(0, Ordering::Release);
            return;
        }
        let Some(actor) = self.actor.upgrade().filter(|a| !a.is_closed()) else {
            self.credit.store(0, Ordering::Release);
            return;
        };
        if self.draining.swap(true, Ordering::AcqRel) {
            return;
        }
        for _ in 0..16 {
            let cur_credit = self.credit.load(Ordering::Acquire);
            if cur_credit == 0 || direct.is_closed() || direct.is_materialized() || actor.is_closed() {
                break;
            }
            let handler = self.handler.load(Ordering::Acquire);
            let limit = self.limit.load(Ordering::Acquire).max(1);
            let ticket = sockets::DirectReadTicket {
                invocation: self.handle,
                ordinal: 1,
            };
            // Hook is already installed on `direct` via `ensure_hook` for `self.actor_id`;
            // closure is never invoked because `direct.hook_actor_id == self.actor_id`.
            struct NoopHook;
            impl sockets::DirectReadHook for NoopHook {
                fn on_direct_read(&self, _: sockets::DirectReadTicket, _: bool, _: bool) {}
            }
            match direct.try_read_or_arm_with(
                self.actor_id,
                limit,
                ticket,
                || Arc::new(NoopHook) as Arc<dyn sockets::DirectReadHook>,
                || None,
                celc_mir::sum_layout::SharedBytes::from_slice_pooled,
            ) {
                sockets::DirectReadArmWith::Immediate(bytes) => {
                    if bytes.is_empty() {
                        self.credit.store(0, Ordering::Release);
                        let args = crate::owned_async::DirectArgs::Many(vec![
                            Value::U64(self.handle),
                            Value::U64(2),
                            Value::Bytes(Default::default()),
                        ]);
                        let _ = actor.try_send_direct(handler, args, None);
                        break;
                    }
                    let args = crate::owned_async::DirectArgs::Many(vec![
                        Value::U64(self.handle),
                        Value::U64(0),
                        Value::Bytes(bytes),
                    ]);
                    if actor.try_send_direct(handler, args, None).is_err() {
                        break;
                    }
                    if cur_credit != u64::MAX {
                        let prev = self.credit.fetch_update(
                            Ordering::AcqRel,
                            Ordering::Acquire,
                            |c| if c == 0 || c == u64::MAX { None } else { Some(c - 1) },
                        );
                        match prev {
                            Ok(p) if p <= 1 => {
                                if self.emit_passive_notice.load(Ordering::Acquire) {
                                    let notice = crate::owned_async::DirectArgs::Many(vec![
                                        Value::U64(self.handle),
                                        Value::U64(1),
                                        Value::Bytes(Default::default()),
                                    ]);
                                    let _ = actor.try_send_direct(handler, notice, None);
                                }
                                break;
                            }
                            Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                }
                sockets::DirectReadArmWith::Armed | sockets::DirectReadArmWith::Fallback => break,
            }
        }
        self.draining.store(false, Ordering::Release);
    }
}

#[derive(Default)]
pub(super) struct Subscriptions {
    sockets: HashMap<u64, ReceiverState>,
    /// Tracks ONLY subscriptions that carry a deadline or shared budget scope so
    /// `check_all_scopes` is O(1) when all connections are unscoped (1M-conn safe).
    scoped: std::collections::HashSet<u64>,
    direct_active: HashMap<u64, Arc<DirectActiveHook>>,
    ready: VecDeque<u64>,
    reserved: usize,
    reads: HashMap<u64, u64>,
    calls: Vec<crate::scheduled_actor::Call>,
}
impl Subscriptions {
    pub(super) fn busy(&self, h: u64) -> bool {
        if self.direct_active.get(&h).is_some_and(|hook| hook.is_active()) {
            return true;
        }
        self.sockets
            .get(&h)
            .is_some_and(|s| !matches!(s.mode, Mode::Passive) || !s.events.is_empty())
    }
    pub(super) fn try_configure_direct(
        &mut self,
        effect: &Effect,
        shared: &Shared,
    ) -> Option<Result<Value, String>> {
        let [Value::U64(h), Value::U64(mode), Value::U64(count), Value::U64(packet), Value::U64(limit)] =
            effect.request().arguments.as_slice()
        else {
            return None;
        };
        // Native DirectPoller active path applies to unscoped raw plain-TCP DirectTcp sockets.
        if *packet != 0 || self.sockets.contains_key(h) {
            return None;
        }
        let options = effect.execution_options();
        if options.deadline.is_some() || options.shared.is_some() {
            return None;
        }
        let direct = shared.direct_sockets.get(*h)?;
        if direct.is_materialized() || direct.is_closed() || direct.is_tls() {
            return None;
        }
        let caller = match effect.socket_owner().upgrade() {
            Some(c) => c,
            None => return Some(Err("controller exited".into())),
        };
        if direct.owner_actor_id() != caller.id() {
            return Some(Err("active requires the controlling actor".into()));
        }
        let (credit, emit_passive_notice) = match (*mode, *count) {
            (0, 0) => (0u64, false),
            (1, 0) => (1u64, false),
            (2, 0) => (u64::MAX, false),
            (3, 1..=32767) => (*count, true),
            _ => return Some(Err("invalid active mode or count".into())),
        };
        if *limit == 0 || *limit > shared.config.max_bytes as u64 {
            return Some(Err("invalid active byte limit".into()));
        }
        let handler = if credit == 0 {
            0
        } else {
            match caller.tcp_event_handler() {
                Some(id) => id,
                None => {
                    return Some(Err(
                        "controller needs TcpEvent(socket:u64,kind:u64,data:Binary) with no return value"
                            .into(),
                    ))
                }
            }
        };
        let limit = *limit as usize;
        if credit == 0 {
            if let Some(hook) = self.direct_active.remove(h) {
                hook.stop();
            }
            direct.set_direct_enabled(true);
            return Some(Ok(Value::Bool(true)));
        }
        let hook = if let Some(existing) = self.direct_active.get(h) {
            existing.reconfigure(handler, limit, credit, emit_passive_notice);
            Arc::clone(existing)
        } else {
            // Clear any prior passive `ActorDirectReadHook` cached for the same `actor_id`
            // so `DirectTcp::ensure_hook` installs `DirectActiveHook` cleanly.
            direct.cancel_direct_reader();
            direct.clear_hook();
            let fresh = DirectActiveHook::new(
                *h,
                caller.id(),
                &direct,
                &caller,
                handler,
                limit,
                credit,
                emit_passive_notice,
            );
            self.direct_active.insert(*h, Arc::clone(&fresh));
            fresh
        };
        hook.drive();
        Some(Ok(Value::Bool(true)))
    }
    pub(super) fn remove_direct(&mut self, h: u64) {
        if let Some(hook) = self.direct_active.remove(&h) {
            hook.stop();
        }
    }
    pub(super) fn configure(
        &mut self,
        effect: &Effect,
        owners: &BTreeMap<u64, SocketOwner>,
        reactor: &mut sockets::Reactor,
        config: &Config,
    ) -> Result<Value, String> {
        let [Value::U64(h), Value::U64(mode), Value::U64(count), Value::U64(packet), Value::U64(limit)] =
            effect.request().arguments.as_slice()
        else {
            return Err("invalid active arguments".into());
        };
        let caller = effect.socket_owner().upgrade().ok_or("controller exited")?;
        if owners.get(h).is_none_or(|o| o.actor_id != caller.id()) {
            return Err("active requires the controlling actor".into());
        }
        let mut options = effect.execution_options();
        // The actor has a new mailbox turn for every event. Keep the origin's
        // resource budget and deadline. Admission installs a fresh call cancellation handle.
        options.cancel = None;
        let mode = match (mode, count) {
            (0, 0) => Mode::Passive,
            (1, 0) => Mode::Once,
            (2, 0) => Mode::Always,
            (3, 1..=32767) => Mode::Count(*count),
            _ => return Err("invalid active mode or count".into()),
        };
        let paused = matches!(mode, Mode::Passive);
        let packet = match packet {
            0 => Packet::Raw,
            1 => Packet::Line,
            2 => Packet::Frame2,
            4 => Packet::Frame4,
            _ => return Err("invalid active packet format".into()),
        };
        if *limit == 0 || *limit > config.max_bytes as u64 {
            return Err("invalid active byte limit".into());
        }
        let handler = if paused {
            0
        } else {
            caller.tcp_event_handler().ok_or(
                "controller needs TcpEvent(socket:u64,kind:u64,data:Binary) with no return value",
            )?
        };
        if self.sockets.get(h).is_none_or(|s| s.read.is_none()) && !reactor.can_start_read(*h) {
            return Err("active requires a connected stream without a passive read".into());
        }
        let limit = *limit as usize;
        let previous = self.sockets.get(h);
        let other_bytes = self.reserved - previous.map_or(0, ReceiverState::charge);
        if let Some(s) = self.sockets.get_mut(h) {
            if let Some(id) = s.read.take() {
                reactor.pause_read(id);
                self.reads.remove(&id);
            }
            s.mode = mode;
            s.packet = packet;
            s.limit = limit;
            if !paused {
                s.handler = handler;
                s.options = options;
            }
        } else if !paused {
            self.sockets.insert(
                *h,
                ReceiverState {
                    actor: Arc::downgrade(&caller),
                    options,
                    handler,
                    mode,
                    packet,
                    limit,
                    read: None,
                    events: VecDeque::new(),
                    queued_bytes: 0,
                    scheduled: false,
                },
            );
        }
        if let Some(s) = self.sockets.get_mut(h) {
            let has_scope = s.options.deadline.is_some() || s.options.shared.is_some();
            if has_scope {
                self.scoped.insert(*h);
            } else {
                self.scoped.remove(h);
            }
            self.reserved = other_bytes + s.charge();
            s.schedule(*h, &mut self.ready);
        }
        Ok(Value::Bool(true))
    }
    pub(super) fn complete(&mut self, id: u64, result: io::Result<sockets::Value>) {
        let Some(h) = self.reads.remove(&id) else {
            return;
        };
        let Some(s) = self.sockets.get_mut(&h) else {
            return;
        };
        self.reserved -= s.charge();
        s.read = None;
        match result {
            Ok(sockets::Value::Bytes(b)) if !b.is_empty() => s.data(h, b),
            Ok(sockets::Value::Frame(Some(b))) => s.data(h, b),
            Ok(sockets::Value::Bytes(_) | sockets::Value::Frame(None)) => {
                s.mode = Mode::Passive;
                s.push(h, 2, vec![]);
            }
            Err(e) => {
                s.mode = Mode::Passive;
                s.push(h, 3, e.to_string().into_bytes());
            }
            _ => unreachable!(),
        }
        self.reserved += s.charge();
        s.schedule(h, &mut self.ready);
    }
    // Socket ownership is already polled by the reactor. Wake parked reads there
    // when their subscription scope expires, without a second scan of all sockets.
    pub(super) fn check_scope(&mut self, h: u64, now: Instant, retiring: bool) {
        if let Some(s) = self.sockets.get_mut(&h) {
            if retiring || s.expired(now) {
                s.schedule(h, &mut self.ready);
            }
        }
    }
    pub(super) fn check_all_scopes(&mut self, now: Instant) {
        if self.scoped.is_empty() {
            return;
        }
        let mut stale = Vec::new();
        for &h in &self.scoped {
            if let Some(s) = self.sockets.get_mut(&h) {
                if s.expired(now) {
                    s.schedule(h, &mut self.ready);
                }
            } else {
                stale.push(h);
            }
        }
        for h in stale {
            self.scoped.remove(&h);
        }
    }
    pub(super) fn has_read(&self, id: u64) -> bool {
        self.reads.contains_key(&id)
    }
    pub(super) fn poll(
        &mut self,
        reactor: &mut sockets::Reactor,
        next: &mut u64,
        process: &crate::process::Context,
    ) {
        self.calls.retain(|call| {
            if matches!(call.receiver().try_recv(), Err(mpsc::TryRecvError::Empty)) {
                return true;
            }
            call.finish_scope();
            false
        });
        if process.requested() {
            for (&h, s) in &mut self.sockets {
                s.schedule(h, &mut self.ready);
            }
        }
        let now = Instant::now();
        for _ in 0..self.ready.len() {
            let h = self.ready.pop_front().unwrap();
            let s = self.sockets.get_mut(&h).unwrap();
            self.reserved -= s.charge();
            s.scheduled = false;
            if Self::poll_socket(
                h,
                s,
                reactor,
                next,
                process,
                &mut self.calls,
                &mut self.reads,
                now,
            ) {
                self.reserved += s.charge();
                if s.read.is_none() {
                    s.schedule(h, &mut self.ready);
                }
            } else {
                self.sockets.remove(&h);
                self.scoped.remove(&h);
            }
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn poll_socket(
        h: u64,
        s: &mut ReceiverState,
        reactor: &mut sockets::Reactor,
        next: &mut u64,
        process: &crate::process::Context,
        calls: &mut Vec<crate::scheduled_actor::Call>,
        reads: &mut HashMap<u64, u64>,
        now: Instant,
    ) -> bool {
        let Some(actor) = s.actor.upgrade().filter(|a| !a.is_closed()) else {
            if let Some(id) = s.read {
                reactor.pause_read(id);
                reads.remove(&id);
            }
            return false;
        };
        if s.expired(now) {
            if let Some(id) = s.read {
                reactor.pause_read(id);
                reads.remove(&id);
            }
            return false;
        }
        const ACTIVE_CALL_BATCH: usize = 256;
        while let Some(event) = s.events.pop_front() {
            let bytes = event.body.len();
            if s.options.shared.is_none() {
                // Fast lock-free direct inbox delivery: avoids per-event Call / mpsc::channel
                // allocation and the global 256 in-flight call ceiling for high-concurrency sockets.
                let retry_socket = event.socket;
                let retry_kind = event.kind;
                let retry_body = event.body.clone();
                let args = crate::owned_async::DirectArgs::Many(event.into_args());
                match actor.try_send_direct(s.handler, args, Some(s.options.clone())) {
                    Ok(()) => {
                        s.queued_bytes -= bytes;
                    }
                    Err(Fault::Cancelled) => {
                        return false;
                    }
                    Err(_) => {
                        // Mailbox backpressure or transient refusal; restore event and retry next poll.
                        s.events.push_front(SocketEvent {
                            socket: retry_socket,
                            kind: retry_kind,
                            body: retry_body,
                        });
                        return !process.requested();
                    }
                }
                continue;
            }
            if calls.len() >= ACTIVE_CALL_BATCH {
                s.events.push_front(event);
                return true;
            }
            match actor.admit_tcp_event(s.handler, event.into_args(), s.options.clone()) {
                Ok(call) => {
                    calls.push(call);
                    s.queued_bytes -= bytes;
                }
                Err(rejected) => {
                    s.events
                        .push_front(SocketEvent::from_args(rejected.arguments));
                    return !process.requested() && !matches!(rejected.fault, Fault::Cancelled);
                }
            }
        }
        if matches!(s.mode, Mode::Passive) {
            return false;
        }
        if process.requested() {
            if let Some(id) = s.read {
                reactor.pause_read(id);
                reads.remove(&id);
            }
            return false;
        }
        if s.read.is_none() {
            let id = *next;
            let Some(after) = next.checked_add(1) else {
                return false;
            };
            *next = after;
            let request = match s.packet {
                Packet::Raw => sockets::Request::Read(h, s.limit),
                Packet::Line => sockets::Request::ReadLine(h, s.limit),
                Packet::Frame2 => sockets::Request::ReadFrame2(h, s.limit),
                Packet::Frame4 => sockets::Request::ReadFrame(h, s.limit),
            };
            match reactor.active_read(id, request) {
                Ok(()) => {
                    reads.insert(id, h);
                    s.read = Some(id);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => {
                    s.mode = Mode::Passive;
                    s.push(h, 3, e.to_string().into_bytes());
                }
            }
        }
        true
    }
}
