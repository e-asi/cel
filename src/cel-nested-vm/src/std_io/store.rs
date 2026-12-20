//! Capability-relative transactional disk storage. Each operation commits
//! atomically with immediate durability; uncommitted pages are recovered by
//! redb when reopening a database after an unclean process exit.
use super::*;
use arc_swap::ArcSwapOption;
use cap_std::fs::Dir;
use celc_mir::sum_layout::SharedBytes;
use redb::{Database, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition};
use std::sync::RwLock;

const META: TableDefinition<&str, u64> = TableDefinition::new("cel.meta.v1");
const ROWS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("cel.rows.v1");
const LOG: TableDefinition<u64, &[u8]> = TableDefinition::new("cel.log.v1");
type Error = Box<dyn std::error::Error + Send + Sync>;
struct CachedReadTxn {
    gen: u64,
    txn: ReadTransaction,
}
struct Store {
    db: Database,
    log: bool,
    write_gen: AtomicU64,
    next_log_seq: AtomicU64,
    cached_read: ArcSwapOption<CachedReadTxn>,
}
impl Store {
    #[inline]
    fn get_read_txn(&self) -> Result<Arc<CachedReadTxn>, Error> {
        let gen = self.write_gen.load(Ordering::Acquire);
        let cur = self.cached_read.load();
        if let Some(cached) = cur.as_ref() {
            if cached.gen == gen {
                return Ok(Arc::clone(cached));
            }
        }
        let txn = self.db.begin_read()?;
        let fresh = Arc::new(CachedReadTxn { gen, txn });
        // Only cache if no concurrent write raced while opening the read transaction.
        if self.write_gen.load(Ordering::Acquire) == gen {
            self.cached_read.store(Some(Arc::clone(&fresh)));
        }
        Ok(fresh)
    }
    #[inline]
    fn invalidate_read_cache(&self) {
        self.write_gen.fetch_add(1, Ordering::AcqRel);
        self.cached_read.store(None);
    }
}

#[derive(Default)]
pub(super) struct Stores {
    entries: RwLock<HashMap<u64, Arc<Store>>>,
}
impl Stores {
    pub(super) fn close(&self, id: u64) -> bool {
        self.entries.write().unwrap_or_else(|e| e.into_inner()).remove(&id).is_some()
    }
    pub(super) fn close_all(&self) -> usize {
        let mut entries = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let count = entries.len();
        entries.clear();
        count
    }
    fn open(&self, shared: &Shared, name: &str, log: bool, keypos: u64) -> Result<Value, Error> {
        // Reserve admission before creating or modifying a file. Open is rare
        // and serialized so concurrent callers cannot both take the final slot.
        let mut entries = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let root = &shared.config.root;
        let path = filesystem::relative(root, name, true)?;
        let dir = Dir::open_ambient_dir(root, cap_std::ambient_authority())?;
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
        let id = loop {
            let id = getrandom::u64()?;
            if !entries.contains_key(&id) {
                break id;
            }
        };
        entries.insert(
            id,
            Arc::new(Store {
                db,
                log,
                write_gen: AtomicU64::new(0),
                next_log_seq: AtomicU64::new(initial_log_seq),
                cached_read: ArcSwapOption::empty(),
            }),
        );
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
    pub(super) fn try_get_inline_raw(
        &self,
        shared: &Shared,
        id: u64,
        key: &[u8],
    ) -> Result<Option<SharedBytes>, String> {
        let store = self
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
            .ok_or_else(|| "closed store handle".to_string())?;
        if store.log {
            return Err("operation does not match store type".into());
        }
        let cached = store.get_read_txn().map_err(|e| e.to_string())?;
        let table = cached.txn.open_table(ROWS).map_err(|e| e.to_string())?;
        let value = table.get(key).map_err(|e| e.to_string())?;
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
                Ok(Some(bytes))
            }
            None => Ok(None),
        }
    }
    pub(super) fn try_read_seq_inline_raw(
        &self,
        shared: &Shared,
        id: u64,
        index: u64,
    ) -> Result<Option<SharedBytes>, String> {
        let store = self
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
            .ok_or_else(|| "closed store handle".to_string())?;
        if !store.log {
            return Err("operation does not match store type".into());
        }
        let cached = store.get_read_txn().map_err(|e| e.to_string())?;
        let table = cached.txn.open_table(LOG).map_err(|e| e.to_string())?;
        let value = table.get(index).map_err(|e| e.to_string())?;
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
                Ok(Some(bytes))
            }
            None => Ok(None),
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
        let store = self.entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
            .ok_or("closed store handle")?;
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
                let cached = store.get_read_txn()?;
                reply(cached.txn.open_table(ROWS)?.get(key.as_ref())?)
            }
            (true, STORE_READ, [Value::U64(index)]) => {
                let cached = store.get_read_txn()?;
                reply(cached.txn.open_table(LOG)?.get(*index)?)
            }
            _ => {
                // Release any cached read transaction before committing so redb can
                // immediately reclaim freed pages without MVCC pinning.
                store.invalidate_read_cache();
                let txn = store.db.begin_write()?;
                let mut appended_next: Option<u64> = None;
                let result = match (store.log, op, rest) {
                    (false, STORE_PUT, [Value::Bytes(key), Value::Bytes(value)]) => {
                        txn.open_table(ROWS)?.insert(key.as_ref(), value.as_ref())?;
                        Value::Bool(true)
                    }
                    (false, STORE_REMOVE, [Value::Bytes(key)]) => {
                        Value::Bool(txn.open_table(ROWS)?.remove(key.as_ref())?.is_some())
                    }
                    (true, STORE_APPEND, [Value::Bytes(value)]) => {
                        let mut table = txn.open_table(LOG)?;
                        let index = store.next_log_seq.load(Ordering::Acquire);
                        let next = index.checked_add(1).ok_or("log index exhausted")?;
                        table.insert(index, value.as_ref())?;
                        appended_next = Some(next);
                        Value::U64(index)
                    }
                    (_, STORE_SYNC, []) => Value::Bool(true),
                    _ => return Err("operation does not match store type".into()),
                };
                txn.commit()?;
                if let Some(next) = appended_next {
                    store.next_log_seq.store(next, Ordering::Release);
                }
                store.invalidate_read_cache();
                Ok(result)
            }
        }
    }
}
