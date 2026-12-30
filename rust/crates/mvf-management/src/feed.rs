//! The observation feed: one ordered, sequenced stream of entries (node deltas, engine events,
//! logs, status) in a bounded ring, plus the current absolute state for snapshots.
//!
//! **The engine never waits for it.** The [`Tap`] runs on the engine thread. It accumulates per-node
//! counters locally and publishes them every `publish_every` with `try_lock`; when a reader holds
//! the lock it keeps accumulating and tries again at the next cycle. Readers copy reference-counted,
//! pre-serialised lines under the lock and write them to their sockets outside it. A reader that
//! falls behind the ring is told how many entries it missed (a *gap*) and gets a fresh snapshot.
//! Nothing waits for a client.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use mvf_engine::{
    EndReason, EngineEvents, LiveEventKind, LogEvent, NodeOutcome, Observer, RunReport,
};
use serde_json::{Value, json};

use crate::model::{API, Histogram, Topology};
use crate::preview::{PreviewConfig, PreviewHub, Sampler};

/// Feed sizing and budgets.
#[derive(Debug, Clone)]
pub struct FeedConfig {
    /// A node execution longer than this counts as a missed deadline (`None`: not counted).
    pub deadline_us: Option<u64>,
    /// Entries kept for subscribers that fall behind (default 4096).
    pub capacity: usize,
    /// How often node counters are published (default 100 ms).
    pub publish_every: Duration,
    /// Log lines admitted per second, sustained (default 200); excess is counted, not queued.
    pub logs_per_second: f64,
    /// Log lines admitted in a burst (default 1000).
    pub log_burst: f64,
    /// Recent log lines and events kept in snapshots (default 50 each).
    pub recent: usize,
}

impl Default for FeedConfig {
    fn default() -> Self {
        Self {
            capacity: 4096,
            publish_every: Duration::from_millis(100),
            logs_per_second: 200.0,
            deadline_us: None,
            log_burst: 1000.0,
            recent: 50,
        }
    }
}

/// The runtime identity a client sees in `hello` and snapshots.
#[derive(Debug, Clone)]
pub struct RuntimeInfo {
    /// Pipeline name.
    pub pipeline: String,
    /// Runtime version.
    pub version: String,
    /// `serial` or `pipelined`.
    pub mode: String,
}

/// What a reader gets after its cursor.
#[derive(Debug)]
pub enum Read {
    /// Lines with `seq > cursor`, in order (pre-serialised `{"op":"entry",…}` JSON).
    Entries(Vec<(u64, Arc<str>)>),
    /// The reader's cursor fell behind the ring: entries `from..=to` are gone.
    Gap {
        /// First missed sequence.
        from: u64,
        /// Last missed sequence.
        to: u64,
    },
}

#[derive(Debug, Default)]
struct State {
    status: &'static str,
    end: Option<Value>,
    cycle: u64,
    nodes: BTreeMap<String, Value>,
    recent_logs: VecDeque<Value>,
    recent_events: VecDeque<Value>,
    /// Executions in progress per node, as last sampled (only nodes that ever ran).
    activity: BTreeMap<String, u32>,
    /// The process that runs each node, as the supervisor last named it.
    pids: BTreeMap<String, u32>,
    /// Cycles in which a node's fallback stood in for a result, since the run started.
    fallbacks: u64,
}

/// The engine's shared-memory arena, which appears when first used.
type ArenaCell = Arc<OnceLock<Arc<mvf_memory::Arena>>>;

/// Executions in progress per node (#35). The engine thread counts with relaxed atomics; the
/// feed's sampler reads them every `publish_every`, off the hot path, so "this node is running"
/// is what was running at that instant, whatever the engine was doing then.
#[derive(Debug)]
pub struct Activity {
    ids: Vec<String>,
    running: Vec<std::sync::atomic::AtomicU32>,
    /// Set by [`Tap::finish`] before the final clear: the sampler publishes nothing after it.
    done: std::sync::atomic::AtomicBool,
}

#[derive(Debug)]
struct Shared {
    entries: VecDeque<(u64, Arc<str>)>,
    /// Sequence of the last entry published (0 = none yet).
    last: u64,
    state: State,
    topology: Arc<Value>,
    tokens: f64,
    refilled: Instant,
    dropped_logs: u64,
}

