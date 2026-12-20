//! Process groups with per-scope sharded locking, multiset O(1) membership,
//! per-scope watch event logs, and node-fenced remote membership.
//!
//! Lock hierarchy (strictly acyclic; never nested with `write_life`):
//!   [optional actor.state] -> scopes (RwLock, brief) -> ScopeState (Mutex)
//!                          -> actor_shards[id & shard_mask] (CachePadded<Mutex>)
//!                          -> watch_index[watch_id & shard_mask] (CachePadded<Mutex>)
//!                          -> node (RwLock, brief)
//! `retire(id)` extracts the actor's scopes & watches from `actor_shards[id & shard_mask]`,
//! drops the actor shard lock, and then locks ONLY the specific scopes that actor
//! belonged to or watched.
use super::{CachePadded, adaptive_shards, lock, Owner, Value};
use cel_distributed::rpc::{
    self,
    pg::{MemberChange, Reader},
};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};


/// Per-scope hard cap on retained events when a watch stalls. Active watches
/// trim consumed events immediately via slowest-cursor reclamation.
const SCOPE_EVENT_CAP: usize = 16_384;

type Origin = (String, u64, u64);
type RemoteGroups = BTreeMap<String, BTreeMap<Origin, usize>>;
/// Local group name -> multiset of (local actor_id -> multiplicity count).
type LocalGroups = BTreeMap<String, HashMap<u64, usize>>;

struct ScopeState {
    scope: String,
    reader: Reader,
    remotes: RemoteGroups,
    groups: LocalGroups,
    watches: HashMap<u64, Watch>,
    events: VecDeque<Event>,
    serial: u64,
}

impl ScopeState {
    fn new(scope: String) -> Self {
        Self {
            scope,
            reader: Reader::default(),
            remotes: RemoteGroups::new(),
            groups: LocalGroups::new(),
            watches: HashMap::new(),
            events: VecDeque::new(),
            serial: 0,
        }
    }

    fn origin(node: Option<&rpc::Handle>, id: u64) -> Origin {
        node.map_or_else(
            || ("nonode@nohost".into(), 0, id),
            |n| (n.local().name.to_string(), n.local().incarnation, id),
        )
    }

    fn refresh(&mut self, node: Option<&rpc::Handle>) {
        let Some(node) = node else {
            return;
        };
        let changes = self.reader.refresh(node, &self.scope);
        for MemberChange {
            node: remote_node,
            incarnation,
            group,
            actor,
            join,
            count,
        } in changes
        {
            let counts = self.remotes.entry(group.clone()).or_default();
            let member = (remote_node, incarnation, actor);
            if join {
                *counts.entry(member.clone()).or_default() += count as usize;
            } else if let Some(n) = counts.get_mut(&member) {
                *n = n.saturating_sub(count as usize);
                if *n == 0 {
                    counts.remove(&member);
                }
            }
            if counts.is_empty() {
                self.remotes.remove(&group);
            }
            if actor != 0 {
                self.record(group, join, member, count as usize);
            }
        }
    }

    fn trim_events(&mut self) {
        if self.watches.is_empty() {
            self.events.clear();
            return;
        }
        let min_cursor = self
            .watches
            .values()
            .map(|w| w.cursor)
            .min()
            .unwrap_or(self.serial);
        while self.events.front().is_some_and(|e| e.seq <= min_cursor) {
            self.events.pop_front();
        }
        while self.events.len() > SCOPE_EVENT_CAP {
            self.events.pop_front();
        }
    }

    fn notify(
        &mut self,
        node: Option<&rpc::Handle>,
        name: String,
        join: bool,
        actor: u64,
        count: usize,
    ) {
        if let Some(n) = node {
            n.pg_publish(&self.scope, &name, actor, join, count as u64);
        }
        let origin = Self::origin(node, actor);
        self.record(name, join, origin, count);
    }

