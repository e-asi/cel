//! Capability-relative transactional disk storage. Each operation commits
//! atomically with immediate durability; uncommitted pages are recovered by
//! redb when reopening a database after an unclean process exit.
use super::*;
use arc_swap::{ArcSwap, ArcSwapOption};
use celc_mir::sum_layout::SharedBytes;
use redb::{Database, ReadOnlyTable, ReadableDatabase, ReadableTable, TableDefinition};

const META: TableDefinition<&str, u64> = TableDefinition::new("cel.meta.v1");
const ROWS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("cel.rows.v1");
const LOG: TableDefinition<u64, &[u8]> = TableDefinition::new("cel.log.v1");
type Error = Box<dyn std::error::Error + Send + Sync>;

enum CachedReadTable {
    Rows(ReadOnlyTable<&'static [u8], &'static [u8]>),
    Log(ReadOnlyTable<u64, &'static [u8]>),
}

struct CachedReadTxn {
    gen: u64,
    table: CachedReadTable,
}

enum PendingWriteOp {
    Put { key: Vec<u8>, value: Vec<u8> },
    Remove { key: Vec<u8> },
    Append { value: Vec<u8> },
}

enum PendingWriteReply {
    Bool(bool),
    Seq(u64),
}

struct PendingWrite {
    op: PendingWriteOp,
    result: Arc<crate::OneShotSlot<Result<PendingWriteReply, String>>>,
}

#[derive(Default)]
struct WriteQueue {
    items: Vec<PendingWrite>,
    has_next_leader: bool,
}

struct Store {
    db: Database,
    log: bool,
    write_gen: AtomicU64,
    next_log_seq: AtomicU64,
    cached_read: ArcSwapOption<CachedReadTxn>,
    commit_lock: Mutex<()>,
    write_queue: Mutex<WriteQueue>,
}

impl Store {
    #[cold]
    fn refresh_read_txn(&self, gen: u64) -> Result<Arc<CachedReadTxn>, Error> {
        let txn = self.db.begin_read()?;
        let table = if self.log {
            CachedReadTable::Log(txn.open_table(LOG)?)
        } else {
            CachedReadTable::Rows(txn.open_table(ROWS)?)
        };
        let fresh = Arc::new(CachedReadTxn { gen, table });
        // Only cache if no concurrent write raced while opening the read transaction.
        if self.write_gen.load(Ordering::Acquire) == gen {
            self.cached_read.store(Some(Arc::clone(&fresh)));
        }
        Ok(fresh)
    }

    #[inline(always)]
    fn with_rows_table<R>(
        &self,
        f: impl FnOnce(&ReadOnlyTable<&'static [u8], &'static [u8]>) -> Result<R, Error>,
    ) -> Result<R, Error> {
        let gen = self.write_gen.load(Ordering::Acquire);
        let cur = self.cached_read.load();
        if let Some(cached) = cur.as_ref() {
            if cached.gen == gen {
                if let CachedReadTable::Rows(table) = &cached.table {
                    return f(table);
                }
            }
        }
        drop(cur);
        let fresh = self.refresh_read_txn(gen)?;
        match &fresh.table {
            CachedReadTable::Rows(table) => f(table),
            CachedReadTable::Log(_) => Err("operation does not match store type".into()),
        }
    }