/// The observation feed of one running engine.
#[derive(Debug)]
pub struct Feed {
    shared: Mutex<Shared>,
    changed: Condvar,
    config: FeedConfig,
    runtime: RuntimeInfo,
    started: Instant,
    started_ms: u64,
    /// Publications the engine thread deferred because a reader held the lock.
    deferred: AtomicU64,
    /// Previews, when the operator opted nodes in.
    previews: OnceLock<Arc<PreviewHub>>,
    /// Realtime egress, when the operator turned it on.
    egress: OnceLock<Arc<crate::egress::EgressHub>>,
    /// Where to read how full the arena is.
    arena: OnceLock<ArenaCell>,
    /// Where to read what happened to events.
    events: OnceLock<Arc<mvf_events::Router>>,
}

impl Feed {
    /// A feed for a pipeline whose topology is filled in later ([`Feed::set_topology`]).
    pub fn new(runtime: RuntimeInfo, config: FeedConfig) -> Arc<Self> {
        let started_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Arc::new(Self {
            shared: Mutex::new(Shared {
                entries: VecDeque::with_capacity(config.capacity.min(65536)),
                last: 0,
                state: State {
                    status: "starting",
                    ..State::default()
                },
                topology: Arc::new(Value::Null),
                tokens: config.log_burst,
                refilled: Instant::now(),
                dropped_logs: 0,
            }),
            changed: Condvar::new(),
            config,
            runtime,
            started: Instant::now(),
            started_ms,
            deferred: AtomicU64::new(0),
            previews: OnceLock::new(),
            egress: OnceLock::new(),
            arena: OnceLock::new(),
            events: OnceLock::new(),
        })
    }

    /// Enables previews of `config.nodes` (before the [`Tap`] is created). Off by default.
    pub fn enable_previews(&self, config: PreviewConfig) -> Arc<PreviewHub> {
        self.previews
            .get_or_init(|| PreviewHub::start(config))
            .clone()
    }

    /// Serves `hub` on the management endpoint (op `egress`). Off by default.
    pub fn enable_egress(&self, hub: Arc<crate::egress::EgressHub>) {
        let _ = self.egress.set(hub);
    }

    /// Shows the use of the engine's arena in snapshots.
    pub fn watch_arena(&self, cell: ArenaCell) {
        let _ = self.arena.set(cell);
    }

    /// Shows the delivery counts of the engine's event router in snapshots.
    pub fn watch_events(&self, router: Arc<mvf_events::Router>) {
        let _ = self.events.set(router);
    }

    /// The egress hub, if egress is on.
    pub fn egress(&self) -> Option<&Arc<crate::egress::EgressHub>> {
        self.egress.get()
    }

