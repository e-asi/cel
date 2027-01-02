//! Metadata and directory operations are relative to the configured root
//! directory handle, including the destination of a rename.
use super::*;
use cap_std::fs::Dir;

pub(super) fn handles(name: &str) -> bool {
    use builtins::*;
    matches!(
        name,
        FS_WILDCARD
            | FS_ABSNAME
            | FS_LIST_DIR
            | FS_READ_FILE_INFO
            | FS_MAKE_DIR
            | FS_DEL_DIR
            | FS_DELETE
            | FS_RENAME
            | FS_ENSURE_DIR
            | FS_IS_REGULAR
            | FS_IS_DIR
    )
}

pub(super) fn relative<'a>(root: &Path, name: &'a str, mutate: bool) -> io::Result<&'a Path> {
    let path = Path::new(name);
    if name.is_empty()
        || name.contains('\0')
        || !path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(input("expected a relative path within the I/O root"));
    }
    if mutate && !path.components().any(|c| matches!(c, Component::Normal(_))) {
        return Err(input("operation requires a child of the I/O root"));
    }
    reject_relative_symlinks(root, path)?;
    Ok(path)
}

pub(super) fn root_dir(shared: &Shared) -> io::Result<&Dir> {
    if let Some(dir) = shared.root_dir.get() {
        return Ok(dir);
    }
    let dir = Dir::open_ambient_dir(&shared.config.root, cap_std::ambient_authority())?;
    let _ = shared.root_dir.set(dir);
    Ok(shared.root_dir.get().expect("cached root dir"))
}

pub(super) fn run(
    shared: &Shared,
    op: &str,
    name: &str,
    dest: Option<Value>,
    cancel: &AtomicBool,
    deadline: Instant,
) -> io::Result<Value> {
    use builtins::*;
    let root = &shared.config.root;
    let dir = root_dir(shared)?;
    if op == FS_WILDCARD {
        return wildcard(shared, dir, name, cancel, deadline);
    }
    let path = relative(
        root,
        name,
        matches!(op, FS_DEL_DIR | FS_DELETE | FS_RENAME | FS_MAKE_DIR),
    )?;
    match op {
        FS_ABSNAME => {
            let mut absolute = root.canonicalize()?;
            absolute.extend(path.components().filter_map(|c| {
                if let Component::Normal(s) = c {
                    Some(s)
                } else {
                    None
                }
            }));
            Ok(Value::Text(
                absolute
                    .into_os_string()
                    .into_string()
                    .map_err(|_| input("I/O root is not UTF-8"))?,
            ))
        }
        FS_LIST_DIR => {
            let mut names = Vec::new();
            let mut remaining = shared.config.max_bytes;
            for entry in dir.read_dir(path)? {
                check(shared, cancel, deadline)?;
                let name = entry?
                    .file_name()
                    .into_string()
                    .map_err(|_| input("directory entry is not UTF-8"))?;
                remaining = remaining
                    .checked_sub(name.len() + std::mem::size_of::<Value>())
                    .ok_or_else(|| input("directory listing exceeds I/O budget"))?;
                names.push(name);
            }
            names.sort_unstable();
            Ok(Value::Vector {
                capacity: names.len(),
                elements: names.into_iter().map(Value::Text).collect(),
            })
        }
        FS_READ_FILE_INFO | FS_IS_DIR | FS_IS_REGULAR => {
            let meta = match dir.metadata(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound && op != FS_READ_FILE_INFO => {
                    return Ok(Value::Bool(false))
                }
                result => result?,
            };
            Ok(match op {
                FS_IS_DIR => Value::Bool(meta.is_dir()),
                FS_IS_REGULAR => Value::Bool(meta.is_file()),
                _ => Value::Record(vec![
                    Value::Text(
                        if meta.is_dir() {
                            "directory"
                        } else if meta.is_file() {
                            "file"
                        } else {
                            "other"
                        }
                        .into(),
                    ),
                    Value::U64(meta.len()),
                ]),
            })
        }
        _ => {
            check(shared, cancel, deadline)?;
            match op {
                FS_MAKE_DIR => dir.create_dir(path)?,
                FS_DEL_DIR => dir.remove_dir(path)?,
                FS_DELETE => dir.remove_file(path)?,
                FS_ENSURE_DIR => {
                    if name.ends_with('/') || name.ends_with('\\') {
                        dir.create_dir_all(path)?;
                    } else if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                        dir.create_dir_all(parent)?;
                    }
                }
                FS_RENAME => {
                    let Some(Value::Text(dest)) = dest else {
                        return Err(input("missing destination"));
                    };
                    dir.rename(path, dir, relative(root, &dest, true)?)?;
                }
                _ => return Err(input("unknown directory operation")),
            }
            Ok(Value::Bool(true))
        }
    }
}

