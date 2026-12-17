use super::*;
use std::any::Any;
use tokio::sync::oneshot;

mod http2;
mod http3;
mod http_fields;
mod ws;
mod udp;
mod port;

#[repr(align(64))]
struct ProtocolShard {
    entries: std::sync::RwLock<HashMap<u64, Entry, std::hash::BuildHasherDefault<FastU64Hasher>>>,
}

struct ProtocolTable {
    shards: Box<[ProtocolShard]>,
    shard_mask: usize,
    count: AtomicUsize,
}

impl Default for ProtocolTable {
    fn default() -> Self {
        Self::for_workers(16)
    }
}

impl ProtocolTable {
    fn for_workers(workers: usize) -> Self {
        let count = socket_shards_for_workers(workers);
        let shards = (0..count)
            .map(|_| ProtocolShard {
                entries: std::sync::RwLock::new(HashMap::default()),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            shards,
            shard_mask: count - 1,
            count: AtomicUsize::new(0),
        }
    }

    #[inline]
    fn shard(&self, id: u64) -> &ProtocolShard {
        let h = id.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        &self.shards[((h ^ (h >> 32)) as usize) & self.shard_mask]
    }

    fn contains_key(&self, id: u64) -> bool {
        self.shard(id)
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&id)
    }

    fn len(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    fn clear(&self) {
        for shard in &self.shards {
            let mut map = shard.entries.write().unwrap_or_else(|e| e.into_inner());
            let removed = map.len();
            map.clear();
            if removed != 0 {
                self.count.fetch_sub(removed, Ordering::Relaxed);
            }
        }
    }
}

type Resources = Arc<ProtocolTable>;

/// Close the selected handles and their accepted request streams. Accepted
/// connections have their own lifetime independent of the listener.
fn retire_entries(table: &Resources, predicate: impl Fn(u64, &Entry) -> bool) {
    let mut retired = std::collections::HashSet::new();
    for shard in &table.shards {
        let map = shard.entries.read().unwrap_or_else(|e| e.into_inner());
        for (&id, e) in map.iter() {
            if predicate(id, e) {
                retired.insert(id);
            }
        }
    }
    if retired.is_empty() {
        return;
    }
    for shard in &table.shards {
        let mut map = shard.entries.write().unwrap_or_else(|e| e.into_inner());
        let before = map.len();
        map.retain(|&id, e| {
            if retired.contains(&id) || e.parent.is_some_and(|parent| retired.contains(&parent)) {
                e.closed.send_replace(true);
                false
            } else {
                true
            }
        });
        let removed = before - map.len();
        if removed != 0 {
            table.count.fetch_sub(removed, Ordering::Relaxed);
        }
    }
}

type Payload = Arc<dyn Any + Send + Sync>;
struct Entry {
    _slot: sockets::SocketSlot,
    module: &'static str,
    owner: Option<Arc<SocketOwner>>,
    payload: Payload,
    parent: Option<u64>,
    children: Vec<u64>,
    closed: tokio::sync::watch::Sender<bool>,
}
/// Resources created by this operation stay provisional until publication.
pub(super) struct Context {
    table: Resources,
    module: &'static str,
    owner: Option<Arc<SocketOwner>>,
    parent: Option<u64>,
    slots: sockets::SocketSlots,
    bytes: usize,
    created: Vec<u64>,
    owner_only: bool,
}

impl Context {
    fn owns(&self, entry: &Entry) -> bool {
        match (&self.owner, &entry.owner) {
            (Some(caller), Some(owner)) => caller.actor_id == owner.actor_id,
            (None, None) => true,
            _ => false,
        }
    }