    /// The preview hub, if previews are enabled.
    pub fn previews(&self) -> Option<&Arc<PreviewHub>> {
        self.previews.get()
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        // A panicking reader must not take observation down with it.
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts sampling `activity` (the [`Tap`] does this). The sampler stops by itself once the
    /// feed or the activity is gone.
    fn watch(self: &Arc<Self>, activity: &Arc<Activity>) {
        let (feed, act) = (Arc::downgrade(self), Arc::downgrade(activity));
        let every = self.config.publish_every;
        let _ = std::thread::Builder::new()
            .name("mvf-activity".into())
            .spawn(move || {
                let mut last: Vec<u32> = Vec::new();
                loop {
                    std::thread::sleep(every);
                    let (Some(feed), Some(act)) = (feed.upgrade(), act.upgrade()) else {
                        return;
                    };
                    if act.done.load(Ordering::SeqCst) {
                        return;
                    }
                    let now: Vec<u32> = act
                        .running
                        .iter()
                        .map(|a| a.load(Ordering::Relaxed))
                        .collect();
                    if last.len() != now.len() {
                        last = vec![0; now.len()];
                    }
                    let changes: Vec<(String, u32)> = act
                        .ids
                        .iter()
                        .zip(now.iter().zip(&last))
                        .filter(|(_, (n, l))| n != l)
                        .map(|(id, (n, _))| (id.clone(), *n))
                        .collect();
                    if !changes.is_empty() {
                        feed.publish_activity(&changes, Some(&act.done));
                    }
                    last = now;
                }
            });
    }

    /// Marks every node idle (the run is over), publishing only what changes.
    fn clear_activity(&self) {
        let busy: Vec<(String, u32)> = self
            .lock()
            .state
            .activity
            .iter()
            .filter(|(_, n)| **n > 0)
            .map(|(id, _)| (id.clone(), 0))
            .collect();
        if !busy.is_empty() {
            self.publish_activity(&busy, None);
        }
    }

    /// Publishes changed activity counts (a feed thread, never the engine's). A sample taken
    /// before the run ended is dropped if the end got here first (`done`, checked under the lock).
    fn publish_activity(
        &self,
        changes: &[(String, u32)],
        done: Option<&std::sync::atomic::AtomicBool>,
    ) {
        let mut s = self.lock();
        if done.is_some_and(|d| d.load(Ordering::SeqCst)) {
            return;
        }
        let mut map = serde_json::Map::new();
        for (id, n) in changes {
            s.state.activity.insert(id.clone(), *n);
            map.insert(id.clone(), json!(n));
        }
        let at = self.at_ms();
        self.push(
            &mut s,
            json!({"kind": "activity", "atMs": at, "running": map}),
        );
        drop(s);
        self.changed.notify_all();
    }

    /// Sets the topology (before the run starts).
    pub fn set_topology(&self, topology: &Topology) {
        let value = serde_json::to_value(topology).unwrap_or(Value::Null);
        self.lock().topology = Arc::new(value);
    }

    /// Runtime identity for `hello`.
    pub fn hello(&self) -> Value {
        let s = self.lock();
        self.hello_with(&s)
    }

    fn hello_with(&self, s: &Shared) -> Value {
        // The topology names the pipeline once the engine is built.
        let pipeline = s.topology["pipeline"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| self.runtime.pipeline.clone());
        json!({
            "pid": std::process::id(),
            "version": self.runtime.version,
            "pipeline": pipeline,
            "mode": self.runtime.mode,
            "startedAtMs": self.started_ms,
            "api": API,
        })
    }

    /// Milliseconds since the feed was created.
    fn at_ms(&self) -> f64 {
        self.started.elapsed().as_secs_f64() * 1e3
    }

    /// Publications deferred because a reader held the lock (they were retried, not lost).
    pub fn deferred(&self) -> u64 {
        self.deferred.load(Ordering::Relaxed)
    }

    /// The sequence of the last entry published.
    pub fn last_seq(&self) -> u64 {
        self.lock().last
    }

    fn push(&self, shared: &mut Shared, entry: Value) {
        shared.last += 1;
        let line = json!({"op": "entry", "seq": shared.last, "entry": entry}).to_string();
        shared.entries.push_back((shared.last, Arc::from(line)));
        while shared.entries.len() > self.config.capacity {
            shared.entries.pop_front();
        }
    }

    fn remember(&self, list: &mut VecDeque<Value>, v: Value) {
        list.push_back(v);
        while list.len() > self.config.recent {
            list.pop_front();
        }
    }

    /// Adds a log line, within the log budget. Called from any thread (the `Logs` stream); it may
    /// wait for a reader's copy of the ring, never for a client.
    pub fn log(&self, e: &LogEvent) {
        let mut s = self.lock();
        // The supervisor names the process that runs a node; kept even when the line is dropped.
        if e.level == "supervisor"
            && let Some((what, rest)) = e.message.split_once(" pid=")
            && matches!(what, "spawned" | "ready")
            && let Some(Ok(pid)) = rest.split_whitespace().next().map(str::parse)
        {
            s.state.pids.insert(e.node.to_string(), pid);
        }
        // Counted here so that it holds even when the line itself is dropped.
        if e.level == "warn" && e.message.starts_with("Fallback:") {
            s.state.fallbacks += 1;
        }
        let now = Instant::now();
        let refill = now.duration_since(s.refilled).as_secs_f64() * self.config.logs_per_second;
        s.tokens = (s.tokens + refill).min(self.config.log_burst);
        s.refilled = now;
        if s.tokens < 1.0 {
            s.dropped_logs += 1;
            return;
        }
        s.tokens -= 1.0;
        if s.dropped_logs > 0 {
            let n = std::mem::take(&mut s.dropped_logs);
            self.push(&mut s, json!({"kind": "dropped", "logs": n}));
        }
        let entry = json!({
            "kind": "log",
            "atMs": self.at_ms(),
            "node": e.node,
            "generation": e.generation,
            "level": e.level,
            "message": e.message,
        });
        let mut recent = std::mem::take(&mut s.state.recent_logs);
        self.remember(&mut recent, entry.clone());
        s.state.recent_logs = recent;
        self.push(&mut s, entry);
        drop(s);
        self.changed.notify_all();
    }

    /// Publishes node views and events from the engine thread, or returns `false` if a reader
    /// holds the lock (the caller keeps its data and retries).
    fn try_publish(
        &self,
        cycle: u64,
        nodes: &[(String, Value)],
        events: &[Value],
        status: Option<&'static str>,
    ) -> bool {
        let Ok(mut s) = self.shared.try_lock() else {
            self.deferred.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        self.apply(&mut s, cycle, nodes, events, status, None);
        drop(s);
        self.changed.notify_all();
        true
    }

    fn apply(
        &self,
        s: &mut Shared,
        cycle: u64,
        nodes: &[(String, Value)],
        events: &[Value],
        status: Option<&'static str>,
        end: Option<Value>,
    ) {
        s.state.cycle = cycle;
        for e in events {
            let mut recent = std::mem::take(&mut s.state.recent_events);
            self.remember(&mut recent, e.clone());
            s.state.recent_events = recent;
            self.push(s, e.clone());
        }
        if !nodes.is_empty() {
            let mut map = serde_json::Map::new();
            for (id, v) in nodes {
                s.state.nodes.insert(id.clone(), v.clone());
                map.insert(id.clone(), v.clone());
            }
            self.push(
                s,
                json!({"kind": "delta", "atMs": self.at_ms(), "cycle": cycle, "nodes": map}),
            );
        }
        if let Some(status) = status
            && (s.state.status != status || end.is_some())
        {
            s.state.status = status;
            s.state.end = end.clone();
            let mut entry =
                json!({"kind": "status", "atMs": self.at_ms(), "status": status, "cycle": cycle});
            if let Some(end) = end {
                entry["end"] = end;
            }
            self.push(s, entry);
        }
    }

    /// The current state with the sequence it reflects: entries with a higher sequence come after.
    pub fn snapshot(&self) -> (u64, Value) {
        let s = self.lock();
        let snapshot = json!({
            "api": API,
            "runtime": self.hello_with(&s),
            "status": s.state.status,
            "end": s.state.end,
            "cycle": s.state.cycle,
            "topology": *s.topology,
            "nodes": s.state.nodes,
            "pids": s.state.pids,
            "fallbacks": s.state.fallbacks,
            "arena": self.arena.get().and_then(|cell| cell.get()).map(|arena| {
                json!({"slots": arena.slot_count(), "slotBytes": arena.slot_size(),
                       "inUse": arena.in_use(), "refusals": arena.metrics().admission_refusals})
            }),
            "recentLogs": s.state.recent_logs,
            "recentEvents": s.state.recent_events,
            "activity": s.state.activity,
            "events": self.events.get().map(|router| router
                .counts()
                .into_iter()
                .map(|c| json!({"topic": c.topic, "node": c.node, "published": c.published,
                                "delivered": c.delivered, "refused": c.refused,
                                "dropped": c.dropped}))
                .collect::<Vec<_>>()),
            "deferredPublications": self.deferred(),
        });
        (s.last, snapshot)
    }

    /// Waits until `until` for an entry after `after` that `f` recognises (a command's outcome).
    pub fn wait_for<T>(
        &self,
        after: u64,
        until: Instant,
        mut f: impl FnMut(&Value) -> Option<T>,
    ) -> Option<T> {
        let mut cursor = after;
        loop {
            let now = Instant::now();
            if now >= until {
                return None;
            }
            match self.read_after(cursor, until - now) {
                Read::Entries(entries) => {
                    for (seq, line) in entries {
                        cursor = seq;
                        if let Ok(v) = serde_json::from_str::<Value>(&line)
                            && let Some(t) = f(&v["entry"])
                        {
                            return Some(t);
                        }
                    }
                }
                Read::Gap { to, .. } => cursor = to,
            }
        }
    }

    /// Entries after `cursor`, waiting up to `wait` for one to arrive.
    pub fn read_after(&self, cursor: u64, wait: Duration) -> Read {
        let mut s = self.lock();
        if s.last <= cursor {
            let (guard, _) = self
                .changed
                .wait_timeout_while(s, wait, |s| s.last <= cursor)
                .unwrap_or_else(|e| e.into_inner());
            s = guard;
        }
        let oldest = s.entries.front().map(|(seq, _)| *seq).unwrap_or(s.last + 1);
        if cursor + 1 < oldest && s.last > cursor {
            return Read::Gap {
                from: cursor + 1,
                to: oldest - 1,
            };
        }
        Read::Entries(
            s.entries
                .iter()
                .filter(|(seq, _)| *seq > cursor)
                .cloned()
                .collect(),
        )
    }
}

#[derive(Debug, Default)]
struct NodeAcc {
    generation: u64,
    executed: u64,
    skipped: u64,
    /// Failed executions the recovery policy handled (restarted, skipped, or out of restarts).
    failures: u64,
    restarts: u64,
    /// Cycles dropped by backpressure.
    dropped: u64,
    /// The active contract and backend once a replacement or rollback changed them.
    contract: Option<String>,
    backend: Option<String>,
    last_skip: Option<Value>,
    latency: Histogram,
    total_us: u64,
    window_executed: u64,
    deadline_misses: u64,
    window_us: u64,
    window_max_us: u64,
    dirty: bool,
}

/// The engine-side half of the feed: an [`Observer`] that accumulates per-node counters on the
/// engine thread and publishes them without ever blocking it.
#[derive(Debug)]
pub struct Tap {
    feed: Arc<Feed>,
    previews: Option<Arc<PreviewHub>>,
    sampler: Sampler,
    index: BTreeMap<String, usize>,
    nodes: Vec<(String, NodeAcc)>,
    pending: Vec<Value>,
    status: Option<&'static str>,
    cycle: u64,
    last_publish: Instant,
    window_started: Instant,
    activity: Arc<Activity>,
}

impl Tap {
    /// A tap for `feed`'s topology.
    pub fn new(feed: Arc<Feed>, node_ids: impl IntoIterator<Item = String>) -> Self {
        let nodes: Vec<_> = node_ids
            .into_iter()
            .map(|id| (id, NodeAcc::default()))
            .collect();
        let activity = Arc::new(Activity {
            ids: nodes.iter().map(|(id, _)| id.clone()).collect(),
            running: nodes
                .iter()
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect(),
            done: std::sync::atomic::AtomicBool::new(false),
        });
        feed.watch(&activity);
        Self {
            activity,
            index: nodes
                .iter()
                .enumerate()
                .map(|(i, (id, _))| (id.clone(), i))
                .collect(),
            nodes,
            previews: feed.previews().cloned(),
            sampler: Sampler::default(),
            feed,
            pending: Vec::new(),
            status: Some("running"),
            cycle: 0,
            last_publish: Instant::now(),
            window_started: Instant::now(),
        }
    }

    fn view(acc: &NodeAcc, window_s: f64) -> Value {
        let mut v = json!({
            "generation": acc.generation,
            "executed": acc.executed,
            "skipped": acc.skipped,
            "failures": acc.failures,
            "restarts": acc.restarts,
            "dropped": acc.dropped,
            "lastSkip": acc.last_skip,
            "deadlineMisses": acc.deadline_misses,
                "latencyUs": {
                "p50": acc.latency.quantile(0.5),
                "p95": acc.latency.quantile(0.95),
                "p99": acc.latency.quantile(0.99),
                "max": acc.latency.max(),
                "mean": if acc.executed > 0 { acc.total_us as f64 / acc.executed as f64 } else { 0.0 },
            },
            "window": {
                "executed": acc.window_executed,
                "meanUs": if acc.window_executed > 0 { acc.window_us as f64 / acc.window_executed as f64 } else { 0.0 },
                "maxUs": acc.window_max_us,
                "perSecond": if window_s > 0.0 { acc.window_executed as f64 / window_s } else { 0.0 },
            },
        });
        if let Some(c) = &acc.contract {
            v["contract"] = json!(c);
        }
        if let Some(b) = &acc.backend {
            v["backend"] = json!(b);
        }
        v
    }

    fn publish(&mut self, force: bool) {
        if !force && self.last_publish.elapsed() < self.feed.config.publish_every {
            return;
        }
        let window_s = self.window_started.elapsed().as_secs_f64();
        let nodes: Vec<(String, Value)> = self
            .nodes
            .iter()
            .filter(|(_, a)| a.dirty)
            .map(|(id, a)| (id.clone(), Self::view(a, window_s)))
            .collect();
        if nodes.is_empty() && self.pending.is_empty() && self.status.is_none() {
            self.last_publish = Instant::now();
            return;
        }
        if self
            .feed
            .try_publish(self.cycle, &nodes, &self.pending, self.status)
        {
            self.pending.clear();
            self.status = None;
            for (_, a) in &mut self.nodes {
                a.dirty = false;
                a.window_executed = 0;
                a.window_us = 0;
                a.window_max_us = 0;
            }
            self.last_publish = Instant::now();
            self.window_started = self.last_publish;
        }
    }

    /// Publishes the final state once the run is over (exact counters from the report). Waits for
    /// the lock: the run has ended, nothing is on the hot path any more.
    pub fn finish(&mut self, report: &RunReport) {
        let window_s = self.window_started.elapsed().as_secs_f64();
        // Nothing runs any more; say so before the final status, whatever was sampled last.
        self.activity.done.store(true, Ordering::SeqCst);
        for a in &self.activity.running {
            a.store(0, Ordering::Relaxed);
        }
        self.feed.clear_activity();
        for stats in &report.nodes {
            if let Some(&i) = self.index.get(&stats.id) {
                let a = &mut self.nodes[i].1;
                a.generation = stats.generation;
                a.executed = stats.executed;
                a.skipped = stats.skipped;
                a.dirty = true;
            }
        }
        let nodes: Vec<(String, Value)> = self
            .nodes
            .iter()
            .map(|(id, a)| (id.clone(), Self::view(a, window_s)))
            .collect();
        let end = serde_json::to_value(&report.end).unwrap_or(Value::Null);
        let feed = Arc::clone(&self.feed);
        let mut s = feed.lock();
        feed.apply(
            &mut s,
            report.cycles_completed,
            &nodes,
            &self.pending,
            Some("stopped"),
            Some(end),
        );
        drop(s);
        feed.changed.notify_all();
        self.pending.clear();
    }

    /// Records a run that could not start (no report yet): status `stopped` with the failure.
    pub fn failed_to_start(&mut self, reason: &EndReason) {
        let end = serde_json::to_value(reason).unwrap_or(Value::Null);
        let feed = Arc::clone(&self.feed);
        let mut s = feed.lock();
        feed.apply(&mut s, 0, &[], &[], Some("stopped"), Some(end));
        drop(s);
        feed.changed.notify_all();
    }
}

impl Observer for Tap {
    fn wants_activity(&self) -> bool {
        true
    }

    fn node_started(&mut self, cycle: u64, node: &str) {
        let _ = cycle;
        if let Some(&i) = self.index.get(node) {
            self.activity.running[i].fetch_add(1, Ordering::Relaxed);
        }
        // A source may wait long for its first frame (a triggered camera). The line runs from
        // here, not from the end of its first cycle: `mvf agent add` waits for this.
        if self.status.is_some() {
            self.publish(true);
        }
    }

    fn node_stopped(&mut self, cycle: u64, node: &str) {
        let _ = cycle;
        if let Some(&i) = self.index.get(node) {
            let _ =
                self.activity.running[i].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    Some(v.saturating_sub(1))
                });
        }
    }

