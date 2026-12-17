//! Node-owned process group membership. A scope reader pulls bounded pages
//! over an existing node connection. It never waits on an Actor worker.
//! The incarnation and connection fence prevent a stale reply from restoring
//! members after a disconnect. Only local changes enter the outgoing journal.
use super::*;
use serde::{Deserialize, Serialize};
use std::ops::Bound::{Excluded, Unbounded};

const DIRECTORY: [u8; 32] = *b"cel.pg.membership.directory.v001";
const TYPE: u128 = u128::from_be_bytes(*b"cel.pg.directory");
const PAGE: usize = 24;
const JOURNAL_PER_SHARD: usize = 512;
const REPLY_LIMIT: usize = MAX_BODY;
type Key = (String, u64);
type Rows = BTreeMap<Key, u64>;

#[inline]
fn scope_hash(scope: &str) -> usize {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in scope.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h as usize
}

#[derive(Default)]
struct Shard {
    scopes: BTreeMap<String, Published>,
    history_order: VecDeque<String>,
}

#[repr(align(64))]
struct PaddedShard(Mutex<Shard>);

pub(super) struct Source {
    shards: Box<[PaddedShard]>,
    shard_mask: usize,
}

impl Default for Source {
    fn default() -> Self {
        let count = super::adaptive_waiting_shards();
        let shards = (0..count)
            .map(|_| PaddedShard(Mutex::new(Shard::default())))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            shards,
            shard_mask: count - 1,
        }
    }
}