    #[inline(always)]
    fn with_log_table<R>(
        &self,
        f: impl FnOnce(&ReadOnlyTable<u64, &'static [u8]>) -> Result<R, Error>,
    ) -> Result<R, Error> {
        let gen = self.write_gen.load(Ordering::Acquire);
        let cur = self.cached_read.load();
        if let Some(cached) = cur.as_ref() {
            if cached.gen == gen {
                if let CachedReadTable::Log(table) = &cached.table {
                    return f(table);
                }
            }
        }
        drop(cur);
        let fresh = self.refresh_read_txn(gen)?;
        match &fresh.table {
            CachedReadTable::Log(table) => f(table),
            CachedReadTable::Rows(_) => Err("operation does not match store type".into()),
        }
    }

    #[inline]
    fn release_read_cache_if_present(&self) {
        if self.cached_read.load().is_some() {
            self.cached_read.store(None);
        }
    }

    #[inline]
    fn bump_write_gen(&self) {
        self.write_gen.fetch_add(1, Ordering::AcqRel);
        self.release_read_cache_if_present();
    }

    #[allow(clippy::type_complexity)]
    fn commit_batch_locked(
        &self,
        direct: Option<(&[u8], Option<&[u8]>, bool)>, // (key_or_val, opt_val_for_put, is_append)
        batch: Vec<PendingWrite>,
    ) -> Result<Option<PendingWriteReply>, String> {
        // Release any cached read transaction before committing so redb can
        // immediately reclaim freed pages without MVCC pinning.
        self.release_read_cache_if_present();
        let txn = match self.db.begin_write() {
            Ok(t) => t,
            Err(e) => {
                let err = e.to_string();
                for item in batch {
                    let _ = item.result.complete(Err(err.clone()));
                }
                return Err(err);
            }
        };
        let mut direct_reply: Option<PendingWriteReply> = None;
        let mut batch_replies: Vec<PendingWriteReply> = Vec::with_capacity(batch.len());
        let mut next_seq_update: Option<u64> = None;
        let exec_res: Result<(), String> = (|| {
            if self.log {
                let mut table = txn.open_table(LOG).map_err(|e| e.to_string())?;
                let mut seq = self.next_log_seq.load(Ordering::Acquire);
                if let Some((val, _, true)) = direct {
                    let next = seq
                        .checked_add(1)
                        .ok_or_else(|| "log index exhausted".to_string())?;
                    table.insert(seq, val).map_err(|e| e.to_string())?;
                    direct_reply = Some(PendingWriteReply::Seq(seq));
                    seq = next;
                }
                for item in &batch {
                    let PendingWriteOp::Append { value } = &item.op else {
                        return Err("operation does not match store type".to_string());
                    };
                    let next = seq
                        .checked_add(1)
                        .ok_or_else(|| "log index exhausted".to_string())?;
                    table
                        .insert(seq, value.as_slice())
                        .map_err(|e| e.to_string())?;
                    batch_replies.push(PendingWriteReply::Seq(seq));
                    seq = next;
                }
                next_seq_update = Some(seq);
            } else {
                let mut table = txn.open_table(ROWS).map_err(|e| e.to_string())?;
                if let Some((key, opt_val, false)) = direct {
                    if let Some(val) = opt_val {
                        table.insert(key, val).map_err(|e| e.to_string())?;
                        direct_reply = Some(PendingWriteReply::Bool(true));
                    } else {
                        let existed = table.remove(key).map_err(|e| e.to_string())?.is_some();
                        direct_reply = Some(PendingWriteReply::Bool(existed));
                    }
                }
                for item in &batch {
                    match &item.op {
                        PendingWriteOp::Put { key, value } => {
                            table
                                .insert(key.as_slice(), value.as_slice())
                                .map_err(|e| e.to_string())?;
                            batch_replies.push(PendingWriteReply::Bool(true));
                        }
                        PendingWriteOp::Remove { key } => {
                            let existed = table
                                .remove(key.as_slice())
                                .map_err(|e| e.to_string())?
                                .is_some();
                            batch_replies.push(PendingWriteReply::Bool(existed));
                        }
                        PendingWriteOp::Append { .. } => {
                            return Err("operation does not match store type".to_string());
                        }
                    }
                }
            }
            Ok(())
        })();
        if let Err(err) = exec_res {
            for item in batch {
                let _ = item.result.complete(Err(err.clone()));
            }
            return Err(err);
        }
        if let Err(e) = txn.commit() {
            let err = e.to_string();
            for item in batch {
                let _ = item.result.complete(Err(err.clone()));
            }
            return Err(err);
        }
        if let Some(next) = next_seq_update {
            self.next_log_seq.store(next, Ordering::Release);
        }
        self.bump_write_gen();
        for (item, rep) in batch.into_iter().zip(batch_replies) {
            let _ = item.result.complete(Ok(rep));
        }
        Ok(direct_reply)
    }

    fn execute_write_group_commit(
        &self,
        direct: (&[u8], Option<&[u8]>, bool),
        make_pending: impl FnOnce() -> PendingWriteOp,
    ) -> Result<PendingWriteReply, String> {
        // Fast path: uncontended single writer avoids all queue/Arc allocations.
        if let Ok(_guard) = self.commit_lock.try_lock() {
            let queued = {
                let mut q = self.write_queue.lock().unwrap_or_else(|e| e.into_inner());
                if q.items.is_empty() {
                    Vec::new()
                } else {
                    std::mem::take(&mut q.items)
                }
            };
            return self
                .commit_batch_locked(Some(direct), queued)
                .map(|r| r.expect("direct write reply"));
        }
        // Contended path: enqueue into write_queue. Elect at most ONE next leader
        // to wait on `commit_lock`; all other followers park directly on their own
        // `OneShotSlot` and wake in parallel without a `commit_lock` convoy.
        let slot = Arc::new(crate::OneShotSlot::new());
        let is_next_leader = {
            let mut q = self.write_queue.lock().unwrap_or_else(|e| e.into_inner());
            q.items.push(PendingWrite {
                op: make_pending(),
                result: Arc::clone(&slot),
            });
            if !q.has_next_leader {
                q.has_next_leader = true;
                true
            } else {
                false
            }
        };
        if !is_next_leader {
            return slot
                .recv()
                .unwrap_or_else(|_| Err("group commit leader disconnected".to_string()));
        }
        let _guard = self.commit_lock.lock().unwrap_or_else(|e| e.into_inner());
        let batch = {
            let mut q = self.write_queue.lock().unwrap_or_else(|e| e.into_inner());
            q.has_next_leader = false;
            std::mem::take(&mut q.items)
        };
        if !batch.is_empty() {
            let _ = self.commit_batch_locked(None, batch);
        }
        slot.recv()
            .unwrap_or_else(|_| Err("group commit batch missing result".to_string()))
    }
}

pub(super) struct Stores {
    entries: ArcSwap<HashMap<u64, Arc<Store>>>,
    write_lock: Mutex<()>,
}

impl Default for Stores {
    fn default() -> Self {
        Self {
            entries: ArcSwap::from_pointee(HashMap::new()),
            write_lock: Mutex::new(()),
        }
    }
}

impl Stores {
    pub(super) fn close(&self, id: u64) -> bool {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.entries.load();
        if !cur.contains_key(&id) {
            return false;
        }
        let mut next = (**cur).clone();
        let removed = next.remove(&id);
        self.entries.store(Arc::new(next));
        if let Some(store) = removed {
            store.bump_write_gen();
        }
        true
    }

