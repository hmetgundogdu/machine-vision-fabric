//! Realtime egress: the run as a stream of binary records for viewers outside this machine
//! (ADR-0009, `protocol/egress-v2.md`).
//!
//! The runtime's part ends at its local endpoint: [`EgressTap`] turns engine events into items,
//! [`EgressHub`] encodes them on its own thread and hands them to local clients. Listening on a
//! network and TLS belong to a separate process, the `mvf-egress` gateway.
//!
//! **The engine never waits.** It offers items to a bounded queue; a full queue drops the item. A
//! payload (a lease on an arena slot, or a JSON document) is taken only while few are in flight.
//! Every client has a bounded [`Outbox`] that forgets its oldest records first. Each loss is counted,
//! and shows as a gap in the record sequence. Without a client no record is built at all.

pub mod wire;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mvf_engine::{
    EndReason, EngineEvents, NodeOutcome, Observer, RecoveryKind, ReplacementEventKind, RunReport,
    SkipReason, Value,
};
use mvf_graph::{ContractOrigin, Graph};

use crate::model::{PortView, Topology};
use wire::{Header, Record, Shape, ShapeNode, ShapePort, Transition};

/// What is published, and the bounds.
#[derive(Debug, Clone)]
pub struct EgressConfig {
    /// Nodes whose outputs may leave the runtime. Every other node is published as state only.
    pub payload_nodes: Vec<String>,
    /// Items between the engine and the encoder (default 1024).
    pub queue: usize,
    /// Frames and tensors between the engine and the encoder (default 2). Each holds an arena slot.
    pub frames_in_flight: usize,
    /// JSON documents between the engine and the encoder (default 64).
    pub documents_in_flight: usize,
    /// The largest payload published (default 32 MiB).
    pub max_payload: usize,
    /// Bytes kept for a client that falls behind (default 32 MiB).
    pub client_bytes: usize,
}

impl Default for EgressConfig {
    fn default() -> Self {
        Self {
            payload_nodes: Vec::new(),
            queue: 1024,
            frames_in_flight: 2,
            documents_in_flight: 64,
            max_payload: 32 << 20,
            client_bytes: 32 << 20,
        }
    }
}

/// Records waiting for one client. When it is full, the oldest go: a viewer wants to see now.
#[derive(Debug)]
pub struct Outbox {
    state: Mutex<OutboxState>,
    ready: Condvar,
    max_bytes: usize,
    dropped: AtomicU64,
}

#[derive(Debug, Default)]
struct OutboxState {
    queue: VecDeque<Record>,
    bytes: usize,
    closed: bool,
}

/// What [`Outbox::next`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    /// A record.
    Record(Record),
    /// Nothing within the wait.
    Idle,
    /// Closed and empty.
    Closed,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panicking client thread must not take the others down with it.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Records a client may have waiting, whatever their size.
const MAX_WAITING: usize = 4096;