    fn record(&mut self, name: String, join: bool, actor: Origin, count: usize) {
        self.serial += 1;
        if self.watches.is_empty() {
            self.events.clear();
            return;
        }
        self.events.push_back(Event {
            seq: self.serial,
            name,
            join,
            actor,
            count,
        });
        self.trim_events();
    }

    fn all_members(&self, node: Option<&rpc::Handle>, name: &str) -> Value {
        let local_origin = Self::origin(node, 0);
        let locals = self
            .groups
            .get(name)
            .into_iter()
            .flatten()
            .flat_map(|(&id, &count)| {
                let origin = (local_origin.0.clone(), local_origin.1, id);
                std::iter::repeat_with(move || pid_value(&origin)).take(count)
            });
        let remote = self
            .remotes
            .get(name)
            .into_iter()
            .flatten()
            .filter(|(id, _)| id.2 != 0)
            .flat_map(|(id, &count)| std::iter::repeat_with(|| pid_value(id)).take(count));
        vector(locals.chain(remote))
    }

    fn group_names(&self) -> BTreeSet<String> {
        self.groups
            .keys()
            .chain(self.remotes.keys())
            .cloned()
            .collect()
    }
}

#[derive(Default)]
struct ActorPgState {
    /// actor_id -> (scope_name -> (group_name -> count))
    memberships: HashMap<u64, HashMap<String, HashMap<String, usize>>>,
    /// owner_id -> list of (watch_id, scope_name)
    watches: HashMap<u64, Vec<(u64, String)>>,
}

struct Watch {
    owner: u64,
    name: Option<String>,
    cursor: u64,
}

struct Event {
    seq: u64,
    name: String,
    join: bool,
    actor: Origin,
    count: usize,
}

pub(crate) struct Groups {
    node: RwLock<Option<rpc::Handle>>,
    scopes: RwLock<HashMap<String, Arc<Mutex<ScopeState>>>>,
    actor_shards: Box<[CachePadded<Mutex<ActorPgState>>]>,
    watch_index: Box<[WatchShard]>,
    shard_mask: usize,
}
type WatchEntry = (u64, Arc<Mutex<ScopeState>>);
type WatchShard = CachePadded<Mutex<HashMap<u64, WatchEntry>>>;

impl Default for Groups {
    fn default() -> Self {
        let count = adaptive_shards();
        let actor_shards = (0..count)
            .map(|_| CachePadded(Mutex::new(ActorPgState::default())))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let watch_index = (0..count)
            .map(|_| CachePadded(Mutex::new(HashMap::new())))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            node: RwLock::new(None),
            scopes: RwLock::new(HashMap::new()),
            actor_shards,
            watch_index,
            shard_mask: count - 1,
        }
    }
}

impl Groups {
    #[inline]
    fn actor_shard(&self, id: u64) -> &Mutex<ActorPgState> {
        &self.actor_shards[(id as usize) & self.shard_mask]
    }

    #[inline]
    fn watch_shard(&self, id: u64) -> &Mutex<HashMap<u64, WatchEntry>> {
        &self.watch_index[(id as usize) & self.shard_mask]
    }
}

fn vector(items: impl Iterator<Item = Value>) -> Value {
    let items: Vec<_> = items.collect();
    Value::Vector {
        capacity: items.len(),
        elements: items.into(),
    }
}

fn local_members(ids: Option<&HashMap<u64, usize>>) -> Value {
    vector(
        ids.into_iter()
            .flatten()
            .flat_map(|(&id, &count)| std::iter::repeat_n(Value::U64(id), count)),
    )
}

fn pid_value(id: &Origin) -> Value {
    Value::Record(vec![
        Value::Text(id.0.clone()),
        Value::U64(id.1),
        Value::U64(id.2),
    ])
}