    pub(super) fn close_all(&self) -> usize {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let prev = self.entries.swap(Arc::new(HashMap::new()));
        for store in prev.values() {
            store.bump_write_gen();
        }
        prev.len()
    }

    fn open(&self, shared: &Shared, name: &str, log: bool, keypos: u64) -> Result<Value, Error> {
        // Reserve admission before creating or modifying a file. Open is rare
        // and serialized so concurrent callers cannot both take the final slot.
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let root = &shared.config.root;
        let path = filesystem::relative(root, name, true)?;
        let dir = filesystem::root_dir(shared)?;
        let mut options = cap_std::fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        if dir.metadata(path).is_ok_and(|m| !m.is_file()) {
            return Err("expected regular database file".into());
        }
        let file = dir.open_with(path, &options)?.into_std();
        if !file.metadata()?.is_file() {
            return Err("expected regular database file".into());
        }
        let db = Database::builder()
            .set_cache_size(16 * 1024 * 1024)
            .create_file(file)?;
        let write = db.begin_write()?;
        {
            let mut meta = write.open_table(META)?;
            let kind = u64::from(log);
            let saved = meta.get("kind")?.map(|v| v.value());
            if let Some(saved) = saved {
                if saved != kind || meta.get("keypos")?.map(|v| v.value()) != Some(keypos) {
                    return Err("store kind or key position differs".into());
                }
            } else {
                meta.insert("kind", kind)?;
                meta.insert("keypos", keypos)?;
            }
            if log {
                write.open_table(LOG)?;
            } else {
                write.open_table(ROWS)?;
            }
        }
        write.commit()?;
        let initial_log_seq = if log {
            let r = db.begin_read()?;
            let t = r.open_table(LOG)?;
            let seq = match t.last()? {
                Some((k, _)) => k.value().saturating_add(1),
                None => 0,
            };
            seq
        } else {
            0
        };
        let cur = self.entries.load();
        let id = loop {
            let id = getrandom::u64()?;
            if !cur.contains_key(&id) {
                break id;
            }
        };
        let mut next = (**cur).clone();
        next.insert(
            id,
            Arc::new(Store {
                db,
                log,
                write_gen: AtomicU64::new(0),
                next_log_seq: AtomicU64::new(initial_log_seq),
                cached_read: ArcSwapOption::empty(),
                commit_lock: Mutex::new(()),
                write_queue: Mutex::new(WriteQueue::default()),
            }),
        );
        self.entries.store(Arc::new(next));
        Ok(Value::U64(id))
    }