    fn limit(&self) -> usize {
        self.bytes
    }
    fn insert<T: Any + Send + Sync>(&mut self, value: T) -> Result<Value, String> {
        let slot = self.slots.acquire().map_err(|e| e.to_string())?;
        if self.parent.is_some_and(|id| !self.table.contains_key(id)) {
            return Err("parent session closed".into());
        }
        let entry = Entry {
            _slot: slot,
            module: self.module,
            owner: self.owner.clone(),
            payload: Arc::new(value),
            parent: self.parent,
            children: Vec::new(),
            closed: tokio::sync::watch::channel(false).0,
        };
        let id = loop {
            let candidate = getrandom::u64().map_err(|err| err.to_string())? | (1 << 63);
            let mut map = self
                .table
                .shard(candidate)
                .entries
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if let std::collections::hash_map::Entry::Vacant(vacant) = map.entry(candidate) {
                vacant.insert(entry);
                self.table.count.fetch_add(1, Ordering::Relaxed);
                break candidate;
            }
        };
        if let Some(pid) = self.parent {
            let attached = {
                let mut pmap = self
                    .table
                    .shard(pid)
                    .entries
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(parent_entry) = pmap.get_mut(&pid) {
                    parent_entry.children.push(id);
                    true
                } else {
                    false
                }
            };
            if !attached {
                let mut map = self
                    .table
                    .shard(id)
                    .entries
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(removed) = map.remove(&id) {
                    removed.closed.send_replace(true);
                    self.table.count.fetch_sub(1, Ordering::Relaxed);
                }
                return Err("parent session closed".into());
            }
        }
        self.created.push(id);
        Ok(Value::U64(id))
    }
    fn get<T: Any + Send + Sync>(&self, id: u64) -> Result<Arc<T>, String> {
        self.table
            .shard(id)
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .filter(|entry| entry.module == self.module && (!self.owner_only || self.owns(entry)))
            .and_then(|entry| entry.payload.clone().downcast::<T>().ok())
            .ok_or_else(|| "unknown protocol handle or incorrect handle kind".into())
    }
    fn close(&self, id: u64) -> Result<bool, String> {
        let children = {
            let mut map = self
                .table
                .shard(id)
                .entries
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let Some(entry) = map.get(&id).filter(|entry| entry.module == self.module) else {
                return Ok(false);
            };
            if !self.owns(entry) {
                return Err("only the controlling Actor can close this protocol handle".into());
            }
            if let Some(removed) = map.remove(&id) {
                removed.closed.send_replace(true);
                self.table.count.fetch_sub(1, Ordering::Relaxed);
                removed.children
            } else {
                Vec::new()
            }
        };
        // W4-02: Close only tracked child streams in O(deg) instead of write-locking all shards.
        for child_id in children {
            let mut map = self
                .table
                .shard(child_id)
                .entries
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(removed) = map.remove(&child_id) {
                removed.closed.send_replace(true);
                self.table.count.fetch_sub(1, Ordering::Relaxed);
            }
        }
        Ok(true)
    }
    #[cfg(test)]
    fn test(module: &'static str, limit: usize) -> Self {
        Self {
            table: Default::default(),
            module,
            owner: None,
            parent: None,
            slots: sockets::SocketSlots::new(32),
            bytes: limit,
            created: vec![],
            owner_only: false,
        }
    }
    pub(super) fn publish(&mut self) {
        self.created.clear();
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        if !self.created.is_empty() {
            retire_entries(&self.table, |id, _| self.created.contains(&id));
        }
    }
}

struct Pending {
    job: Job,
    task: tokio::task::JoinHandle<()>,
    receiver: oneshot::Receiver<(Result<Value, String>, Context)>,
    cancel_handle: Option<(u64, &'static str, u64)>,
}
const RETIRE_SWEEP_INTERVAL: Duration = Duration::from_millis(100);

pub(super) struct Driver {
    table: Resources,
    slots: sockets::SocketSlots,
    workers: usize,
    pending: Vec<Pending>,
    next_retire_sweep: Instant,
    active_ports: Arc<AtomicUsize>,
}
impl Driver {
    pub(super) fn new(slots: sockets::SocketSlots, workers: usize) -> Self {
        Self {
            table: Arc::new(ProtocolTable::for_workers(workers)),
            slots,
            workers: workers.max(1),
            pending: vec![],
            next_retire_sweep: Instant::now() + RETIRE_SWEEP_INTERVAL,
            active_ports: Arc::new(AtomicUsize::new(0)),
        }
    }
    pub(super) fn observer_page(&self,after:Option<u64>,limit:usize)->Option<Vec<ObserverResource>>{
        let mut items=Vec::new();
        for shard in &self.table.shards{
            let map=shard.entries.try_read().ok()?;
            for (&id,e) in map.iter(){
                if after.is_none_or(|cursor|id>cursor){
                    items.push((id,ObserverResource::Port{id,owner:e.owner.as_ref().map(|o|o.actor_id),protocol:e.module,parent:e.parent}));
                }
            }
        }
        items.sort_unstable_by_key(|(id,_)|*id);
        items.truncate(limit);
        Some(items.into_iter().map(|(_,res)|res).collect())
    }
    pub(super) fn len(&self) -> usize {
        self.table.len()
    }
    pub(super) fn retire(&self, actor: u64) {
        retire_entries(&self.table, |_, e| {
            e.owner.as_ref().is_some_and(|o| o.actor_id == actor)
        });
    }
    pub(super) fn adopt(&self, source: u64, owner: SocketOwner) -> Context {
        let owner = Arc::new(owner);
        let mut adopted = Vec::new();
        for shard in &self.table.shards {
            let mut map = shard.entries.write().unwrap_or_else(|e| e.into_inner());
            for (&id, entry) in map.iter_mut() {
                if entry
                    .owner
                    .as_ref()
                    .is_some_and(|entry| entry.actor_id == source)
                {
                    entry.owner = Some(owner.clone());
                    adopted.push(id);
                }
            }
        }
        // Reuse the publication guard so cancellation closes adopted resources.
        Context {
            table: self.table.clone(),
            module: "",
            owner: Some(owner),
            parent: None,
            slots: self.slots.clone(),
            bytes: 0,
            created: adopted,
            owner_only: false,
        }
    }
    pub(super) fn submit(&mut self, mut job: Job, replies: &mut VecDeque<Completed>) {
        if !job.effect.begin_submission() {
            return;
        }
        let runtime = match shared_protocol_runtime(self.workers) {
            Ok(runtime) => runtime,
            Err(e) => {
                if let Some(reply) = complete(job, Err(e)) {
                    replies.push_back(reply);
                }
                return;
            }
        };
        let (module, op) = job
            .effect
            .request()
            .callee
            .strip_prefix("std::")
            .unwrap()
            .split_once("::")
            .unwrap();
        let module = match module {
            "ws" => "ws",
            "udp" => "udp",
            "port" => "port",
            "http2" => "http2",
            "http3" => "http3",
            _ => unreachable!(),
        };
        let op = op.to_owned();
        let args = job.effect.take_arguments();
        let shared = &job.permit.shared;
        let owner_only = matches!(
            (module, op.as_str()),
            ("ws", "recv" | "send") | (_, "read_request" | "respond")
        );
        let owner = Arc::new(SocketOwner::for_effect(
            &job.effect,
            job.effect.socket_owner(),
        ));
        let mut cx = Context {
            table: self.table.clone(),
            module,
            owner: Some(owner.clone()),
            parent: if op == "accept_request" {
                match args.first() {
                    Some(Value::U64(h)) => Some(*h),
                    _ => None,
                }
            } else {
                None
            },
            slots: self.slots.clone(),
            bytes: shared.config.max_bytes,
            created: vec![],
            owner_only,
        };
        let (watched, cancel_handle) = match args.first() {
            Some(Value::U64(id)) if op != "close" => self
                .table
                .shard(*id)
                .entries
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(id)
                .filter(|entry| entry.module == module && (!owner_only || cx.owns(entry)))
                .map_or((None, None), |entry| {
                    (
                        Some(entry.closed.clone()),
                        owner_only.then_some((*id, module, owner.actor_id)),
                    )
                }),
            _ => (None, None),
        };
        let (tx, receiver) = oneshot::channel();
        let wake = shared.waker.clone();
        let port_policy = port::PortPolicy {
            allowed_ports: shared.config.allowed_ports.clone(),
            max_ports: shared.config.max_ports,
            active_ports: self.active_ports.clone(),
        };
        let reservation = job.permit.clone();
        let task = runtime.spawn(async move {
            let _reservation = reservation;
            let result = if op == "close" {
                match args.as_slice() {
                    [Value::U64(id)] => cx.close(*id).map(Value::Bool),
                    _ => Err("close requires a handle".into()),
                }
            } else {
                let cancelled = async {
                    if let Some(sender) = watched {
                        let mut signal = sender.subscribe();
                        let _ = signal.wait_for(|closed| *closed).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                };
                let operation = async {
                    match module {
                        "udp" => udp::run(&mut cx, &op, args).await,
                        "port" => port::run(&mut cx, &port_policy, &op, args).await,
                        "ws" => ws::run(&mut cx, &op, args).await,
                        "http2" => http2::run(&mut cx, &op, args).await,
                        _ => http3::run(&mut cx, &op, args).await,
                    }
                };
                tokio::select! {
                    biased;
                    _ = cancelled => Err("protocol handle was closed".into()),
                    result = operation => result,
                }
            };
            let _ = tx.send((result, cx));
            let _ = wake.wake();
        });
        self.pending.push(Pending {
            job,
            task,
            receiver,
            cancel_handle,
        });
    }
    pub(super) fn poll(&mut self, replies: &mut VecDeque<Completed>) {
        use oneshot::error::TryRecvError;
        let now = Instant::now();
        if now >= self.next_retire_sweep {
            self.next_retire_sweep = now + RETIRE_SWEEP_INTERVAL;
            retire_entries(&self.table, |_, e| {
                e.owner.as_ref().is_some_and(|o| o.expired())
            });
        }
        let mut i = 0;
        while i < self.pending.len() {
            let item = &mut self.pending[i];
            let cancelled = !live(&item.job.permit.shared, &item.job.effect)
                || Instant::now() >= item.job.deadline;
            let answer = if cancelled {
                Err(TryRecvError::Closed)
            } else {
                item.receiver.try_recv()
            };
            if matches!(answer, Err(TryRecvError::Empty)) {
                i += 1;
                continue;
            }
            let item = self.pending.swap_remove(i);
            match answer {
                Ok((result, context)) => {
                    let success = result.is_ok();
                    if let Some(mut reply) = complete(item.job, result) {
                        if success {
                            reply.protocol = Some(context);
                        }
                        replies.push_back(reply);
                    }
                }
                Err(_) => {
                    item.task.abort();
                    if let Some((id, module, actor)) = item.cancel_handle {
                        retire_entries(&self.table, |key, entry| {
                            key == id
                                && entry.module == module
                                && entry
                                    .owner
                                    .as_ref()
                                    .is_some_and(|owner| owner.actor_id == actor)
                        });
                    }
                    if let Some(reply) = complete(
                        item.job,
                        Err("protocol operation cancelled or timed out".into()),
                    ) {
                        replies.push_back(reply);
                    }
                }
            }
        }
    }
}
impl Drop for Driver {
    fn drop(&mut self) {
        for p in self.pending.drain(..) {
            p.task.abort();
            p.job.effect.cancel_wait();
        }
        self.table.clear();
    }
}

/// Process-wide shared Tokio runtime for protocol I/O drivers.
/// Only the first caller's `workers` count configures the pool size; subsequent
/// `Driver` instances in the same process reuse that runtime rather than spawning
/// duplicate Tokio worker pools.
fn shared_protocol_runtime(workers: usize) -> Result<&'static tokio::runtime::Runtime, String> {
    static RUNTIME: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> =
        std::sync::OnceLock::new();
    let threads = workers.max(1);
    match RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .thread_name("cel-protocol")
            .build()
            .map_err(|e| e.to_string())
    }) {
        Ok(runtime) => Ok(runtime),
        Err(e) => Err(e.clone()),
    }
}

