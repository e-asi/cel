//! Process groups with local lifecycle tracking and node-fenced remote membership. Registering a monitor and taking its snapshot
//! share the same lock as joining and leaving, so there is no subscription gap.
use super::{Owner, Value};
use cel_distributed::rpc::{
    self,
    pg::{MemberChange, Reader},
};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
type Origin = (String, u64, u64);
type RemoteGroups = BTreeMap<String, BTreeMap<Origin, usize>>;
type Members = BTreeMap<String, Vec<u64>>;
#[derive(Default)]
pub(crate) struct Groups {
    node: Option<rpc::Handle>,
    readers: HashMap<String, Reader>,
    remotes: HashMap<String, RemoteGroups>,
    scopes: HashMap<String, Members>,
    watches: HashMap<u64, Watch>,
    events: VecDeque<Event>,
    serial: u64,
    memberships: usize,
    by_actor: HashMap<u64, BTreeMap<(String, String), usize>>,
}
struct Watch {
    owner: u64,
    scope: String,
    name: Option<String>,
    cursor: u64,
}
struct Event {
    seq: u64,
    scope: String,
    name: String,
    join: bool,
    actor: Origin,
    count: usize,
}
fn vector(items: impl Iterator<Item = Value>) -> Value {
    let items: Vec<_> = items.collect();
    Value::Vector {
        capacity: items.len(),
        elements: items.into(),
    }
}
fn local_members(ids: Option<&Vec<u64>>) -> Value {
    vector(ids.into_iter().flatten().copied().map(Value::U64))
}
fn pid_value(id: &Origin) -> Value {
    Value::Record(vec![
        Value::Text(id.0.clone()),
        Value::U64(id.1),
        Value::U64(id.2),
    ])
}
impl Groups {
    pub(crate) fn attach(&mut self, node: rpc::Handle) {
        for (id, joined) in &self.by_actor {
            for ((scope, group), count) in joined {
                node.pg_publish(scope, group, *id, true, *count as u64);
            }
        }
        for (scope, groups) in &self.scopes {
            for (name, members) in groups {
                if members.is_empty() {
                    node.pg_publish(scope, name, 0, true, 1);
                }
            }
        }
        self.node = Some(node);
    }
    fn refresh(&mut self, scope: &str) {
        let Some(node) = self.node.as_ref() else {
            return;
        };
        let changes = self
            .readers
            .entry(scope.to_owned())
            .or_default()
            .refresh(node, scope);
        for MemberChange {
            node,
            incarnation,
            group,
            actor,
            join,
            count,
        } in changes
        {
            let origins = self.remotes.entry(scope.to_owned()).or_default();
            let counts = origins.entry(group.clone()).or_default();
            let member = (node, incarnation, actor);
            if join {
                *counts.entry(member.clone()).or_default() += count as usize;
            } else if let Some(n) = counts.get_mut(&member) {
                *n = n.saturating_sub(count as usize);
                if *n == 0 {
                    counts.remove(&member);
                }
            }
            if counts.is_empty() {
                origins.remove(&group);
            }
            if actor != 0 {
                self.record(scope.into(), group, join, member, count as usize);
            }
        }
    }
    fn origin(&self, id: u64) -> Origin {
        self.node.as_ref().map_or_else(
            || ("nonode@nohost".into(), 0, id),
            |node| (node.local().name.to_string(), node.local().incarnation, id),
        )
    }
    fn all_members(&self, scope: &str, name: &str) -> Value {
        let locals = self
            .scopes
            .get(scope)
            .and_then(|g| g.get(name))
            .into_iter()
            .flatten()
            .map(|&id| pid_value(&self.origin(id)));
        let remote = self
            .remotes
            .get(scope)
            .and_then(|g| g.get(name))
            .into_iter()
            .flatten()
            .filter(|(id, _)| id.2 != 0)
            .flat_map(|(id, count)| std::iter::repeat_with(|| pid_value(id)).take(*count));
        vector(locals.chain(remote))
    }
    fn group_names(&self, scope: &str) -> BTreeSet<String> {
        self.scopes
            .get(scope)
            .into_iter()
            .flat_map(|s| s.keys())
            .chain(self.remotes.get(scope).into_iter().flat_map(|s| s.keys()))
            .cloned()
            .collect()
    }
    fn notify(&mut self, scope: String, name: String, join: bool, actor: u64, count: usize) {
        if let Some(node) = &self.node {
            node.pg_publish(&scope, &name, actor, join, count as u64);
        }
        self.record(scope, name, join, self.origin(actor), count);
    }
    fn record(&mut self, scope: String, name: String, join: bool, actor: Origin, count: usize) {
        self.serial += 1;
        if self.watches.is_empty() {
            self.events.clear();
            return;
        }
        if self.events.len() == 4096 {
            self.events.pop_front();
        }
        self.events.push_back(Event {
            seq: self.serial,
            scope,
            name,
            join,
            actor,
            count,
        });
    }
    pub(super) fn retire(&mut self, id: u64) {
        self.watches.retain(|_, w| w.owner != id);
        // Actor teardown is proportional to the number of groups it joined.
        if let Some(joined) = self.by_actor.remove(&id) {
            for ((scope, name), count) in joined {
                if let Some(groups) = self.scopes.get_mut(&scope) {
                    if let Some(members) = groups.get_mut(&name) {
                        members.retain(|pid| *pid != id);
                        if members.is_empty() {
                            groups.remove(&name);
                        }
                    }
                }
                self.memberships -= count;
                self.notify(scope, name, false, id, count);
            }
        }
    }
    pub(super) fn run(
        &mut self,
        vm: &Owner,
        caller: u64,
        op: &str,
        args: &[Value],
    ) -> Result<Value, String> {
        if op == "self_pid" && args.is_empty() {
            return Ok(pid_value(&self.origin(caller)));
        }
        if let [Value::U64(id)] = args {
            if op == "poll" {
                if let Some(scope) = self
                    .watches
                    .get(id)
                    .filter(|w| w.owner == caller)
                    .map(|w| w.scope.clone())
                {
                    self.refresh(&scope);
                }
            }
            let Some(w) = self.watches.get_mut(id).filter(|w| w.owner == caller) else {
                return Err("unknown pg monitor".into());
            };
            if op == "demonitor" {
                self.watches.remove(id);
                return Ok(Value::Bool(true));
            }
            if op != "poll" {
                return Err("invalid pg operation".into());
            }
            if self
                .events
                .front()
                .is_some_and(|e| e.seq > w.cursor.saturating_add(1))
            {
                self.watches.remove(id);
                return Err("pg monitor overflow: take a fresh snapshot".into());
            }
            for e in self.events.iter().filter(|e| e.seq > w.cursor) {
                if e.scope == w.scope && w.name.as_ref().is_none_or(|n| n == &e.name) {
                    w.cursor = e.seq;
                    return Ok(Value::Some(Box::new(Value::Record(vec![
                        Value::Text(if e.join { "join" } else { "leave" }.into()),
                        Value::Text(e.name.clone()),
                        pid_value(&e.actor),
                        Value::U64(e.count as u64),
                    ]))));
                }
            }
            w.cursor = self.serial;
            return Ok(Value::None);
        }
        let Some((Value::Atom(scope), rest)) = args.split_first() else {
            return Err("expected pg scope".into());
        };
        let scope = scope.as_str();
        if op == "start" || scope == "pg" {
            self.scopes.entry(scope.into()).or_default();
            if op == "start" {
                return Ok(Value::Bool(true));
            }
        }
        if !self.scopes.contains_key(scope) {
            return Err("pg scope has not been started".into());
        }
        if matches!(op, "groups" | "members" | "monitor" | "monitor_scope") {
            self.refresh(scope);
        }
        let name = match rest.first() {
            Some(Value::Text(s)) if s.len() <= 1024 => Some(s.as_str()),
            None => None,
            _ => return Err("invalid pg group name".into()),
        };
        match (op, name, rest.last()) {
            ("groups", None, _) => Ok(vector(self.group_names(scope).into_iter().map(Value::Text))),
            ("local_groups", None, _) => {
                Ok(vector(self.scopes[scope].keys().cloned().map(Value::Text)))
            }
            ("members", Some(n), _) => Ok(self.all_members(scope, n)),
            ("local_members", Some(n), _) => Ok(local_members(self.scopes[scope].get(n))),
            (op @ ("join" | "leave"), Some(name), Some(Value::Vector { elements, .. })) => {
                let groups = self.scopes.get_mut(scope).expect("checked pg scope");
                let pids = elements
                    .iter()
                    .map(|value| match value {
                        Value::U64(id) => Ok(*id),
                        _ => Err("invalid pg member"),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let key = (scope.to_owned(), name.to_owned());
                if op == "join" {
                    if pids.iter().any(|id| !vm.actor_live(*id)) {
                        return Err("expected a live local Actor".into());
                    }
                    if let Some(node) = &self.node {
                        if pids.is_empty() && !groups.contains_key(name) {
                            node.pg_publish(scope, name, 0, true, 1);
                        }
                        if !pids.is_empty() && groups.get(name).is_some_and(Vec::is_empty) {
                            node.pg_publish(scope, name, 0, false, 1);
                        }
                    }
                    groups
                        .entry(name.into())
                        .or_default()
                        .extend_from_slice(&pids);
                    self.memberships += pids.len();
                    for id in pids {
                        *self
                            .by_actor
                            .entry(id)
                            .or_default()
                            .entry(key.clone())
                            .or_default() += 1;
                        self.notify(key.0.clone(), key.1.clone(), true, id, 1);
                    }
                    return Ok(Value::Bool(true));
                }
                let Some(members) = groups.get_mut(name) else {
                    return Ok(Value::Bool(false));
                };
                let mut removed = Vec::new();
                let mut needed = HashMap::<u64, usize>::new();
                for id in pids {
                    let count = self
                        .by_actor
                        .get(&id)
                        .and_then(|groups| groups.get(&key))
                        .copied()
                        .unwrap_or(0);
                    let wanted = needed.entry(id).or_default();
                    if *wanted < count {
                        *wanted += 1;
                        removed.push(id);
                    }
                }
                // Compact the group once, including when a batch contains the
                // same member many times. Preserve the order of surviving IDs.
                members.retain(|id| {
                    if let Some(n) = needed.get_mut(id).filter(|n| **n > 0) {
                        *n -= 1;
                        false
                    } else {
                        true
                    }
                });
                let changed = !removed.is_empty();
                if changed && members.is_empty() {
                    groups.remove(name);
                }
                self.memberships -= removed.len();
                for id in removed {
                    let joined = self.by_actor.get_mut(&id).expect("indexed pg actor");
                    let count = joined.get_mut(&key).expect("indexed pg membership");
                    *count -= 1;
                    if *count == 0 {
                        joined.remove(&key);
                    }
                    if joined.is_empty() {
                        self.by_actor.remove(&id);
                    }
                    self.notify(key.0.clone(), key.1.clone(), false, id, 1);
                }
                Ok(Value::Bool(changed))
            }
            ("monitor", Some(_), _) | ("monitor_scope", None, _) => {
                let snapshot = match name {
                    Some(n) => self.all_members(scope, n),
                    None => vector(self.group_names(scope).into_iter().map(|n| {
                        let v = self.all_members(scope, &n);
                        Value::Record(vec![Value::Text(n), v])
                    })),
                };
                let id = loop {
                    let id = getrandom::u64().map_err(|e| e.to_string())?;
                    if !self.watches.contains_key(&id) {
                        break id;
                    }
                };
                self.watches.insert(
                    id,
                    Watch {
                        owner: caller,
                        scope: scope.into(),
                        name: name.map(str::to_owned),
                        cursor: self.serial,
                    },
                );
                Ok(Value::Record(vec![Value::U64(id), snapshot]))
            }
            _ => Err("invalid pg operation".into()),
        }
    }
}

impl Drop for Groups {
    fn drop(&mut self) {
        if let Some(node) = &self.node {
            if node.is_closed() {
                return;
            }
            for (id, groups) in &self.by_actor {
                for ((scope, group), count) in groups {
                    node.pg_publish(scope, group, *id, false, *count as u64);
                }
            }
            for (scope, groups) in &self.scopes {
                for (group, members) in groups {
                    if members.is_empty() {
                        node.pg_publish(scope, group, 0, false, 1);
                    }
                }
            }
        }
    }
}