    pub(super) fn try_read_inline(
        &self,
        shared: &Shared,
        op: &str,
        args: &[Value],
    ) -> Option<Result<Value, String>> {
        use builtins::*;
        if !matches!(op, STORE_GET | STORE_READ) {
            return None;
        }
        Some(self.run(shared, op, args).map_err(|e| e.to_string()))
    }

    #[inline]
    pub(super) fn try_get_inline_raw(
        &self,
        shared: &Shared,
        id: u64,
        key: &[u8],
    ) -> Result<Option<SharedBytes>, String> {
        let entries = self.entries.load();
        let store = entries
            .get(&id)
            .ok_or_else(|| "closed store handle".to_string())?;
        if store.log {
            return Err("operation does not match store type".into());
        }
        let max_bytes = shared.config.max_bytes;
        store
            .with_rows_table(|table| {
                match table.get(key)? {
                    Some(v) if v.value().len() > max_bytes => {
                        Err("stored record exceeds I/O budget".into())
                    }
                    Some(v) => {
                        let raw = v.value();
                        let bytes = if raw.len() <= 65536 {
                            SharedBytes::from_slice_pooled(raw)
                        } else {
                            SharedBytes::from_vec(raw.to_vec())
                        };
                        Ok(Some(bytes))
                    }
                    None => Ok(None),
                }
            })
            .map_err(|e| e.to_string())
    }

    #[inline]
    pub(super) fn try_read_seq_inline_raw(
        &self,
        shared: &Shared,
        id: u64,
        index: u64,
    ) -> Result<Option<SharedBytes>, String> {
        let entries = self.entries.load();
        let store = entries
            .get(&id)
            .ok_or_else(|| "closed store handle".to_string())?;
        if !store.log {
            return Err("operation does not match store type".into());
        }
        let max_bytes = shared.config.max_bytes;
        store
            .with_log_table(|table| {
                match table.get(index)? {
                    Some(v) if v.value().len() > max_bytes => {
                        Err("stored record exceeds I/O budget".into())
                    }
                    Some(v) => {
                        let raw = v.value();
                        let bytes = if raw.len() <= 65536 {
                            SharedBytes::from_slice_pooled(raw)
                        } else {
                            SharedBytes::from_vec(raw.to_vec())
                        };
                        Ok(Some(bytes))
                    }
                    None => Ok(None),
                }
            })
            .map_err(|e| e.to_string())
    }