pub(super) fn admission(effect: &Effect, config: &Config) -> Result<usize, Fault> {
    let req = effect.request();
    let (params, out) = builtins::protocol_signature(&req.callee)
        .ok_or_else(|| invalid("unknown protocol operation"))?;
    let binaries = || ValueShape::Vector(Box::new(ValueShape::Binary));
    let shape = match out {
        "u64" => ValueShape::U64,
        "String" => ValueShape::HeapText,
        "bool" => ValueShape::Bool,
        "Binary" => ValueShape::Binary,
        "Vec<Binary>" => binaries(),
        "{String,u64}" => ValueShape::tuple([ValueShape::HeapText, ValueShape::U64]),
        "{String,u64,Binary}" => ValueShape::tuple([ValueShape::HeapText, ValueShape::U64, ValueShape::Binary]),
        _ => return Err(invalid("protocol result type")),
    };
    if req.result_shape.as_deref()
        != Some(&ValueShape::Result(
            Box::new(shape),
            Box::new(ValueShape::HeapText),
        ))
        || params.len() != req.arguments.len()
    {
        return Err(invalid("protocol signature mismatch"));
    }
    let mut size = 128;
    for ((field, kind), v) in params.iter().zip(&req.arguments) {
        size += match (*kind, v) {
            ("u64", Value::U64(_)) => 8,
            ("String", Value::Text(text))
                if text.len()
                    <= if matches!(*field, "certificate" | "key" | "ca") {
                        1024 * 1024
                    } else {
                        65536
                    } =>
            {
                text.len()
            }
            ("Binary", Value::Bytes(b)) if b.len() <= config.max_bytes => b.len(),
            ("Vec<String>", Value::Vector { elements, .. }) if elements.len() <= 32 => {
                let mut total = 0;
                for v in elements {
                    let Value::Text(s) = v else {
                        return Err(invalid("expected protocol name"));
                    };
                    if s.len() > 4096 {
                        return Err(invalid("protocol/port string argument exceeds 4096 bytes"));
                    }
                    total += s.len();
                }
                total
            }
            ("Vec<Binary>", Value::Vector { elements, .. }) if elements.len() <= 1024 => {
                let mut total = 0;
                for v in elements {
                    let Value::Bytes(b) = v else {
                        return Err(invalid("header must be binary"));
                    };
                    total += b.len();
                    if total > 256 * 1024 {
                        return Err(invalid("headers exceed 256KiB"));
                    }
                }
                total
            }
            _ => return Err(invalid("protocol argument type or size limit")),
        };
    }
    if matches!(out, "Binary" | "Vec<Binary>" | "{String,u64,Binary}") {
        size += config.max_bytes + 16384;
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_table_sharded_distribution_and_clear_semantics() {
        let table = Arc::new(ProtocolTable::for_workers(8));
        assert!(table.shards.len().is_power_of_two());
        assert_eq!(table.len(), 0);
        let slots = sockets::SocketSlots::new(128);

        let mut parent_ctx = Context {
            table: Arc::clone(&table),
            module: "http2",
            owner: None,
            parent: None,
            slots: slots.clone(),
            bytes: 4096,
            created: vec![],
            owner_only: false,
        };
        let Value::U64(parent_id) = parent_ctx.insert(0u64).unwrap() else { panic!("parent handle"); };
        let mut unrelated_ids = Vec::new();
        for i in 0..4u64 {
            let Value::U64(uid) = parent_ctx.insert(1000 + i).unwrap() else { panic!("unrelated handle"); };
            unrelated_ids.push(uid);
        }
        parent_ctx.publish();

        // Register 32 child streams under parent_id spread across multiple shards.
        let mut child_ctx = Context {
            table: Arc::clone(&table),
            module: "http2",
            owner: None,
            parent: Some(parent_id),
            slots: slots.clone(),
            bytes: 4096,
            created: vec![],
            owner_only: false,
        };
        let mut child_ids = Vec::new();
        let mut child_shards = std::collections::HashSet::new();
        for i in 0..32u64 {
            let Value::U64(cid) = child_ctx.insert(i).unwrap() else { panic!("child handle"); };
            child_shards.insert(table.shard(cid) as *const ProtocolShard as usize);
            child_ids.push(cid);
        }
        child_ctx.publish();
        assert!(child_shards.len() >= 2, "child streams should span multiple shards");
        assert_eq!(table.len(), 1 + unrelated_ids.len() + child_ids.len());

        // Real Context::close(parent_id) removes parent + all 32 children across shards in O(deg),
        // leaving unrelated handles intact.
        assert_eq!(parent_ctx.close(parent_id).unwrap(), true);
        assert!(!table.contains_key(parent_id));
        for &cid in &child_ids {
            assert!(!table.contains_key(cid), "child stream {cid} should be closed with parent");
        }
        for &uid in &unrelated_ids {
            assert!(table.contains_key(uid), "unrelated handle {uid} must remain open");
        }
        assert_eq!(table.len(), unrelated_ids.len());
        // Closing an already-closed parent is a no-op returning false.
        assert_eq!(parent_ctx.close(parent_id).unwrap(), false);

        table.clear();
        assert_eq!(table.len(), 0);
    }
}