    fn node(&mut self, cycle: u64, node: &str, generation: u64, outcome: &NodeOutcome) {
        let _ = cycle;
        let Some(&i) = self.index.get(node) else {
            return;
        };
        // A node skipped before it started was never counted: never below zero.
        let _ = self.activity.running[i].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
            Some(v.saturating_sub(1))
        });
        let a = &mut self.nodes[i].1;
        a.generation = generation;
        a.dirty = true;
        match outcome {
            NodeOutcome::Executed { duration, .. } => {
                let us = duration.as_micros().min(u128::from(u64::MAX)) as u64;
                a.executed += 1;
                a.total_us += us;
                a.latency.record(us);
                a.window_executed += 1;
                if self.feed.config.deadline_us.is_some_and(|limit| us > limit) {
                    a.deadline_misses += 1;
                }
                a.window_us += us;
                a.window_max_us = a.window_max_us.max(us);
            }
            NodeOutcome::Skipped(reason) => {
                a.skipped += 1;
                a.last_skip = serde_json::to_value(reason).ok();
            }
        }
    }

    fn cycle_completed(&mut self, cycle: u64) {
        self.cycle = cycle;
        self.publish(false);
    }

    fn events(&mut self, events: &EngineEvents<'_>) {
        use mvf_engine::{RecoveryKind as R, ReplacementEventKind as K};
        for e in events.replacements {
            if matches!(e.kind, K::Promoted | K::RolledBack)
                && let Some(&i) = self.index.get(&e.node)
            {
                let a = &mut self.nodes[i].1;
                a.contract = e.to_version.clone();
                a.backend = e.backend.clone();
                if let Some(g) = e.to_generation {
                    a.generation = g;
                }
                a.dirty = true;
            }
        }
        for e in events.recoveries {
            if let Some(&i) = e.node.as_deref().and_then(|n| self.index.get(n)) {
                let a = &mut self.nodes[i].1;
                match e.kind {
                    R::Restarted => {
                        a.failures += 1;
                        a.restarts += 1;
                    }
                    R::Skipped | R::RestartFailed | R::RestartsExhausted => a.failures += 1,
                    R::Dropped => a.dropped += 1,
                    _ => {}
                }
                a.dirty = true;
            }
        }
        for e in events.replacements {
            self.pending
                .push(json!({"kind": "event", "event": "replacement", "detail": e}));
        }
        for e in events.recoveries {
            self.pending
                .push(json!({"kind": "event", "event": "recovery", "detail": e}));
        }
        for e in events.live {
            match e.kind {
                LiveEventKind::Paused => self.status = Some("paused"),
                LiveEventKind::Resumed => self.status = Some("running"),
                _ => {}
            }
            self.pending
                .push(json!({"kind": "event", "event": "live", "detail": e}));
        }
        // Events are rare and matter: publish them now rather than at the next interval.
        self.publish(true);
    }

    fn idle(&mut self) {
        // A reader held the lock when the pause was announced: say it now.
        if !self.pending.is_empty() || self.status.is_some() {
            self.publish(true);
        }
    }

    fn wants_outputs(&mut self, node: &str) -> bool {
        match &self.previews {
            Some(hub) => self.sampler.wants(hub, node),
            None => false,
        }
    }

    fn outputs(&mut self, cycle: u64, node: &str, outputs: &BTreeMap<String, mvf_engine::Value>) {
        if let Some(hub) = &self.previews
            && let Some(frame) = outputs
                .values()
                .find(|v| matches!(v, mvf_engine::Value::Frame(_)))
        {
            hub.offer(node, cycle, frame);
        }
    }
}