impl Groups {
    fn node_handle(&self) -> Option<rpc::Handle> {
        self.node.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn get_scope(&self, scope: &str) -> Option<Arc<Mutex<ScopeState>>> {
        self.scopes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(scope)
            .cloned()
    }

    fn get_or_create_scope(&self, scope: &str) -> Arc<Mutex<ScopeState>> {
        if let Some(existing) = self.get_scope(scope) {
            return existing;
        }
        let mut map = self.scopes.write().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(scope.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(ScopeState::new(scope.to_owned())))),
        )
    }

    pub(crate) fn attach(&self, node: rpc::Handle) {
        let scopes: Vec<Arc<Mutex<ScopeState>>> = self
            .scopes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for scope_arc in scopes {
            let st = lock(&scope_arc);
            for (name, members) in &st.groups {
                if members.is_empty() {
                    node.pg_publish(&st.scope, name, 0, true, 1);
                } else {
                    for (&id, &count) in members {
                        node.pg_publish(&st.scope, name, id, true, count as u64);
                    }
                }
            }
        }
        *self.node.write().unwrap_or_else(|e| e.into_inner()) = Some(node);
    }

    /// Retire an exiting actor from ONLY the scopes it joined or watched.
    /// Safe to call concurrently with `pg:join(scope, name, [id])`.
    pub(super) fn retire(&self, id: u64) {
        let (memberships, watches) = {
            let mut shard = lock(self.actor_shard(id));
            (shard.memberships.remove(&id), shard.watches.remove(&id))
        };
        if let Some(watches) = watches {
            for (watch_id, _scope_name) in watches {
                let entry = lock(self.watch_shard(watch_id)).remove(&watch_id);
                if let Some((_owner, scope_arc)) = entry {
                    let mut st = lock(&scope_arc);
                    if st.watches.remove(&watch_id).is_some() {
                        st.trim_events();
                    }
                }
            }
        }
        if let Some(memberships) = memberships {
            let node = self.node_handle();
            for (scope_name, group_map) in memberships {
                let Some(scope_arc) = self.get_scope(&scope_name) else {
                    continue;
                };
                let mut st = lock(&scope_arc);
                for group_name in group_map.into_keys() {
                    let actual_removed = if let Some(members) = st.groups.get_mut(&group_name) {
                        let count = members.remove(&id).unwrap_or(0);
                        if members.is_empty() {
                            st.groups.remove(&group_name);
                        }
                        count
                    } else {
                        0
                    };
                    if actual_removed > 0 {
                        st.notify(node.as_ref(), group_name, false, id, actual_removed);
                    }
                }
            }
        }
    }

    pub(super) fn run(
        &self,
        vm: &Owner,
        caller: u64,
        op: &str,
        args: &[Value],
    ) -> Result<Value, String> {
        let node = self.node_handle();
        if op == "self_pid" && args.is_empty() {
            return Ok(pid_value(&ScopeState::origin(node.as_ref(), caller)));
        }
        if let [Value::U64(watch_id)] = args {
            let scope_arc = {
                let idx = lock(self.watch_shard(*watch_id));
                match idx.get(watch_id) {
                    Some((owner, arc)) if *owner == caller => Arc::clone(arc),
                    _ => return Err("unknown pg monitor".into()),
                }
            };
            if op == "demonitor" {
                let mut st = lock(&scope_arc);
                let removed = st
                    .watches
                    .get(watch_id)
                    .is_some_and(|w| w.owner == caller);
                if !removed {
                    return Err("unknown pg monitor".into());
                }
                st.watches.remove(watch_id);
                st.trim_events();
                drop(st);
                lock(self.watch_shard(*watch_id)).remove(watch_id);
                let mut shard = lock(self.actor_shard(caller));
                if let Some(list) = shard.watches.get_mut(&caller) {
                    list.retain(|(wid, _)| wid != watch_id);
                    if list.is_empty() {
                        shard.watches.remove(&caller);
                    }
                }
                return Ok(Value::Bool(true));
            }
            if op != "poll" {
                return Err("invalid pg operation".into());
            }
            let mut st = lock(&scope_arc);
            if !st.watches.get(watch_id).is_some_and(|w| w.owner == caller) {
                return Err("unknown pg monitor".into());
            }
            st.refresh(node.as_ref());
            let cursor = st.watches[watch_id].cursor;
            if st
                .events
                .front()
                .is_some_and(|e| e.seq > cursor.saturating_add(1))
            {
                st.watches.remove(watch_id);
                st.trim_events();
                drop(st);
                lock(self.watch_shard(*watch_id)).remove(watch_id);
                let mut shard = lock(self.actor_shard(caller));
                if let Some(list) = shard.watches.get_mut(&caller) {
                    list.retain(|(wid, _)| wid != watch_id);
                    if list.is_empty() {
                        shard.watches.remove(&caller);
                    }
                }
                return Err("pg monitor overflow: take a fresh snapshot".into());
            }
            let filter_name = st.watches[watch_id].name.clone();
            let mut matched = None;
            for e in st.events.iter().filter(|e| e.seq > cursor) {
                if filter_name.as_ref().is_none_or(|n| n == &e.name) {
                    matched = Some((
                        e.seq,
                        Value::Some(Box::new(Value::Record(vec![
                            Value::Text(if e.join { "join" } else { "leave" }.into()),
                            Value::Text(e.name.clone()),
                            pid_value(&e.actor),
                            Value::U64(e.count as u64),
                        ]))),
                    ));
                    break;
                }
            }
            if let Some((seq, val)) = matched {
                if let Some(w) = st.watches.get_mut(watch_id) {
                    w.cursor = seq;
                }
                st.trim_events();
                return Ok(val);
            }
            let latest = st.serial;
            if let Some(w) = st.watches.get_mut(watch_id) {
                w.cursor = latest;
            }
            st.trim_events();
            return Ok(Value::None);
        }

        let Some((Value::Atom(scope), rest)) = args.split_first() else {
            return Err("expected pg scope".into());
        };
        let scope = scope.as_str();
        let scope_arc = if op == "start" || scope == "pg" {
            let arc = self.get_or_create_scope(scope);
            if op == "start" {
                return Ok(Value::Bool(true));
            }
            arc
        } else {
            self.get_scope(scope)
                .ok_or_else(|| "pg scope has not been started".to_owned())?
        };

        let name = match rest.first() {
            Some(Value::Text(s)) if s.len() <= 1024 => Some(s.as_str()),
            None => None,
            _ => return Err("invalid pg group name".into()),
        };

        let mut st = lock(&scope_arc);
        if matches!(op, "groups" | "members" | "monitor" | "monitor_scope") {
            st.refresh(node.as_ref());
        }

        match (op, name, rest.last()) {
            ("groups", None, _) => Ok(vector(st.group_names().into_iter().map(Value::Text))),
            ("local_groups", None, _) => Ok(vector(st.groups.keys().cloned().map(Value::Text))),
            ("members", Some(n), _) => Ok(st.all_members(node.as_ref(), n)),
            ("local_members", Some(n), _) => Ok(local_members(st.groups.get(n))),
            (op @ ("join" | "leave"), Some(name), Some(Value::Vector { elements, .. })) => {
                let pids = elements
                    .iter()
                    .map(|value| match value {
                        Value::U64(id) => Ok(*id),
                        _ => Err("invalid pg member"),
                    })
                    .collect::<Result<Vec<_>, _>>()?;

                if op == "join" {
                    // Dekker Store-Load SeqCst handshake with `try_stop_direct`:
                    // 1) Resolve every target actor and set `has_pg = true` (SeqCst)
                    // 2) Re-check `is_closed_seqcst()` before inserting
                    // 3) Insert into `st.groups` AND `actor_shards[pid]`
                    // 4) Post-insert re-check `is_closed_seqcst()` and roll back any
                    //    actor that exited concurrently before step 3 became visible
                    //    to its `retire()`.
                    let mut targets = Vec::with_capacity(pids.len());
                    for &pid in &pids {
                        let Some(actor) = vm.live_actor_for_pg(pid) else {
                            return Err("expected a live local Actor".into());
                        };
                        actor.mark_pg();
                        if actor.is_closed_seqcst() {
                            return Err("expected a live local Actor".into());
                        }
                        targets.push(actor);
                    }

                    if let Some(n) = node.as_ref() {
                        if pids.is_empty() && !st.groups.contains_key(name) {
                            n.pg_publish(scope, name, 0, true, 1);
                        }
                        if !pids.is_empty() && st.groups.get(name).is_some_and(HashMap::is_empty) {
                            n.pg_publish(scope, name, 0, false, 1);
                        }
                    }

                    let mut counts = HashMap::<u64, usize>::new();
                    for &pid in &pids {
                        *counts.entry(pid).or_default() += 1;
                    }

                    {
                        let members = st.groups.entry(name.to_owned()).or_default();
                        for (&pid, &add) in &counts {
                            *members.entry(pid).or_default() += add;
                        }
                    }
                    for (&pid, &add) in &counts {
                        let mut shard = lock(self.actor_shard(pid));
                        *shard
                            .memberships
                            .entry(pid)
                            .or_default()
                            .entry(scope.to_owned())
                            .or_default()
                            .entry(name.to_owned())
                            .or_default() += add;
                    }

                    // Post-insert liveness verification to close the concurrent
                    // `join(B) + stop(B)` window where B's `retire(B)` ran before
                    // `actor_shards[B]` was updated above.
                    let mut rolled_back = HashMap::<u64, usize>::new();
                    for actor in &targets {
                        if actor.is_closed_seqcst() && !rolled_back.contains_key(&actor.id) {
                            let add = counts[&actor.id];
                            rolled_back.insert(actor.id, add);
                            if let Some(members) = st.groups.get_mut(name) {
                                if let Some(c) = members.get_mut(&actor.id) {
                                    *c = c.saturating_sub(add);
                                    if *c == 0 {
                                        members.remove(&actor.id);
                                    }
                                }
                                if members.is_empty() {
                                    st.groups.remove(name);
                                }
                            }
                            let mut shard = lock(self.actor_shard(actor.id));
                            if let Some(by_scope) = shard.memberships.get_mut(&actor.id) {
                                if let Some(by_group) = by_scope.get_mut(scope) {
                                    if let Some(c) = by_group.get_mut(name) {
                                        *c = c.saturating_sub(add);
                                        if *c == 0 {
                                            by_group.remove(name);
                                        }
                                    }
                                    if by_group.is_empty() {
                                        by_scope.remove(scope);
                                    }
                                }
                                if by_scope.is_empty() {
                                    shard.memberships.remove(&actor.id);
                                }
                            }
                        }
                    }

                    for pid in pids {
                        if !rolled_back.contains_key(&pid) {
                            st.notify(node.as_ref(), name.to_owned(), true, pid, 1);
                        }
                    }
                    return Ok(Value::Bool(true));
                }

                // op == "leave"
                let Some(members) = st.groups.get_mut(name) else {
                    return Ok(Value::Bool(false));
                };
                let mut removed = Vec::new();
                let mut dec_counts = HashMap::<u64, usize>::new();
                for pid in pids {
                    if let Some(c) = members.get_mut(&pid) {
                        if *c > 0 {
                            *c -= 1;
                            if *c == 0 {
                                members.remove(&pid);
                            }
                            *dec_counts.entry(pid).or_default() += 1;
                            removed.push(pid);
                        }
                    }
                }
                let changed = !removed.is_empty();
                if changed && members.is_empty() {
                    st.groups.remove(name);
                }
                for (pid, dec) in dec_counts {
                    let mut shard = lock(self.actor_shard(pid));
                    if let Some(by_scope) = shard.memberships.get_mut(&pid) {
                        if let Some(by_group) = by_scope.get_mut(scope) {
                            if let Some(c) = by_group.get_mut(name) {
                                *c = c.saturating_sub(dec);
                                if *c == 0 {
                                    by_group.remove(name);
                                }
                            }
                            if by_group.is_empty() {
                                by_scope.remove(scope);
                            }
                        }
                        if by_scope.is_empty() {
                            shard.memberships.remove(&pid);
                        }
                    }
                }
                for pid in removed {
                    st.notify(node.as_ref(), name.to_owned(), false, pid, 1);
                }
                Ok(Value::Bool(changed))
            }
            ("monitor", Some(_), _) | ("monitor_scope", None, _) => {
                if let Some(caller_actor) = vm.live_actor_for_pg(caller) {
                    caller_actor.mark_pg();
                    if caller_actor.is_closed_seqcst() {
                        return Err("actor closed".into());
                    }
                }
                let snapshot = match name {
                    Some(n) => st.all_members(node.as_ref(), n),
                    None => vector(st.group_names().into_iter().map(|n| {
                        let v = st.all_members(node.as_ref(), &n);
                        Value::Record(vec![Value::Text(n), v])
                    })),
                };
                let watch_id = loop {
                    let id = getrandom::u64().map_err(|e| e.to_string())?;
                    let mut idx = lock(self.watch_shard(id));
                    if let std::collections::hash_map::Entry::Vacant(slot) = idx.entry(id) {
                        slot.insert((caller, Arc::clone(&scope_arc)));
                        break id;
                    }
                };
                let cursor = st.serial;
                st.watches.insert(
                    watch_id,
                    Watch {
                        owner: caller,
                        name: name.map(str::to_owned),
                        cursor,
                    },
                );
                {
                    let mut shard = lock(self.actor_shard(caller));
                    shard
                        .watches
                        .entry(caller)
                        .or_default()
                        .push((watch_id, scope.to_owned()));
                }
                Ok(Value::Record(vec![Value::U64(watch_id), snapshot]))
            }
            _ => Err("invalid pg operation".into()),
        }
    }
}