impl Outbox {
    /// An outbox that keeps about `max_bytes`.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            state: Mutex::default(),
            ready: Condvar::new(),
            max_bytes,
            dropped: AtomicU64::new(0),
        }
    }

    /// Adds a record, never waits for the client. The graph's shape is never dropped, and neither is
    /// the newest record, however large.
    pub fn push(&self, record: &Record) {
        let mut s = locked(&self.state);
        if s.closed {
            return;
        }
        s.bytes += record.framed().len();
        s.queue.push_back(record.clone());
        while s.bytes > self.max_bytes || s.queue.len() > MAX_WAITING {
            let last = s.queue.len() - 1;
            let Some(at) = s.queue.iter().take(last).position(|r| !r.is_topology()) else {
                break;
            };
            if let Some(gone) = s.queue.remove(at) {
                s.bytes -= gone.framed().len();
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        drop(s);
        self.ready.notify_one();
    }

    /// The next record, waiting up to `wait`.
    pub fn next(&self, wait: Duration) -> Next {
        let s = locked(&self.state);
        let (mut s, _) = self
            .ready
            .wait_timeout_while(s, wait, |s| s.queue.is_empty() && !s.closed)
            .unwrap_or_else(|e| e.into_inner());
        match s.queue.pop_front() {
            Some(r) => {
                s.bytes -= r.framed().len();
                Next::Record(r)
            }
            None if s.closed => Next::Closed,
            None => Next::Idle,
        }
    }

    /// Takes no more records; the client still gets those that wait.
    pub fn close(&self) {
        locked(&self.state).closed = true;
        self.ready.notify_all();
    }

    /// Records this client lost because it was too slow.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// A payload's place in the budget, given back when the encoder is done with it.
#[derive(Debug)]
struct Permit(Arc<AtomicUsize>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug)]
enum Item {
    Node {
        header: Header,
        node: Arc<str>,
        port: Arc<str>,
        micros: i64,
        has_output: bool,
        faulted: bool,
        bytes: i64,
        payload: Option<(Value, Permit)>,
    },
    Cycle {
        header: Header,
        total: u32,
        accepted: u32,
        this_accepted: bool,
        elapsed_ms: i64,
    },
    Shape(Record),
}

/// Counters of one run's egress.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EgressStats {
    /// Records encoded.
    pub published: u64,
    /// Records the engine could not queue.
    pub dropped: u64,
    /// Payloads left out of their record: too many in flight, too large or unreadable.
    pub payloads_dropped: u64,
    /// Local clients.
    pub clients: usize,
}

#[derive(Debug, Default)]
struct Clients {
    outboxes: Vec<Arc<Outbox>>,
    /// The graph's shape, for clients that come later.
    shape: Option<Record>,
    closed: bool,
}

/// The encoder and its local clients.
#[derive(Debug)]
pub struct EgressHub {
    config: EgressConfig,
    run: [u8; 16],
    tx: Mutex<Option<SyncSender<Item>>>,
    clients: Mutex<Clients>,
    active: AtomicUsize,
    frames: Arc<AtomicUsize>,
    documents: Arc<AtomicUsize>,
    published: AtomicU64,
    dropped: AtomicU64,
    payloads_dropped: AtomicU64,
}

/// A run id: unique enough to tell two runs apart, not a secret.
fn run_id() -> [u8; 16] {
    use std::hash::{BuildHasher, Hasher};
    let mut id = [0u8; 16];
    for half in id.chunks_exact_mut(8) {
        // Seeded by the operating system for every process.
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u32(std::process::id());
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        half.copy_from_slice(&h.finish().to_le_bytes());
    }
    id
}

impl EgressHub {
    /// Starts the encoder thread.
    pub fn start(config: EgressConfig) -> std::io::Result<Arc<Self>> {
        let (tx, rx) = std::sync::mpsc::sync_channel(config.queue.max(1));
        let hub = Arc::new(Self {
            config,
            run: run_id(),
            tx: Mutex::new(Some(tx)),
            clients: Mutex::default(),
            active: AtomicUsize::new(0),
            frames: Arc::default(),
            documents: Arc::default(),
            published: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            payloads_dropped: AtomicU64::new(0),
        });
        let weak = Arc::downgrade(&hub);
        std::thread::Builder::new()
            .name("mvf-egress".into())
            .spawn(move || encode(&rx, &weak))?;
        Ok(hub)
    }

    /// The configuration.
    pub fn config(&self) -> &EgressConfig {
        &self.config
    }

    /// Counters.
    pub fn stats(&self) -> EgressStats {
        EgressStats {
            published: self.published.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            payloads_dropped: self.payloads_dropped.load(Ordering::Relaxed),
            clients: self.active.load(Ordering::Relaxed),
        }
    }

    /// Adds a local client. It gets the graph's shape first, then everything from now on.
    pub fn attach(&self) -> Arc<Outbox> {
        let outbox = Arc::new(Outbox::new(self.config.client_bytes));
        let mut c = locked(&self.clients);
        if let Some(shape) = &c.shape {
            outbox.push(shape);
        }
        if c.closed {
            outbox.close();
        } else {
            c.outboxes.push(outbox.clone());
            self.active.store(c.outboxes.len(), Ordering::Release);
        }
        outbox
    }