impl Source {
    #[inline]
    fn shard(&self, scope: &str) -> MutexGuard<'_, Shard> {
        lock(&self.shards[scope_hash(scope) & self.shard_mask].0)
    }
}
#[derive(Default)]
struct Published {
    rows: Rows,
    revision: u64,
    history: VecDeque<Change>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Change {
    group: String,
    pid: u64,
    join: bool,
    count: u64,
}

#[derive(Serialize, Deserialize)]
struct Query {
    scope: String,
    cursor: Cursor,
}
#[derive(Clone, Default, Serialize, Deserialize)]
enum Cursor {
    #[default]
    Initial,
    Snapshot(u64, Key),
    Since(u64),
}
#[derive(Serialize, Deserialize)]
enum Reply {
    Snapshot {
        revision: u64,
        rows: Vec<(Key, u64)>,
        more: bool,
        reset: bool,
    },
    Changes {
        revision: u64,
        changes: Vec<Change>,
    },
}

fn address(node: &NodeIdentity) -> RemoteActor {
    RemoteActor {
        slot: u64::MAX,
        generation: 1,
        owner: node.id,
        owner_epoch: node.incarnation,
    }
}
pub(super) fn is_directory(packet: &Packet, node: &NodeIdentity) -> bool {
    packet.actor == TYPE
        && packet.directory == DIRECTORY
        && packet.version == 1
        && packet.handler == 1
        && packet.route == address(node)
}
impl Handle {
    /// The scheduler calls this only after committing a local join or leave.
    pub fn pg_publish(&self, scope: &str, group: &str, pid: u64, join: bool, count: u64) {
        if count == 0 {
            return;
        }
        let mut source = self.shared.pg.shard(scope);
        // Bound retained change records per scope shard on this node.
        if source.history_order.len() == JOURNAL_PER_SHARD {
            if let Some(oldest) = source.history_order.pop_front() {
                if let Some(old) = source.scopes.get_mut(&oldest) {
                    old.history.pop_front();
                }
            }
        }
        let published = source.scopes.entry(scope.to_owned()).or_default();
        let key = (group.to_owned(), pid);
        if join {
            let entry = published.rows.entry(key).or_default();
            *entry = entry.saturating_add(count);
        } else if let Some(current) = published.rows.get_mut(&key) {
            *current = current.saturating_sub(count);
            if *current == 0 {
                published.rows.remove(&key);
            }
        } else {
            return;
        }
        published.revision = published.revision.saturating_add(1);
        published.history.push_back(Change {
            group: group.into(),
            pid,
            join,
            count,
        });
        source.history_order.push_back(scope.to_owned());
    }
    fn pg_page(&self, peer: &PeerInfo, scope: &str, cursor: Cursor) -> Result<Pending, Error> {
        let binding = Binding {
            peer: peer.peer.name.clone(),
            connection_id: peer.connection_id,
            address: address(&peer.peer),
            actor_type: TYPE,
            version: 1,
            directory: DIRECTORY,
        };
        let bytes = serde_json::to_vec(&Query {
            scope: scope.into(),
            cursor,
        })
        .map_err(|_| Error::Protocol)?;
        self.request_with_reply_limit(
            &binding,
            Reference::fresh().map_err(|_| Error::Limit)?,
            1,
            bytes,
            Duration::from_secs(2),
            REPLY_LIMIT,
        )
    }
}

pub(super) fn answer(shared: &Shared, bytes: &[u8]) -> Result<Vec<u8>, Error> {
    if bytes.len() > 8192 {
        return Err(Error::Limit);
    }
    let q: Query = serde_json::from_slice(bytes).map_err(|_| Error::Protocol)?;
    let empty = Published::default();
    let source = shared.pg.shard(&q.scope);
    let scope = source.scopes.get(&q.scope).unwrap_or(&empty);
    let revision = scope.revision;
    let reply = match q.cursor {
        Cursor::Since(seq) if seq <= revision && revision - seq <= scope.history.len() as u64 => {
            let skip = scope.history.len() - (revision - seq) as usize;
            let changes: Vec<_> = scope
                .history
                .iter()
                .skip(skip)
                .take(PAGE)
                .cloned()
                .collect();
            Reply::Changes {
                revision: seq + changes.len() as u64,
                changes,
            }
        }
        cursor => {
            let after = match cursor {
                Cursor::Snapshot(at, key) if at == revision => Some(key),
                _ => None,
            };
            let reset = after.is_none();
            let mut iter = scope
                .rows
                .range((after.map_or(Unbounded, Excluded), Unbounded));
            let rows = iter
                .by_ref()
                .take(PAGE)
                .map(|(key, n)| (key.clone(), *n))
                .collect();
            let more = iter.next().is_some();
            Reply::Snapshot {
                revision,
                rows,
                more,
                reset,
            }
        }
    };
    drop(source);
    serde_json::to_vec(&reply).map_err(|_| Error::Protocol)
}

/// A change reported to the local runtime, including the owning node instance.
pub struct MemberChange {
    pub node: String,
    pub incarnation: u64,
    pub group: String,
    pub actor: u64,
    pub join: bool,
    pub count: u64,
}
#[derive(Default)]
pub struct Reader {
    peers: BTreeMap<NodeName, Replica>,
}
struct Replica {
    connection: u64,
    incarnation: u64,
    rows: Rows,
    snapshot: Rows,
    total: u64,
    snapshot_total: u64,
    cursor: Cursor,
    pending: Option<Pending>,
    next: Instant,
}
impl Replica {
    fn change(&self, node: &NodeName, key: Key, join: bool, count: u64) -> MemberChange {
        MemberChange {
            node: node.to_string(),
            incarnation: self.incarnation,
            group: key.0,
            actor: key.1,
            join,
            count,
        }
    }
    fn replace(&mut self, node: &NodeName, new: Rows, events: &mut Vec<MemberChange>) {
        for (key, old) in &self.rows {
            let next = new.get(key).copied().unwrap_or(0);
            if *old > next {
                events.push(self.change(node, key.clone(), false, *old - next));
            }
        }
        for (key, next) in &new {
            let old = self.rows.get(key).copied().unwrap_or(0);
            if *next > old {
                events.push(self.change(node, key.clone(), true, *next - old));
            }
        }
        self.total = new.values().sum();
        self.rows = new;
    }
    fn accept(
        &mut self,
        node: &NodeName,
        reply: Reply,
        events: &mut Vec<MemberChange>,
    ) -> Result<bool, Error> {
        match reply {
            Reply::Snapshot {
                revision,
                rows,
                more,
                reset,
            } => {
                if reset {
                    self.snapshot.clear();
                    self.snapshot_total = 0;
                }
                if rows.len() > PAGE || (more && rows.is_empty()) {
                    return Err(Error::Protocol);
                }
                let last = rows.last().map(|(k, _)| k.clone());
                for (key, count) in rows {
                    if count == 0
                        || key.0.len() > 1024
                        || self.snapshot.len() >= 1_048_576
                        || self.snapshot.contains_key(&key)
                    {
                        return Err(Error::Limit);
                    }
                    self.snapshot_total = self.snapshot_total.checked_add(count).ok_or(Error::Limit)?;
                    self.snapshot.insert(key, count);
                }
                if more {
                    self.cursor = Cursor::Snapshot(revision, last.ok_or(Error::Protocol)?);
                } else {
                    let rows = std::mem::take(&mut self.snapshot);
                    self.snapshot_total = 0;
                    self.replace(node, rows, events);
                    self.cursor = Cursor::Since(revision);
                }
                Ok(more)
            }
            Reply::Changes { revision, changes } => {
                let Cursor::Since(seq) = self.cursor else {
                    return Err(Error::Protocol);
                };
                if changes.len() > PAGE || seq.checked_add(changes.len() as u64) != Some(revision) {
                    return Err(Error::Protocol);
                }
                let more = changes.len() == PAGE;
                // Validate the complete page before publishing any changes.
                // Only the touched keys (at most PAGE) require temporary state.
                let mut staged = BTreeMap::new();
                let mut total = self.total;
                let mut live_len = self.rows.len();
                for c in &changes {
                    let key = (c.group.clone(), c.pid);
                    let before = staged
                        .get(&key)
                        .or_else(|| self.rows.get(&key))
                        .copied()
                        .unwrap_or(0);
                    let after = if c.join {
                        before.checked_add(c.count)
                    } else {
                        before.checked_sub(c.count)
                    }
                    .ok_or(Error::Protocol)?;
                    total = total
                        .checked_sub(before)
                        .and_then(|n| n.checked_add(after))
                        .ok_or(Error::Limit)?;
                    if c.count == 0 || c.group.len() > 1024 {
                        return Err(Error::Limit);
                    }
                    if before == 0 && after > 0 {
                        live_len += 1;
                        if live_len > 1_048_576 {
                            return Err(Error::Limit);
                        }
                    } else if before > 0 && after == 0 {
                        live_len = live_len.saturating_sub(1);
                    }
                    staged.insert(key, after);
                }
                for (key, count) in staged {
                    if count == 0 {
                        self.rows.remove(&key);
                    } else {
                        self.rows.insert(key, count);
                    }
                }
                self.total = total;
                for c in changes {
                    events.push(self.change(node, (c.group, c.pid), c.join, c.count));
                }
                self.cursor = Cursor::Since(revision);
                Ok(more)
            }
        }
    }
}
impl Reader {
    /// Refresh on observable operations. An idle scope has no background timers or workers.
    pub fn refresh(&mut self, handle: &Handle, scope: &str) -> Vec<MemberChange> {
        let peers: Vec<_> = handle
            .visible_nodes()
            .into_iter()
            .filter_map(|name| handle.peer_info(&name))
            .collect();
        let mut events = Vec::new();
        self.peers.retain(|name, view| {
            let live = peers
                .iter()
                .any(|p| p.peer.name == *name && p.connected && p.connection_id == view.connection);
            if !live {
                view.replace(name, Rows::new(), &mut events);
            }
            live
        });
        let now = Instant::now();
        for peer in peers {
            let name = &peer.peer.name;
            let view = self.peers.entry(name.clone()).or_insert_with(|| Replica {
                connection: peer.connection_id,
                incarnation: peer.peer.incarnation,
                rows: Rows::new(),
                snapshot: Rows::new(),
                total: 0,
                snapshot_total: 0,
                cursor: Cursor::Initial,
                pending: None,
                next: now,
            });
            if let Some(pending) = view.pending.as_mut() {
                let result = match pending.poll() {
                    Ok(None) => continue,
                    Ok(Some(c)) => c.into_result(),
                    Err(e) => Err(e),
                };
                view.pending = None;
                let update = match result {
                    Ok(Answer::Reply(bytes)) => serde_json::from_slice(&bytes)
                        .map_err(|_| Error::Protocol)
                        .and_then(|reply| view.accept(name, reply, &mut events)),
                    _ => Err(Error::Closed),
                };
                match update {
                    Ok(more) => {
                        view.next = if more {
                            now
                        } else {
                            now + Duration::from_millis(10)
                        }
                    }
                    Err(_) => {
                        view.cursor = Cursor::Initial;
                        view.snapshot.clear();
                        view.snapshot_total = 0;
                        view.next = now + Duration::from_millis(250);
                    }
                }
            }
            if now >= view.next {
                match handle.pg_page(&peer, scope, view.cursor.clone()) {
                    Ok(pending) => view.pending = Some(pending),
                    Err(_) => view.next = now + Duration::from_millis(50),
                }
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_pg_sharded_source_pagination_and_since_cursor_consistency() {
        let source = Source::default();
        let scope = "alpha_scope";
        let total = PAGE * 2 + 17;
        // Populate > 2 pages of rows directly in the sharded source.
        {
            let mut shard = source.shard(scope);
            let pub_scope = shard.scopes.entry(scope.to_owned()).or_default();
            for i in 0..total {
                let key = (format!("g{:03}", i / 4), i as u64);
                pub_scope.rows.insert(key.clone(), 1);
                pub_scope.revision += 1;
                pub_scope.history.push_back(Change {
                    group: key.0,
                    pid: key.1,
                    join: true,
                    count: 1,
                });
            }
        }

        // Paginate full snapshot across multiple pages -> exact total, zero duplicates.
        let mut cursor = Cursor::Initial;
        let mut seen = std::collections::BTreeSet::new();
        let mut snap_rev;
        loop {
            let shard = source.shard(scope);
            let sc = shard.scopes.get(scope).unwrap();
            let rev = sc.revision;
            let after = match &cursor {
                Cursor::Snapshot(at, key) if *at == rev => Some(key.clone()),
                _ => None,
            };
            let mut iter = sc.rows.range((after.map_or(Unbounded, Excluded), Unbounded));
            let rows: Vec<(Key, u64)> = iter.by_ref().take(PAGE).map(|(k, n)| (k.clone(), *n)).collect();
            let more = iter.next().is_some();
            snap_rev = rev;
            let last_key = rows.last().map(|(k, _)| k.clone());
            for (k, n) in rows {
                assert_eq!(n, 1);
                assert!(seen.insert(k), "duplicate row across snapshot pages");
            }
            if !more {
                break;
            }
            cursor = Cursor::Snapshot(rev, last_key.unwrap());
        }
        assert_eq!(seen.len(), total);
        assert_eq!(snap_rev, total as u64);

        // Append 3 incremental changes and verify Cursor::Since replays only the 3 new deltas.
        {
            let mut shard = source.shard(scope);
            let pub_scope = shard.scopes.get_mut(scope).unwrap();
            for j in 0..3u64 {
                pub_scope.revision += 1;
                pub_scope.history.push_back(Change {
                    group: "delta".into(),
                    pid: 9000 + j,
                    join: true,
                    count: 1,
                });
            }
        }
        let shard = source.shard(scope);
        let sc = shard.scopes.get(scope).unwrap();
        let skip = sc.history.len() - (sc.revision - snap_rev) as usize;
        let deltas: Vec<_> = sc.history.iter().skip(skip).take(PAGE).cloned().collect();
        assert_eq!(deltas.len(), 3);
        assert_eq!(deltas[0].pid, 9000);
        assert_eq!(deltas[2].pid, 9002);
    }
}