    pub(super) fn try_put_inline_raw(
        &self,
        id: u64,
        key: &[u8],
        value: &[u8],
    ) -> Result<bool, String> {
        let entries = self.entries.load();
        let store = entries
            .get(&id)
            .ok_or_else(|| "closed store handle".to_string())?;
        if store.log {
            return Err("operation does not match store type".into());
        }
        match store.execute_write_group_commit((key, Some(value), false), || PendingWriteOp::Put {
            key: key.to_vec(),
            value: value.to_vec(),
        })? {
            PendingWriteReply::Bool(ok) => Ok(ok),
            PendingWriteReply::Seq(_) => Err("store reply type mismatch".into()),
        }
    }

    pub(super) fn try_remove_inline_raw(&self, id: u64, key: &[u8]) -> Result<bool, String> {
        let entries = self.entries.load();
        let store = entries
            .get(&id)
            .ok_or_else(|| "closed store handle".to_string())?;
        if store.log {
            return Err("operation does not match store type".into());
        }
        match store.execute_write_group_commit((key, None, false), || PendingWriteOp::Remove {
            key: key.to_vec(),
        })? {
            PendingWriteReply::Bool(ok) => Ok(ok),
            PendingWriteReply::Seq(_) => Err("store reply type mismatch".into()),
        }
    }

    pub(super) fn try_append_inline_raw(&self, id: u64, value: &[u8]) -> Result<u64, String> {
        let entries = self.entries.load();
        let store = entries
            .get(&id)
            .ok_or_else(|| "closed store handle".to_string())?;
        if !store.log {
            return Err("operation does not match store type".into());
        }
        match store.execute_write_group_commit((value, None, true), || PendingWriteOp::Append {
            value: value.to_vec(),
        })? {
            PendingWriteReply::Seq(seq) => Ok(seq),
            PendingWriteReply::Bool(_) => Err("store reply type mismatch".into()),
        }
    }

    pub(super) fn execute(&self, shared: &Shared, op: &str, args: &[Value]) -> io::Result<Value> {
        self.run(shared, op, args)
            .map_err(|e| io::Error::other(e.to_string()))
    }