    /// Removes a client.
    pub fn detach(&self, outbox: &Arc<Outbox>) {
        let mut c = locked(&self.clients);
        c.outboxes.retain(|o| !Arc::ptr_eq(o, outbox));
        self.active.store(c.outboxes.len(), Ordering::Release);
    }

    fn deliver(&self, record: &Record) {
        self.published.fetch_add(1, Ordering::Relaxed);
        let mut c = locked(&self.clients);
        if record.is_topology() {
            c.shape = Some(record.clone());
        }
        for o in &c.outboxes {
            o.push(record);
        }
    }

    fn end(&self) {
        let mut c = locked(&self.clients);
        c.closed = true;
        for o in &c.outboxes {
            o.close();
        }
    }

    /// After [`EgressTap::finish`]: waits up to `timeout` until every client has been sent
    /// everything and has left. A stuck client is not waited for longer.
    pub fn drain(&self, timeout: Duration) {
        let until = Instant::now() + timeout;
        while Instant::now() < until {
            {
                let c = locked(&self.clients);
                if c.closed && c.outboxes.is_empty() {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A place for one more payload like `value`, if the budget has one.
    fn permit(&self, value: &Value) -> Option<Permit> {
        let (used, limit) = match value {
            Value::Frame(_) | Value::Tensor(_) => (&self.frames, self.config.frames_in_flight),
            _ => (&self.documents, self.config.documents_in_flight),
        };
        used.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < limit).then_some(n + 1)
        })
        .ok()
        .map(|_| Permit(used.clone()))
    }

    fn render(&self, item: Item) -> Record {
        match item {
            Item::Shape(r) => r,
            Item::Cycle {
                header,
                total,
                accepted,
                this_accepted,
                elapsed_ms,
            } => wire::cycle(header, total, accepted, this_accepted, elapsed_ms),
            Item::Node {
                header,
                node,
                port,
                micros,
                has_output,
                faulted,
                bytes,
                payload,
            } => {
                let mut t = Transition {
                    node: &node,
                    port: &port,
                    micros,
                    has_output,
                    faulted,
                    bytes,
                };
                let Some((value, _permit)) = payload else {
                    return wire::node(header, &t);
                };
                let max = self.config.max_payload;
                let record = match &value {
                    Value::Frame(mvf_engine::Frame { payload, .. }) | Value::Tensor(payload) => {
                        payload
                            .try_bytes()
                            .ok()
                            .filter(|b| b.len() <= max)
                            .map(|b| wire::node_with(header, &t, &payload.descriptor, b))
                    }
                    other => wire::as_json(other).and_then(|b| {
                        t.bytes = b.len() as i64;
                        (b.len() <= max)
                            .then(|| wire::node_with(header, &t, &wire::json_descriptor(&b), &b))
                    }),
                };
                record.unwrap_or_else(|| {
                    self.payloads_dropped.fetch_add(1, Ordering::Relaxed);
                    wire::node(header, &t)
                })
            }
        }
    }
}

fn encode(rx: &Receiver<Item>, hub: &std::sync::Weak<EgressHub>) {
    for item in rx {
        let Some(hub) = hub.upgrade() else { return };
        // The payload's lease goes with the item, before the record is handed on.
        let record = hub.render(item);
        hub.deliver(&record);
    }
    if let Some(hub) = hub.upgrade() {
        hub.end();
    }
}

fn shape_of(graph: &Graph) -> Shape {
    let ports = |v: &[PortView]| {
        v.iter()
            .map(|p| ShapePort {
                name: p.name.clone(),
                channel: p.channel.clone(),
                data_type: p.port_type.clone(),
            })
            .collect()
    };
    let topology = Topology::of(graph, &[]);
    let nodes = topology
        .nodes
        .iter()
        .zip(&graph.nodes)
        .map(|(n, g)| {
            let mut out = ShapeNode {
                id: n.id.clone(),
                category: n.category().into(),
                inputs: ports(&n.inputs),
                outputs: ports(&n.outputs),
                ..ShapeNode::default()
            };
            if let Some(p) = &n.primitive {
                (out.kind, out.primitive) = ("embedded-primitive".into(), p.clone());
            } else if matches!(g.origin, ContractOrigin::Builtin(_)) {
                (out.kind, out.builtin) = ("runtime-builtin".into(), n.contract.clone());
            } else {
                (out.kind, out.module) = ("integration-module".into(), n.contract.clone());
            }
            out
        })
        .collect();
    let edge = |control: bool, e: &mvf_graph::Edge| {
        (
            control,
            graph.nodes[e.from.node].id.clone(),
            e.from.port.clone(),
            graph.nodes[e.to.node].id.clone(),
            e.to.port.clone(),
        )
    };
    let data = graph.data_edges.iter().map(|e| edge(false, e));
    let control = graph.control_edges.iter().map(|e| edge(true, e));
    Shape {
        name: topology.pipeline.clone(),
        nodes,
        edges: data.chain(control).collect(),
    }
}

#[derive(Debug)]
struct NodeInfo {
    name: Arc<str>,
    published: bool,
    /// Nothing reads its outputs: a cycle in which one of these ran is an accepted cycle.
    last: bool,
    /// Its output port, when there is only one.
    port: Arc<str>,
}

/// One output of a published node.
#[derive(Debug)]
struct Output {
    port: Arc<str>,
    bytes: i64,
    /// Absent when the budget had no place for it.
    payload: Option<(Value, Permit)>,
}

/// The engine-side half: an [`Observer`] that offers items to the hub and never blocks.
#[derive(Debug)]
pub struct EgressTap {
    hub: Arc<EgressHub>,
    tx: Option<SyncSender<Item>>,
    nodes: HashMap<String, NodeInfo>,
    shape: Shape,
    /// The shape changed and has not been queued yet.
    reshaped: bool,
    /// Outputs that arrived before their node's outcome, and their cycle.
    waiting: HashMap<String, (u64, Vec<Output>)>,
    accepted: BTreeSet<u64>,
    accepted_total: u32,
    seq: u32,
    started: Instant,
}

impl EgressTap {
    /// A tap for a run of `graph`.
    pub fn new(hub: Arc<EgressHub>, graph: &Graph) -> Self {
        let nothing: Arc<str> = "".into();
        let nodes = graph
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let read = graph.edges().any(|e| e.from.node == i);
                let info = NodeInfo {
                    name: n.id.as_str().into(),
                    published: hub.config.payload_nodes.contains(&n.id),
                    last: !n.is_loop() && !n.is_source() && !read,
                    port: match n.contract.spec.ports.outputs.as_slice() {
                        [one] => one.name.as_str().into(),
                        _ => nothing.clone(),
                    },
                };
                (n.id.clone(), info)
            })
            .collect();
        let tx = locked(&hub.tx).take();
        let shape = shape_of(graph);
        // Before the run: a client that connects first still gets the shape first.
        hub.deliver(&wire::topology(hub.run, &shape));
        Self {
            hub,
            tx,
            nodes,
            shape,
            reshaped: false,
            waiting: HashMap::new(),
            accepted: BTreeSet::new(),
            accepted_total: 0,
            seq: 0,
            started: Instant::now(),
        }
    }

    fn watched(&self) -> bool {
        self.hub.active.load(Ordering::Acquire) > 0
    }

    fn header(&mut self, cycle: u64) -> Header {
        self.seq = self.seq.wrapping_add(1);
        Header {
            run: self.hub.run,
            // Engine cycles count from 1, records from 0.
            cycle: cycle.saturating_sub(1) as u32,
            seq: self.seq,
        }
    }

    fn try_offer(&self, item: Item) -> bool {
        self.tx.as_ref().is_none_or(|tx| tx.try_send(item).is_ok())
    }

    fn offer(&self, item: Item) {
        if !self.try_offer(item) {
            self.hub.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn state(&mut self, cycle: u64, node: &str, micros: i64, has_output: bool, faulted: bool) {
        let header = self.header(cycle);
        let Some(n) = self.nodes.get(node) else {
            return;
        };
        self.offer(Item::Node {
            header,
            node: n.name.clone(),
            port: if has_output {
                n.port.clone()
            } else {
                "".into()
            },
            micros,
            has_output,
            faulted,
            bytes: -1,
            payload: None,
        });
    }

    /// Ends the stream: clients get what is queued and are then closed. Call it after the run.
    pub fn finish(&mut self, report: &RunReport) {
        if let EndReason::NodeFailed { node, cycle, .. } = &report.end
            && self.watched()
        {
            self.state(*cycle, node, 0, false, true);
        }
        self.tx = None;
    }
}

impl Observer for EgressTap {
    fn wants_outputs(&mut self, node: &str) -> bool {
        self.watched() && self.nodes.get(node).is_some_and(|n| n.published)
    }

    fn outputs(&mut self, cycle: u64, node: &str, outputs: &BTreeMap<String, Value>) {
        let mut values: Vec<_> = outputs
            .iter()
            .filter(|(_, v)| !matches!(v, Value::Signal(_)))
            .collect();
        // The picture first: some viewers look at one record per node.
        values.sort_by_key(|(_, v)| !matches!(v, Value::Frame(_)));
        let values = values
            .into_iter()
            .map(|(port, v)| {
                let permit = self.hub.permit(v);
                if permit.is_none() {
                    self.hub.payloads_dropped.fetch_add(1, Ordering::Relaxed);
                }
                Output {
                    port: port.as_str().into(),
                    bytes: match v {
                        Value::Frame(f) => f.payload.len() as i64,
                        Value::Tensor(p) => p.len() as i64,
                        _ => -1,
                    },
                    payload: permit.map(|p| (v.clone(), p)),
                }
            })
            .collect();
        self.waiting.insert(node.to_string(), (cycle, values));
    }

    fn node(&mut self, cycle: u64, node: &str, _: u64, outcome: &NodeOutcome) {
        let waiting = self.waiting.remove(node);
        let executed = matches!(outcome, NodeOutcome::Executed { .. });
        if executed && self.nodes.get(node).is_some_and(|n| n.last) {
            self.accepted.insert(cycle);
        }
        if !self.watched() {
            return;
        }
        let (micros, produced) = match outcome {
            NodeOutcome::Executed { duration, outputs } => {
                (duration.as_micros() as i64, *outputs > 0)
            }
            NodeOutcome::Skipped(reason) => {
                let failed = matches!(reason, SkipReason::Failure(_));
                return self.state(cycle, node, 0, false, failed);
            }
        };
        let values = match waiting {
            Some((c, values)) if c == cycle && !values.is_empty() => values,
            _ => return self.state(cycle, node, micros, produced, false),
        };
        for output in values {
            let header = self.header(cycle);
            let Some(n) = self.nodes.get(node) else {
                return;
            };
            self.offer(Item::Node {
                header,
                node: n.name.clone(),
                port: output.port,
                micros,
                has_output: true,
                faulted: false,
                bytes: output.bytes,
                payload: output.payload,
            });
        }
    }

    fn cycle_completed(&mut self, cycle: u64) {
        let this_accepted = self.accepted.remove(&cycle);
        self.accepted_total = self.accepted_total.wrapping_add(u32::from(this_accepted));
        if self.reshaped {
            let shape = wire::topology(self.hub.run, &self.shape);
            self.reshaped = !self.try_offer(Item::Shape(shape));
        }
        if self.watched() {
            let header = self.header(cycle);
            self.offer(Item::Cycle {
                header,
                total: cycle as u32,
                accepted: self.accepted_total,
                this_accepted,
                elapsed_ms: self.started.elapsed().as_millis() as i64,
            });
        }
    }

    fn events(&mut self, events: &EngineEvents<'_>) {
        use ReplacementEventKind::{Promoted, RolledBack};
        for e in events.replacements {
            if matches!(e.kind, Promoted | RolledBack)
                && let Some(version) = &e.to_version
                && let Some(n) = self.shape.nodes.iter_mut().find(|n| n.id == e.node)
                && !n.module.is_empty()
                && n.module != *version
            {
                n.module.clone_from(version);
                self.reshaped = true;
            }
        }
        for e in events.recoveries {
            if e.kind == RecoveryKind::Restarted
                && self.watched()
                && let Some(node) = &e.node
            {
                self.state(e.cycle, node, 0, false, true);
            }
        }
    }
}