type FileHandle = Arc<Mutex<std::io::BufReader<cap_std::fs::File>>>;

#[repr(align(64))]
struct FileShard {
    entries: std::sync::RwLock<HashMap<u64, FileHandle, std::hash::BuildHasherDefault<FastU64Hasher>>>,
}

/// Per-driver sharded file handle table scaled with scheduler worker count.
pub(super) struct Files {
    shards: Box<[FileShard]>,
    shard_mask: usize,
}

impl Default for Files {
    fn default() -> Self {
        Self::for_workers(16)
    }
}

impl Files {
    pub(super) fn for_workers(workers: usize) -> Self {
        let count = socket_shards_for_workers(workers);
        let shards = (0..count)
            .map(|_| FileShard {
                entries: std::sync::RwLock::new(HashMap::default()),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            shards,
            shard_mask: count - 1,
        }
    }

    #[inline]
    fn shard(&self, id: u64) -> &FileShard {
        let h = id.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        &self.shards[((h ^ (h >> 32)) as usize) & self.shard_mask]
    }

    pub(super) fn remove(&self, id: u64) -> bool {
        self.shard(id)
            .entries
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
            .is_some()
    }
}

pub(super) fn is_stream_op(op: &str) -> bool {
    use builtins::*;
    matches!(
        op,
        FILE_OPEN
            | FILE_READ
            | FILE_READ_LINE
            | FILE_WRITE
            | FILE_POSITION
            | FILE_SYNC
            | FILE_CLOSE
    )
}

impl Files {
    pub(super) fn execute(&self, shared: &Shared, op: &str, args: &[Value]) -> io::Result<Value> {
        use builtins::*;
        use std::io::BufRead;
        if let (FILE_OPEN, [Value::Text(name), Value::Atom(mode)]) = (op, args) {
            let root = &shared.config.root;
            let path = relative(root, name, true)?;
            let dir = root_dir(shared)?;
            let mut options = cap_std::fs::OpenOptions::new();
            match mode.as_str() {
                "read" => options.read(true),
                "write" => options.write(true).create(true).truncate(true),
                "append" => options.append(true).create(true),
                "read_write" => options.read(true).write(true).create(true),
                _ => return Err(input("expected read, write, append or read_write")),
            };
            if dir.metadata(path).is_ok_and(|m| !m.is_file()) {
                return Err(input("expected regular file"));
            }
            let file = dir.open_with(path, &options)?;
            if !file.metadata()?.is_file() {
                return Err(input("expected regular file"));
            }
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let id = NEXT
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .map_err(|_| input("file handle space exhausted"))?;
            self.shard(id)
                .entries
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, Arc::new(Mutex::new(std::io::BufReader::new(file))));
            return Ok(Value::U64(id));
        }
        let Some(Value::U64(id)) = args.first() else {
            return Err(input("missing file handle"));
        };
        if op == FILE_CLOSE {
            return Ok(Value::Bool(self.remove(*id)));
        }
        let entry = self
            .shard(*id)
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
            .ok_or_else(|| input("file handle is closed"))?;
        let mut reader = lock(&entry);
        match (op, &args[1..]) {
            (FILE_READ, [Value::U64(count)]) => {
                let len = usize::try_from(*count)
                    .ok()
                    .filter(|n| *n <= shared.config.max_bytes)
                    .ok_or_else(|| input("read exceeds file byte budget"))?;
                let mut bytes = vec![0; len];
                let n = reader.read(&mut bytes)?;
                if n == 0 && len != 0 {
                    return Ok(Value::None);
                }
                bytes.truncate(n);
                Ok(Value::Some(Box::new(Value::bytes(bytes))))
            }
            (FILE_READ_LINE, []) => {
                let mut bytes = Vec::new();
                let n = (&mut *reader)
                    .take(shared.config.max_bytes as u64 + 1)
                    .read_until(b'\n', &mut bytes)?;
                if n > shared.config.max_bytes {
                    return Err(input("line exceeds file byte budget"));
                }
                Ok(if n == 0 {
                    Value::None
                } else {
                    Value::Some(Box::new(Value::bytes(bytes)))
                })
            }
            (FILE_WRITE, [Value::Bytes(bytes)]) => {
                // Reconcile read-ahead with the application's logical position.
                reader.seek(SeekFrom::Current(0))?;
                reader.get_mut().write_all(bytes)?;
                Ok(Value::U64(bytes.len() as u64))
            }
            (FILE_POSITION, [Value::U64(offset)]) => {
                reader.seek(SeekFrom::Start(*offset)).map(Value::U64)
            }
            (FILE_SYNC, []) => {
                reader.get_ref().sync_all()?;
                Ok(Value::Bool(true))
            }
            _ => Err(input("invalid file stream operation")),
        }
    }
}