/// Forwards every event to two observers (the CLI's own and a [`Tap`]).
#[derive(Debug)]
pub struct Tee<'a, A: ?Sized, B: ?Sized> {
    a: &'a mut A,
    b: &'a mut B,
    /// Per node, how many samples each of the two asked for and has not had yet. In the serial
    /// executor `outputs` follows `wants_outputs` at once; in the pipelined one other nodes'
    /// calls come in between (see [`Observer::wants_outputs`]).
    wanted: Vec<(String, [u32; 2])>,
}

impl<'a, A: Observer + ?Sized, B: Observer + ?Sized> Tee<'a, A, B> {
    /// Both observers, `a` first.
    pub fn new(a: &'a mut A, b: &'a mut B) -> Self {
        Self {
            a,
            b,
            wanted: Vec::new(),
        }
    }
}

impl<A: Observer + ?Sized, B: Observer + ?Sized> Observer for Tee<'_, A, B> {
    fn wants_activity(&self) -> bool {
        self.a.wants_activity() || self.b.wants_activity()
    }

    fn node_started(&mut self, cycle: u64, node: &str) {
        self.a.node_started(cycle, node);
        self.b.node_started(cycle, node);
    }

    fn node_stopped(&mut self, cycle: u64, node: &str) {
        self.a.node_stopped(cycle, node);
        self.b.node_stopped(cycle, node);
    }

    fn node(&mut self, cycle: u64, node: &str, generation: u64, outcome: &NodeOutcome) {
        self.a.node(cycle, node, generation, outcome);
        self.b.node(cycle, node, generation, outcome);
    }

    fn cycle_completed(&mut self, cycle: u64) {
        self.a.cycle_completed(cycle);
        self.b.cycle_completed(cycle);
    }

    fn events(&mut self, events: &EngineEvents<'_>) {
        self.a.events(events);
        self.b.events(events);
    }

    fn idle(&mut self) {
        self.a.idle();
        self.b.idle();
    }

    fn wants_outputs(&mut self, node: &str) -> bool {
        let asked = [self.a.wants_outputs(node), self.b.wants_outputs(node)];
        if !asked.contains(&true) {
            return false;
        }
        let i = match self.wanted.iter().position(|(n, _)| n == node) {
            Some(i) => i,
            None => {
                self.wanted.push((node.to_string(), [0, 0]));
                self.wanted.len() - 1
            }
        };
        for (count, yes) in self.wanted[i].1.iter_mut().zip(asked) {
            if yes {
                *count = count.saturating_add(1);
            }
        }
        true
    }

    fn outputs(&mut self, cycle: u64, node: &str, outputs: &BTreeMap<String, mvf_engine::Value>) {
        let Some((_, counts)) = self.wanted.iter_mut().find(|(n, _)| n == node) else {
            return;
        };
        let due = [counts[0] > 0, counts[1] > 0];
        for (count, d) in counts.iter_mut().zip(due) {
            if d {
                *count -= 1;
            }
        }
        if due[0] {
            self.a.outputs(cycle, node, outputs);
        }
        if due[1] {
            self.b.outputs(cycle, node, outputs);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mvf_engine::LiveEvent;

    /// The announcement of a pause meets a reader that holds the lock. No cycle follows, so it must
    /// not wait for one.
    #[test]
    fn a_line_waiting_for_its_first_frame_is_reported_running() {
        let info = RuntimeInfo {
            pipeline: "p".into(),
            version: "t".into(),
            mode: "serial".into(),
        };
        let feed = Feed::new(info, FeedConfig::default());
        let mut tap = Tap::new(feed.clone(), ["cam".to_string()]);
        tap.node_started(1, "cam");
        assert_eq!(feed.snapshot().1["status"], "running");
    }

    #[test]
    fn a_pause_announced_while_a_reader_holds_the_lock_is_published_while_paused() {
        let info = RuntimeInfo {
            pipeline: "p".into(),
            version: "t".into(),
            mode: "serial".into(),
        };
        let feed = Feed::new(info, FeedConfig::default());
        let mut tap = Tap::new(feed.clone(), ["cam".to_string()]);
        let paused = LiveEvent {
            cycle: 4,
            node: None,
            field: None,
            kind: LiveEventKind::Paused,
            persisted: false,
            message: None,
        };
        let reader = feed.lock();
        tap.events(&EngineEvents {
            replacements: &[],
            recoveries: &[],
            live: &[paused],
        });
        drop(reader);
        assert_eq!(feed.snapshot().1["status"], "starting", "deferred");
        tap.idle();
        let (seq, snapshot) = feed.snapshot();
        assert_eq!(snapshot["status"], "paused");
        assert_eq!(snapshot["recentEvents"][0]["detail"]["kind"], "paused");
        tap.idle();
        assert_eq!(feed.last_seq(), seq, "said once");
    }
}