impl Drop for Groups {
    fn drop(&mut self) {
        let Some(node) = self.node_handle() else {
            return;
        };
        if node.is_closed() {
            return;
        }
        let scopes: Vec<Arc<Mutex<ScopeState>>> = self
            .scopes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for scope_arc in scopes {
            let st = lock(&scope_arc);
            for (group, members) in &st.groups {
                if members.is_empty() {
                    node.pg_publish(&st.scope, group, 0, false, 1);
                } else {
                    for (&id, &count) in members {
                        node.pg_publish(&st.scope, group, id, false, count as u64);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_actor::Catalog;
    use crate::scheduled_actor::{Config, ExitReason, Service, Vm};
    use crate::CodeImage;

    fn test_service() -> (Vm, Service, Arc<crate::scheduled_actor::Plan>, Arc<CodeImage>) {
        let source = "actor Probe{on Ping()->u64{return 1;}}";
        let prepared = celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
        let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
        let catalog = Arc::new(Catalog::compile(&prepared, Arc::clone(&image)).unwrap());
        let vm = Vm::new(2, 64).unwrap();
        let service = Service::attach_local(
            &vm,
            Config { max_actors: 4096, ..Default::default() },
            Arc::clone(&catalog),
            16,
            None,
        )
        .unwrap();
        let plan = catalog.plans()["Probe"].clone();
        (vm, service, plan, image)
    }

    #[test]
    fn pg_multiset_per_scope_isolation_and_direct_exit_retire() {
        let (mut vm, service, plan, image) = test_service();
        let a = service.spawn(Arc::clone(&plan), Arc::clone(&image), 16).unwrap();
        let b = service.spawn(Arc::clone(&plan), Arc::clone(&image), 16).unwrap();
        let owner = &service.owner;

        owner.pg.run(owner, a.id(), "start", &[Value::Atom("s1".into())]).unwrap();
        owner.pg.run(owner, a.id(), "start", &[Value::Atom("s2".into())]).unwrap();
        owner
            .pg
            .run(
                owner,
                a.id(),
                "join",
                &[
                    Value::Atom("s1".into()),
                    Value::Text("g".into()),
                    Value::Vector {
                        capacity: 2,
                        elements: vec![Value::U64(b.id()), Value::U64(b.id())].into(),
                    },
                ],
            )
            .unwrap();

        let members = owner
            .pg
            .run(owner, a.id(), "local_members", &[Value::Atom("s1".into()), Value::Text("g".into())])
            .unwrap();
        match members {
            Value::Vector { elements, .. } => assert_eq!(elements.len(), 2),
            other => panic!("unexpected: {other:?}"),
        }

        // Watch s2; flood s1 with 5000 joins+leaves; s2 watch must NOT overflow.
        let watch = owner.pg.run(owner, a.id(), "monitor_scope", &[Value::Atom("s2".into())]).unwrap();
        let watch_id = match watch {
            Value::Record(mut v) => match v.remove(0) {
                Value::U64(id) => id,
                _ => panic!(),
            },
            _ => panic!(),
        };
        for _ in 0..5000 {
            owner
                .pg
                .run(
                    owner,
                    a.id(),
                    "join",
                    &[
                        Value::Atom("s1".into()),
                        Value::Text("churn".into()),
                        Value::Vector { capacity: 1, elements: vec![Value::U64(a.id())].into() },
                    ],
                )
                .unwrap();
            owner
                .pg
                .run(
                    owner,
                    a.id(),
                    "leave",
                    &[
                        Value::Atom("s1".into()),
                        Value::Text("churn".into()),
                        Value::Vector { capacity: 1, elements: vec![Value::U64(a.id())].into() },
                    ],
                )
                .unwrap();
        }
        assert_eq!(
            owner.pg.run(owner, a.id(), "poll", &[Value::U64(watch_id)]).unwrap(),
            Value::None
        );

        // Stop B directly: B has_pg == true (joined by A!) and must stay on direct
        // exit path and cleanly retire from s1 without drain_exits!
        let before_direct = owner.direct_exits.load(std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(b.try_stop_direct(owner, ExitReason::Normal, None), crate::scheduled_actor::DirectStopOutcome::StoppedDirect));
        assert_eq!(
            owner.direct_exits.load(std::sync::atomic::Ordering::Relaxed),
            before_direct + 1,
            "has_pg actor should stay on direct exit path"
        );
        let after = owner
            .pg
            .run(owner, a.id(), "local_members", &[Value::Atom("s1".into()), Value::Text("g".into())])
            .unwrap();
        match after {
            Value::Vector { elements, .. } => assert!(elements.is_empty(), "dead member leaked: {elements:?}"),
            other => panic!("unexpected: {other:?}"),
        }
        service.shutdown();
        vm.shutdown();
    }

    #[test]
    fn pg_concurrent_join_and_stop_never_leaves_dead_members() {
        let (mut vm, service, plan, image) = test_service();
        let caller = service.spawn(Arc::clone(&plan), Arc::clone(&image), 16).unwrap();
        let owner = Arc::clone(&service.owner);
        owner.pg.run(&owner, caller.id(), "start", &[Value::Atom("race".into())]).unwrap();

        for round in 0..500 {
            let victim = service.spawn(Arc::clone(&plan), Arc::clone(&image), 16).unwrap();
            let vid = victim.id();
            let o1 = Arc::clone(&owner);
            let cid = caller.id();
            let t = std::thread::spawn(move || {
                let _ = o1.pg.run(
                    &o1,
                    cid,
                    "join",
                    &[
                        Value::Atom("race".into()),
                        Value::Text("grp".into()),
                        Value::Vector { capacity: 1, elements: vec![Value::U64(vid)].into() },
                    ],
                );
            });
            let _ = victim.try_stop_direct(&owner, ExitReason::Normal, None);
            t.join().unwrap();

            let members = owner
                .pg
                .run(&owner, caller.id(), "local_members", &[Value::Atom("race".into()), Value::Text("grp".into())])
                .unwrap();
            match members {
                Value::Vector { elements, .. } => {
                    assert!(elements.is_empty(), "round {round}: dead actor {vid} leaked into pg group");
                }
                other => panic!("unexpected: {other:?}"),
            }
        }
        service.shutdown();
        vm.shutdown();
    }
}