/// An open is provisional until the caller actually receives the handle.
pub(super) struct UnpublishedFile {
    shared: Arc<Shared>,
    id: Option<u64>,
    store: bool,
}
impl UnpublishedFile {
    pub(super) fn new(shared: Arc<Shared>, id: u64, store: bool) -> Self {
        Self {
            shared,
            id: Some(id),
            store,
        }
    }
    pub(super) fn publish(&mut self) {
        self.id = None;
    }
}
impl Drop for UnpublishedFile {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            if self.store {
                self.shared.stores.close(id);
            } else {
                self.shared.files.remove(id);
            }
        }
    }
}

/// Walk through capability-relative directory handles; never follow symlinks.
/// Bound traversal as well as the returned names (a no-match pattern can
/// otherwise scan an arbitrarily large tree).
fn wildcard(
    shared: &Shared,
    dir: &Dir,
    pattern: &str,
    cancel: &AtomicBool,
    deadline: Instant,
) -> io::Result<Value> {
    if pattern.is_empty()
        || pattern.contains('\0')
        || pattern.contains('\\')
        || Path::new(pattern).is_absolute()
    {
        return Err(input("expected relative slash-separated wildcard"));
    }
    let parts: Vec<_> = pattern
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if parts.contains(&"..") || parts.is_empty() || parts.len() > 64 {
        return Err(input("invalid wildcard path"));
    }
    let compiled: Vec<_> = parts
        .iter()
        .map(|s| glob::Pattern::new(s).map_err(|e| input(&e.to_string())))
        .collect::<io::Result<_>>()?;
    let mut stack = vec![(dir.try_clone()?, String::new(), 0)];
    let mut remaining = shared.config.max_bytes;
    let mut names = std::collections::BTreeSet::new();
    while let Some((dir, prefix, index)) = stack.pop() {
        let recursive = parts[index] == "**";
        let last = index + 1 == parts.len();
        if recursive && !last {
            stack.push((dir.try_clone()?, prefix.clone(), index + 1));
        }
        for entry in dir.entries()? {
            check(shared, cancel, deadline)?;
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| input("directory entry is not UTF-8"))?;
            remaining = remaining
                .checked_sub(name.len() + prefix.len() + 32)
                .ok_or_else(|| input("wildcard traversal exceeds I/O budget"))?;
            if name.starts_with('.') && !parts[index].starts_with('.') {
                continue;
            }
            if !recursive && !compiled[index].matches(&name) {
                continue;
            }
            let full = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let ty = entry.file_type()?;
            if ty.is_symlink() {
                continue;
            }
            if last {
                names.insert(full.clone());
            }
            if ty.is_dir() && (recursive || !last) {
                stack.push((
                    dir.open_dir(&name)?,
                    full,
                    if recursive { index } else { index + 1 },
                ));
            }
        }
    }
    Ok(Value::Vector {
        capacity: names.len(),
        elements: names.into_iter().map(Value::Text).collect(),
    })
}
