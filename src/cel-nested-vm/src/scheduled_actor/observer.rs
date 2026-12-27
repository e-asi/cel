//! Read-only bounded views (plus explicit stop control). A browser connection does not keep its VM alive.
pub use super::observer_trace::{TraceEvent, TraceSession};
use super::{ExitReason, Owner, Service, WaitStats};
pub use crate::std_io::ObserverResource;
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};
pub use cel_table::snapshots::RowPreview;

const MAX_SCAN: usize = 2048;

pub struct ChildInfo {
    pub id: u64,
    pub parent: u64,
    pub current: Option<u64>,
    pub kind: u128,
    pub phase: &'static str,
    pub policy: super::RestartPolicy,
    pub strategy: &'static str,
    pub failures: u64,
    pub last_error: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LifecycleSummary {
    pub groups: usize,
    pub children: usize,
    pub names: usize,
    pub links: usize,
    pub monitors: usize,
    pub traps_enabled: usize,
    pub exit_signals: usize,
    pub restarts: u64,
    pub exits: u64,
}

#[derive(Clone, Debug)]
pub struct SupervisionSnapshot {
    pub configured: bool,
    pub strategy: &'static str,
    pub max_restarts: u64,
    pub window_ms: u64,
    pub recent_restarts: u64,
    pub children: u64,
    pub running: u64,
    pub starting: u64,
    pub backoff: u64,
    pub failures: u64,
    pub next_retry_ms: u64,
}

#[derive(Clone, Debug, Default)]
pub struct ActorRelations {
    pub registered_names: Vec<String>,
    pub links: Vec<u64>,
    pub monitors_out: Vec<(u64, u64)>,
    pub monitored_by: Vec<(u64, u64)>,
    pub supervisor: Option<u64>,
    pub children: Vec<(u64, Option<u64>, &'static str)>,
    pub trap_exit: bool,
    pub exit_signals: usize,
}

pub struct ActorDetail {
    pub diagnostic: super::ActorDiagnostic,
    pub name: Arc<str>,
    pub queue: Vec<(u32, Option<String>, usize)>,
    pub state_preview: Vec<(String, String)>,
    pub pdict_entries: usize,
    pub pdict_bytes: usize,
    pub pdict: Vec<(Vec<u8>, usize, Vec<u8>, usize)>,
    pub mailbox: (usize, usize),
    pub stats: crate::eval::Stats,
    pub relations: ActorRelations,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ActorDetailSection {
    Overview,
    Messages,
    Dictionary,
    Stack,
    State,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActorSort {
    Id,
    Pending,
    Fuel,
    Memory,
    Mailbox,
}

#[derive(Clone)]
pub struct Handle(Weak<Owner>);
pub struct ActorInfo {
    pub id: u64,
    pub actor_type: u128,
    pub name: Option<Arc<str>>,
    pub registered_name: Option<String>,
    pub status: &'static str,
    pub pending: Option<usize>,
    pub mailbox: Option<(usize, usize)>,
    pub version: Option<u64>,
    pub stats: Option<crate::eval::Stats>,
}
pub struct TableInfo {
    pub id: u64,
    pub owner: u64,
    pub name: Option<String>,
    pub kind: &'static str,
    pub rows: usize,
    pub bytes: usize,
    pub browse: bool,
    pub limits: (usize, usize),
    pub access: &'static str,
}
pub struct Summary {
    pub workers: usize,
    pub actors: usize,
    pub tables: usize,
    pub waits: WaitStats,
}
impl Service {
    pub fn observer(&self) -> Handle {
        Handle(Arc::downgrade(&self.owner))
    }
}
impl Handle {
    /// Snapshot only type names when the listener starts. An idle VM pays no scan.
    pub fn type_names(&self) -> HashMap<u128, String> {
        let Some(owner) = self.0.upgrade() else {
            return Default::default();
        };
        let Some(local) = owner.env.local.get() else {
            return Default::default();
        };
        let catalog = Arc::clone(&local.catalog_lock());
        catalog
            .plans()
            .iter()
            .map(|(name, plan)| (plan.contract().actor_type_id, name.clone()))
            .collect()
    }
    pub fn trace(&self) -> Option<TraceSession> {
        Some(self.0.upgrade()?.env.trace.subscribe())
    }
    #[allow(clippy::type_complexity)]
    pub fn detail(
        &self,
        id: u64,
    ) -> Result<
        Option<(
            super::ActorDiagnostic,
            Arc<str>,
            Vec<(u32, usize)>,
            Vec<String>,
        )>,
        &'static str,
    > {
        let Some(full) = self.detail_full(id)? else {
            return Ok(None);
        };
        Ok(Some((
            full.diagnostic,
            full.name,
            full.queue.into_iter().map(|(h, _, b)| (h, b)).collect(),
            full.state_preview.into_iter().map(|(k, _)| k).collect(),
        )))
    }
    pub fn detail_full(&self, id: u64) -> Result<Option<ActorDetail>, &'static str> {
        self.detail_section(id, None)
    }
    pub fn detail_section(
        &self,
        id: u64,
        section: Option<ActorDetailSection>,
    ) -> Result<Option<ActorDetail>, &'static str> {
        use ActorDetailSection::*;
        let includes = |item| section.is_none_or(|section| section == item);
        let overview = includes(Overview);
        let o = self.0.upgrade().ok_or("VM stopped")?;
        let (actor, relations) = {
            let actor = o.directory.get(id).ok_or("Actor 已退出")?;
            let relations = if overview {
                let Ok(life) = o.life.try_read() else {
                    return Ok(None);
                };
                life.observer_actor_relations(&o.names, id)
            } else {
                ActorRelations::default()
            };
            (actor, relations)
        };
        let Ok(s) = actor.state.try_lock() else {
            return Ok(None);
        };
        let stack = includes(Stack);
        let diagnostic = actor.diagnostic_locked((overview || stack).then_some(&*s), stack);
        let name = s.core.observer_name();
        let queue = if includes(Messages) { s.core.observer_queue_named(48) } else { Vec::new() };
        let state_preview = if includes(State) { s.core.observer_state_preview(48) } else { Vec::new() };
        let dictionary = includes(Dictionary);
        let (pdict_entries, pdict_bytes, pdict) = s
            .process_dict
            .as_deref()
            .map_or((0, 0, Vec::new()), |d| d.observer_preview(if dictionary { 48 } else { 0 }));
        let mailbox = s.core.observer_mailbox();
        let stats = s.core.statistics();
        Ok(Some(ActorDetail {
            diagnostic,
            name,
            queue,
            state_preview,
            pdict_entries,
            pdict_bytes,
            pdict,
            mailbox,
            stats,
            relations,
        }))
    }
    pub fn stop_actor(&self, id: u64) -> Result<bool, &'static str> {
        let o = self.0.upgrade().ok_or("VM stopped")?;
        let actor = o.directory.get(id);
        let Some(actor) = actor else {
            return Ok(false);
        };
        actor.stop_with_reason(ExitReason::Stopped);
        Ok(true)
    }
    #[allow(clippy::type_complexity)]
    pub fn supervision(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Option<((usize, usize, usize, u64, u64), Vec<ChildInfo>)> {
        let owner = self.0.upgrade()?;
        let life = owner.life.try_read().ok()?;
        let (groups, children, names, restarts, exits) = life.observer_counts(owner.names.len());
        let exits = exits.saturating_add(owner.direct_exits.load(std::sync::atomic::Ordering::Relaxed));
        Some((
            (groups, children, names, restarts, exits),
            life.observer_children(after, limit.min(65)),
        ))
    }
    pub fn lifecycle_summary(&self) -> Option<LifecycleSummary> {
        let owner = self.0.upgrade()?;
        let life = owner.life.try_read().ok()?;
        let mut summary = life.observer_lifecycle_summary(owner.names.len());
        summary.exits = summary.exits.saturating_add(owner.direct_exits.load(std::sync::atomic::Ordering::Relaxed));
        Some(summary)
    }
    pub fn actor_supervision(&self, id: u64) -> Option<SupervisionSnapshot> {
        let owner = self.0.upgrade()?;
        let life = owner.life.try_read().ok()?;
        Some(life.observer_supervision_info(&owner, id))
    }
    pub fn registered_names(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Option<Vec<(String, u64, u128)>> {
        let owner = self.0.upgrade()?;
        Some(owner.names.observer_registered_names(after, limit.min(65)))
    }
    pub fn worker_cpu_micros(&self, start: usize, limit: usize) -> Option<Vec<Option<u64>>> {
        Some(self.0.upgrade()?.scheduler.worker_cpu_micros(start, limit))
    }
    pub fn scheduler_cpu(&self) -> Option<(u64, Vec<Option<u64>>)> {
        let owner = self.0.upgrade()?;
        let workers = owner.scheduler.observer_worker_cpu_micros();
        let sampled_at_ms = owner.config.process.uptime().as_millis() as u64;
        Some((sampled_at_ms, workers))
    }
    pub fn scheduler(&self) -> Option<(usize, Vec<(usize, bool)>)> {
        Some(self.0.upgrade()?.scheduler.observer_workers())
    }
    pub fn identity(&self) -> Option<(u64, u64, usize)> {
        let o = self.0.upgrade()?;
        Some((
            o.domain,
            o.config.process.uptime().as_millis() as u64,
            o.config.max_actors,
        ))
    }
    pub fn io(&self) -> Option<Option<(crate::std_io::Stats, usize)>> {
        let o = self.0.upgrade()?;
        let Some(io) = &o.env.io else {
            return Some(None);
        };
        let (s, c) = io.observer_stats()?;
        Some(Some((s, c.file_workers)))
    }
    pub async fn resources(
        &self,
        ports: bool,
        after: Option<u64>,
        limit: usize,
    ) -> Option<Vec<ObserverResource>> {
        let io = self.0.upgrade()?.env.io.clone();
        match io {
            Some(io) => io.observer_page(ports, after, limit).await,
            None => Some(Vec::new()),
        }
    }
    pub fn waits(&self) -> Option<WaitStats> {
        self.0.upgrade()?.waits.try_stats()
    }
    pub fn summary(&self) -> Option<Summary> {
        let owner = self.0.upgrade()?;
        let actors = owner.directory.len();
        let tables = owner.concurrent.observer_tables(None, 0)?.0;
        Some(Summary {
            workers: owner.scheduler.worker_count(),
            actors,
            tables,
            waits: owner.waits.try_stats()?,
        })
    }
    fn snapshot_actor(a: &Arc<super::ScheduledActor>, reg_name: Option<String>) -> ActorInfo {
        use std::sync::atomic::Ordering::Relaxed;
        let atomic_stats = crate::eval::Stats {
            fuel_used: a.obs_fuel_used.load(Relaxed),
            steps: a.obs_steps.load(Relaxed),
            max_depth: a.obs_max_depth.load(Relaxed),
            peak_memory_bytes: a.obs_peak_memory_bytes.load(Relaxed),
            jit_unaccounted: false,
            backend: "lockfree-atomic",
            jit_frames: "",
        };
        let mut row = ActorInfo {
            id: a.id,
            actor_type: a.actor_type,
            name: Some(Arc::clone(&a.obs_name)),
            registered_name: reg_name,
            status: "busy",
            pending: None,
            mailbox: None,
            version: Some(a.obs_version.load(Relaxed)),
            stats: Some(atomic_stats),
        };
        if let Ok(s) = a.state.try_lock() {
            let pending = a.pending_locked(&s);
            row.pending = Some(pending);
            row.name = Some(s.core.observer_name());
            row.stats = Some(s.core.statistics());
            row.mailbox = Some(s.core.observer_mailbox());
            row.version = Some(s.core.code_image().version);
            row.status = if s.closed {
                "closed"
            } else if !s.ready {
                "starting"
            } else if s.stopping {
                "stopping"
            } else if s.wait.is_some() || s.direct_receive.is_some() {
                "waiting"
            } else if pending > 0 {
                "runnable"
            } else {
                "idle"
            };
        }
        row
    }
    pub fn actors(&self, after: Option<u64>, limit: usize) -> Option<Vec<ActorInfo>> {
        let owner = self.0.upgrade()?;
        let (page, mut reg_names) = {
            let _actors_guard = owner.actors.try_read().ok()?;
            let page: Vec<_> = owner
                .directory
                .snapshot_page(after, limit.min(65))
                .into_iter()
                .map(|(_, a)| a)
                .collect();
            let ids: Vec<u64> = page.iter().map(|a| a.id).collect();
            let names = owner.names.observer_names_for_actors(&ids);
            (page, names)
        };
        Some(
            page.into_iter()
                .map(|a| {
                    let reg = reg_names.remove(&a.id);
                    Self::snapshot_actor(&a, reg)
                })
                .collect(),
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub fn actors_query(
        &self,
        after: Option<u64>,
        limit: usize,
        sort: ActorSort,
        desc: bool,
        filter: Option<&str>,
        status: Option<&str>,
        type_names: &HashMap<u128, String>,
    ) -> Option<(Vec<ActorInfo>, bool)> {
        let filter = filter.map(str::trim).filter(|s| !s.is_empty());
        let status = status.map(str::trim).filter(|s| !s.is_empty());
        if sort == ActorSort::Id && !desc && filter.is_none() && status.is_none() {
            return self.actors(after, limit).map(|rows| (rows, false));
        }
        let owner = self.0.upgrade()?;
        let (actors, mut reg_names, truncated) = {
            let _actors_guard = owner.actors.try_read().ok()?;
            let truncated = owner.directory.len() > MAX_SCAN;
            let actors: Vec<_> = owner
                .directory
                .snapshot_page(None, MAX_SCAN)
                .into_iter()
                .map(|(_, a)| a)
                .collect();
            let ids: Vec<u64> = actors.iter().map(|a| a.id).collect();
            let names = owner.names.observer_names_for_actors(&ids);
            (actors, names, truncated)
        };
        let needle = filter.map(|f| f.to_ascii_lowercase());
        let mut rows: Vec<ActorInfo> = actors
            .into_iter()
            .map(|a| {
                let reg = reg_names.remove(&a.id);
                Self::snapshot_actor(&a, reg)
            })
            .filter(|r| {
                if let Some(st) = status {
                    if r.status != st {
                        return false;
                    }
                }
                if let Some(q) = &needle {
                    let id_match = r.id.to_string().contains(q.as_str());
                    let reg_match = r
                        .registered_name
                        .as_deref()
                        .is_some_and(|n| n.to_ascii_lowercase().contains(q.as_str()));
                    let type_str = r
                        .name
                        .as_deref()
                        .or_else(|| type_names.get(&r.actor_type).map(String::as_str))
                        .unwrap_or("");
                    let type_match = type_str.to_ascii_lowercase().contains(q.as_str());
                    if !id_match && !reg_match && !type_match {
                        return false;
                    }
                }
                true
            })
            .collect();
        let key_of = |r: &ActorInfo| -> u64 {
            match sort {
                ActorSort::Id => r.id,
                ActorSort::Pending => r.pending.unwrap_or(0) as u64,
                ActorSort::Fuel => r
                    .stats
                    .as_ref()
                    .filter(|s| !s.jit_unaccounted)
                    .map_or(0, |s| s.fuel_used),
                ActorSort::Memory => r
                    .stats
                    .as_ref()
                    .filter(|s| !s.jit_unaccounted)
                    .map_or(0, |s| s.peak_memory_bytes as u64),
                ActorSort::Mailbox => r.mailbox.map_or(0, |m| m.1 as u64),
            }
        };
        rows.sort_unstable_by(|a, b| {
            let ord = key_of(a).cmp(&key_of(b));
            let ord = if desc { ord.reverse() } else { ord };
            ord.then_with(|| a.id.cmp(&b.id))
        });
        let offset = after.unwrap_or(0).min(rows.len() as u64) as usize;
        let page = rows.into_iter().skip(offset).take(limit.min(65)).collect();
        Some((page, truncated))
    }
    pub fn tables(&self, after: Option<u64>, limit: usize) -> Option<Vec<TableInfo>> {
        self.tables_with_count(after, limit).map(|(_, v)| v)
    }
    pub fn tables_with_count(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Option<(usize, Vec<TableInfo>)> {
        self.0
            .upgrade()?
            .concurrent
            .observer_tables(after, limit.min(65))
    }
    #[allow(clippy::type_complexity)]
    pub fn rows(
        &self,
        id: u64,
        cursor: u64,
        limit: usize,
        key: Option<&[u8]>,
    ) -> Result<Option<(Option<u64>, Vec<RowPreview>)>, &'static str> {
        self.0
            .upgrade()
            .ok_or("VM stopped")?
            .concurrent
            .observer_rows(id, cursor, limit, key)
    }
}