    fn run(&self, shared: &Shared, op: &str, args: &[Value]) -> Result<Value, Error> {
        use builtins::*;
        if let (STORE_OPEN, [Value::Text(name), Value::Atom(mode), Value::U64(pos)]) = (op, args) {
            let log = match mode.as_str() {
                "log" => true,
                "set" => false,
                _ => return Err("unknown store kind".into()),
            };
            return self.open(shared, name, log, *pos);
        }
        let Some((Value::U64(id), rest)) = args.split_first() else {
            return Err("missing store handle".into());
        };
        if op == STORE_CLOSE {
            return Ok(Value::Bool(self.close(*id)));
        }
        let entries = self.entries.load();
        let store = entries.get(id).ok_or("closed store handle")?;
        let reply = |value: Option<redb::AccessGuard<&[u8]>>| -> Result<Value, Error> {
            match value {
                Some(v) if v.value().len() > shared.config.max_bytes => {
                    Err("stored record exceeds I/O budget".into())
                }
                Some(v) => {
                    let raw = v.value();
                    let bytes = if raw.len() <= 65536 {
                        SharedBytes::from_slice_pooled(raw)
                    } else {
                        SharedBytes::from_vec(raw.to_vec())
                    };
                    Ok(Value::Some(Box::new(Value::Bytes(bytes))))
                }
                None => Ok(Value::None),
            }
        };
        match (store.log, op, rest) {
            (false, STORE_GET, [Value::Bytes(key)]) => {
                store.with_rows_table(|table| reply(table.get(key.as_ref())?))
            }
            (true, STORE_READ, [Value::U64(index)]) => {
                store.with_log_table(|table| reply(table.get(*index)?))
            }
            (false, STORE_PUT, [Value::Bytes(key), Value::Bytes(value)]) => {
                match store.execute_write_group_commit(
                    (key.as_ref(), Some(value.as_ref()), false),
                    || PendingWriteOp::Put {
                        key: key.as_ref().to_vec(),
                        value: value.as_ref().to_vec(),
                    },
                ) {
                    Ok(PendingWriteReply::Bool(ok)) => Ok(Value::Bool(ok)),
                    Ok(_) => Err("store reply type mismatch".into()),
                    Err(e) => Err(e.into()),
                }
            }
            (false, STORE_REMOVE, [Value::Bytes(key)]) => {
                match store.execute_write_group_commit((key.as_ref(), None, false), || {
                    PendingWriteOp::Remove {
                        key: key.as_ref().to_vec(),
                    }
                }) {
                    Ok(PendingWriteReply::Bool(existed)) => Ok(Value::Bool(existed)),
                    Ok(_) => Err("store reply type mismatch".into()),
                    Err(e) => Err(e.into()),
                }
            }
            (true, STORE_APPEND, [Value::Bytes(value)]) => {
                match store.execute_write_group_commit((value.as_ref(), None, true), || {
                    PendingWriteOp::Append {
                        value: value.as_ref().to_vec(),
                    }
                }) {
                    Ok(PendingWriteReply::Seq(seq)) => Ok(Value::U64(seq)),
                    Ok(_) => Err("store reply type mismatch".into()),
                    Err(e) => Err(e.into()),
                }
            }
            (_, STORE_SYNC, []) => {
                let _guard = store.commit_lock.lock().unwrap_or_else(|e| e.into_inner());
                store.release_read_cache_if_present();
                let txn = store.db.begin_write()?;
                txn.commit()?;
                store.bump_write_gen();
                Ok(Value::Bool(true))
            }
            _ => Err("operation does not match store type".into()),
        }
    }
}

#[cfg(test)]
mod group_commit_tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn concurrent_group_commit_preserves_durability_and_distinct_sequences() {
        let tmp = std::env::temp_dir().join(format!("cel_store_gc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let cfg = Config {
            root: tmp.clone(),
            ..Config::default()
        };
        let driver = Driver::start(cfg, crate::process::Context::default(), 2).unwrap();
        let shared = Arc::clone(&driver.handle.shared);

        let Value::U64(set_id) = shared.stores.open(&shared, "kv.db", false, 1).unwrap() else {
            panic!("expected store handle");
        };
        let Value::U64(log_id) = shared.stores.open(&shared, "log.db", true, 1).unwrap() else {
            panic!("expected log handle");
        };

        let threads = 8usize;
        let ops_per_thread = 12usize;
        let barrier = Arc::new(std::sync::Barrier::new(threads));
        let mut handles = Vec::new();
        for t in 0..threads {
            let s = Arc::clone(&shared);
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                let mut seqs = Vec::with_capacity(ops_per_thread);
                for i in 0..ops_per_thread {
                    let k = format!("k_{t}_{i}");
                    let v = format!("v_{t}_{i}");
                    assert!(s
                        .stores
                        .try_put_inline_raw(set_id, k.as_bytes(), v.as_bytes())
                        .unwrap());
                    let seq = s.stores.try_append_inline_raw(log_id, v.as_bytes()).unwrap();
                    seqs.push(seq);
                }
                seqs
            }));
        }

        let mut all_seqs = HashSet::new();
        for h in handles {
            for seq in h.join().unwrap() {
                assert!(all_seqs.insert(seq), "duplicate sequence {seq}");
            }
        }
        assert_eq!(all_seqs.len(), threads * ops_per_thread);

        for t in 0..threads {
            for i in 0..ops_per_thread {
                let k = format!("k_{t}_{i}");
                let v = format!("v_{t}_{i}");
                let got = shared
                    .stores
                    .try_get_inline_raw(&shared, set_id, k.as_bytes())
                    .unwrap()
                    .expect("durable key missing");
                assert_eq!(got.as_ref(), v.as_bytes());
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
