//! Typed event fabric (#21, ADR-0011): declared topics routed between the nodes of one runtime.
//!
//! Publishing never blocks on a subscriber: a message is put in each subscriber's bounded mailbox
//! or refused, and the publisher is told which. Delivery is at most once, in order per publisher
//! and topic. A `state` topic keeps its latest value, hands it to a subscriber when it attaches and
//! keeps only the newest one waiting.

mod fits;

pub use fits::fits;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use mvf_contract::validate::is_valid_id;
use serde_json::{Value, json};

/// What a topic carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Something happened.
    Event,
    /// A request to act, sent to one node.
    Command,
    /// The latest value of something, with one writer.
    State,
    /// A question to one node, which answers it.
    Request,
}

/// What a full mailbox does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Overflow {
    /// Refuse the new message.
    #[default]
    Reject,
    /// Drop the oldest message of this topic. Only for best-effort events.
    DropOldest,
}

/// A declared topic.
#[derive(Debug, Clone)]
pub struct Topic {
    /// Dot-separated ids, e.g. `alarm.state`.
    pub name: String,
    /// What it carries.
    pub kind: Kind,
    /// JSON Schema (the graph's subset) every payload is checked against.
    pub schema: Value,
    /// Nodes that may publish.
    pub publishers: BTreeSet<String>,
    /// Nodes that receive.
    pub subscribers: BTreeSet<String>,
    /// JSON Schema of the answer to a request (default: any value).
    pub reply: Option<Value>,
    /// What happens when a subscriber's mailbox is full.
    pub overflow: Overflow,
}

/// The bound of one node's mailbox.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Most messages waiting.
    pub messages: usize,
    /// Most payload bytes waiting.
    pub bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            messages: 64,
            bytes: 256 * 1024,
        }
    }
}

/// A delivered message.
#[derive(Debug, Clone)]
pub struct Message {
    /// Topic name.
    pub topic: String,
    /// Publishing node.
    pub source: String,
    /// The publisher's generation.
    pub generation: u32,
    /// Position among everything this router accepted; for a state topic, its revision.
    pub sequence: u64,
    /// The payload, shared between subscribers.
    pub payload: Arc<Value>,
    /// When it was published.
    pub published: Instant,
    /// The number to answer with, when this is a request.
    pub request: Option<u64>,
    expires: Option<Instant>,
    bytes: usize,
}

/// What happened for one subscriber.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// In its mailbox. Not yet handled.
    Accepted,
    /// Its mailbox is full.
    Full,
    /// It is not attached.
    Unavailable,
}

/// Why nothing was published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// No such topic.
    UnknownTopic,
    /// The source may not publish it, or the target does not subscribe.
    NotAllowed,
    /// The publisher is not attached with this generation.
    StaleGeneration,
    /// A command without a target.
    NoTarget,
    /// The payload does not fit the schema.
    Schema(String),
    /// A request that no node can take: its mailbox is full or it is not attached.
    NotTaken(Admission),
    /// An answer to a request that is not waiting for one: unknown, expired or already answered.
    NoRequest,
}

/// Counters of one node's mailbox.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Messages waiting now.
    pub depth: usize,
    /// Most ever waiting.
    pub high_water: usize,
    /// Messages put in the mailbox.
    pub accepted: u64,
    /// Refused because it was full.
    pub rejected: u64,
    /// Removed unread: drop-oldest, or the node detached.
    pub dropped: u64,
    /// Removed unread because their time ran out.
    pub expired: u64,
}

/// What one node did with one topic, since the runtime started.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Count {
    /// Topic name.
    pub topic: String,
    /// Publisher or subscriber.
    pub node: String,
    /// Messages it published that the router took.
    pub published: u64,
    /// Messages its handler finished.
    pub delivered: u64,
    /// As a publisher: publishes the router refused. As a subscriber: messages its full mailbox
    /// refused.
    pub refused: u64,
    /// Messages for it that it never handled: it was not running, stopped, or they expired or
    /// made room for newer ones.
    pub dropped: u64,
}

/// Most requests of one node that wait for an answer.
const PENDING: usize = 64;
/// Most answers that wait to be written to one node.
const REPLIES: usize = 128;

/// An answer on its way back to a publisher.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    /// The number the node gave when it published.
    pub id: u64,
    /// `{"ok": true, ...}` or `{"ok": false, "error": "..."}`.
    pub body: Value,
}

#[derive(Debug)]
struct Pending {
    caller: String,
    generation: u32,
    id: u64,
    responder: String,
    topic: String,
    deadline: Instant,
}

impl Pending {
    fn answer(&self, nodes: &mut BTreeMap<String, Mailbox>, body: Value) {
        if let Some(mailbox) = nodes.get_mut(&self.caller)
            && mailbox.generation == Some(self.generation)
        {
            mailbox.reply(Reply { id: self.id, body });
        }
    }
}

#[derive(Debug, Default)]
struct Mailbox {
    generation: Option<u32>,
    replies: VecDeque<Reply>,
    queue: VecDeque<Message>,
    bytes: usize,
    stats: Stats,
}

impl Mailbox {
    fn remove(&mut self, at: usize) -> Option<Message> {
        let message = self.queue.remove(at)?;
        self.bytes -= message.bytes;
        Some(message)
    }

    fn reply(&mut self, reply: Reply) {
        if self.replies.len() >= REPLIES {
            self.replies.pop_front();
        }
        self.replies.push_back(reply);
    }

    fn put(
        &mut self,
        message: Message,
        topic: &Topic,
        limits: Limits,
        dropped: &mut Vec<String>,
    ) -> Admission {
        if self.generation.is_none() {
            return Admission::Unavailable;
        }
        // Only the newest value of a state topic waits.
        if topic.kind == Kind::State
            && let Some(at) = self.queue.iter().position(|m| m.topic == topic.name)
        {
            self.remove(at);
        }
        let fits =
            |m: &Self| m.queue.len() < limits.messages && m.bytes + message.bytes <= limits.bytes;
        while !fits(self) && topic.overflow == Overflow::DropOldest {
            let Some(at) = self.queue.iter().position(|m| m.topic == topic.name) else {
                break;
            };
            if let Some(old) = self.remove(at) {
                dropped.push(old.topic);
            }
            self.stats.dropped += 1;
        }
        if !fits(self) {
            self.stats.rejected += 1;
            return Admission::Full;
        }
        self.bytes += message.bytes;
        self.queue.push_back(message);
        self.stats.accepted += 1;
        self.stats.high_water = self.stats.high_water.max(self.queue.len());
        Admission::Accepted
    }
}

#[derive(Debug, Default)]
struct State {
    nodes: BTreeMap<String, Mailbox>,
    latest: BTreeMap<String, Message>,
    sequence: u64,
    /// By topic, then node.
    counts: BTreeMap<(String, String), Count>,
    /// Requests that wait for an answer, by their number.
    pending: BTreeMap<u64, Pending>,
}

fn count<'a>(
    counts: &'a mut BTreeMap<(String, String), Count>,
    topic: &str,
    node: &str,
) -> &'a mut Count {
    counts
        .entry((topic.to_string(), node.to_string()))
        .or_insert_with(|| Count {
            topic: topic.to_string(),
            node: node.to_string(),
            ..Count::default()
        })
}

/// The router of one runtime.
#[derive(Debug)]
pub struct Router {
    topics: BTreeMap<String, Topic>,
    limits: Limits,
    state: Mutex<State>,
    mail: Condvar,
}

impl Router {
    /// A router for `topics`, or the first mistake in them.
    pub fn new(topics: Vec<Topic>, limits: Limits) -> Result<Self, String> {
        let mut by_name = BTreeMap::new();
        for topic in topics {
            let name = &topic.name;
            if !name.split('.').all(is_valid_id) {
                return Err(format!("`{name}` is not a topic name"));
            }
            mvf_graph::values::validate_schema(&topic.schema)
                .map_err(|e| format!("topic `{name}`: {e}"))?;
            if topic.kind == Kind::State && topic.publishers.len() != 1 {
                return Err(format!("state topic `{name}` needs exactly one publisher"));
            }
            if topic.kind == Kind::Request && topic.subscribers.len() != 1 {
                return Err(format!(
                    "request topic `{name}` needs exactly one subscriber"
                ));
            }
            if let Some(reply) = &topic.reply {
                if topic.kind != Kind::Request {
                    return Err(format!("topic `{name}`: only a request has a reply"));
                }
                mvf_graph::values::validate_schema(reply)
                    .map_err(|e| format!("topic `{name}`: reply: {e}"))?;
            }
            if topic.kind != Kind::Event && topic.overflow == Overflow::DropOldest {
                return Err(format!("topic `{name}`: only events may drop messages"));
            }
            if by_name.insert(name.clone(), topic).is_some() {
                return Err("a topic is declared twice".into());
            }
        }
        Ok(Self {
            topics: by_name,
            limits,
            state: Mutex::default(),
            mail: Condvar::new(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // No code here panics while holding the lock with the state half changed.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A node is ready to send and receive. Its mailbox starts with the current value of every
    /// state topic it subscribes to; under one lock, so no change can fall between.
    pub fn attach(&self, node: &str, generation: u32) {
        let mut state = self.state();
        Self::empty(&mut state, node);
        let State {
            nodes,
            latest,
            counts,
            ..
        } = &mut *state;
        let mailbox = nodes.entry(node.to_string()).or_default();
        mailbox.generation = Some(generation);
        for (name, message) in latest.iter() {
            if let Some(topic) = self.topics.get(name)
                && topic.subscribers.contains(node)
            {
                let mut dropped = Vec::new();
                if mailbox.put(message.clone(), topic, self.limits, &mut dropped) == Admission::Full
                {
                    count(counts, name, node).refused += 1;
                }
            }
        }
        drop(state);
        self.mail.notify_all();
    }

    /// The generation `node` is attached with, if any.
    pub fn generation(&self, node: &str) -> Option<u32> {
        self.state().nodes.get(node).and_then(|m| m.generation)
    }

    /// Whether `node` publishes or subscribes to any topic.
    pub fn takes_part(&self, node: &str) -> bool {
        self.topics
            .values()
            .any(|t| t.publishers.contains(node) || t.subscribers.contains(node))
    }

    /// Whether `node` subscribes to any topic.
    pub fn subscribes(&self, node: &str) -> bool {
        self.topics.values().any(|t| t.subscribers.contains(node))
    }

    /// Loses what waits for `node`, and fails the requests it has not answered.
    fn empty(state: &mut State, node: &str) {
        let State {
            nodes,
            counts,
            pending,
            ..
        } = state;
        if let Some(mailbox) = nodes.get_mut(node) {
            for message in &mailbox.queue {
                count(counts, &message.topic, node).dropped += 1;
            }
            mailbox.stats.dropped += mailbox.queue.len() as u64;
            mailbox.queue.clear();
            mailbox.replies.clear();
            mailbox.bytes = 0;
            mailbox.generation = None;
        }
        pending.retain(|_, request| {
            if request.responder == node {
                let why = format!("`{node}` stopped before it answered `{}`", request.topic);
                request.answer(nodes, serde_json::json!({"ok": false, "error": why}));
            }
            request.responder != node && request.caller != node
        });
    }

    /// A node stopped or died. What it had not read is lost and counted.
    pub fn detach(&self, node: &str) {
        Self::empty(&mut self.state(), node);
        self.mail.notify_all();
    }

    /// Puts `payload` in the mailbox of every subscriber, or only `target`'s, and says what
    /// happened for each. Never waits for a subscriber.
    pub fn publish(
        &self,
        source: &str,
        generation: u32,
        topic: &str,
        target: Option<&str>,
        payload: Value,
        ttl: Option<Duration>,
    ) -> Result<Vec<(String, Admission)>, Refused> {
        let topic = self.topics.get(topic).ok_or(Refused::UnknownTopic)?;
        let bytes = self.check(source, topic, target, &payload);
        let mut state = self.state();
        let bytes = self.counted(&mut state, source, generation, topic, bytes)?;
        let message = self.message(&mut state, source, generation, topic, payload, ttl, bytes);
        if topic.kind == Kind::State {
            state.latest.insert(topic.name.clone(), message.clone());
        }
        let outcomes = self.put(&mut state, topic, target, &message);
        drop(state);
        self.mail.notify_all();
        Ok(outcomes)
    }

    /// Asks the one subscriber of a request topic. Its answer, or why there is none, reaches
    /// `source` as a [`Reply`] with `id`. Never waits.
    pub fn request(
        &self,
        source: &str,
        generation: u32,
        topic: &str,
        payload: Value,
        timeout: Duration,
        id: u64,
    ) -> Result<(), Refused> {
        let topic = self.topics.get(topic).ok_or(Refused::UnknownTopic)?;
        let bytes = self.check(source, topic, None, &payload);
        let mut state = self.state();
        let bytes = self.counted(&mut state, source, generation, topic, bytes)?;
        let responder = match topic.subscribers.first() {
            Some(responder) if topic.kind == Kind::Request => responder.clone(),
            _ => return Err(Refused::NotAllowed),
        };
        let now = Instant::now();
        state.pending.retain(|_, p| p.deadline > now);
        if state
            .pending
            .values()
            .filter(|p| p.caller == source)
            .count()
            >= PENDING
        {
            return Err(Refused::NotTaken(Admission::Full));
        }
        let mut message = self.message(
            &mut state,
            source,
            generation,
            topic,
            payload,
            Some(timeout),
            bytes,
        );
        let number = message.sequence;
        message.request = Some(number);
        match self.put(&mut state, topic, None, &message).pop() {
            Some((_, Admission::Accepted)) => {}
            Some((_, refused)) => return Err(Refused::NotTaken(refused)),
            None => return Err(Refused::NotTaken(Admission::Unavailable)),
        }
        state.pending.insert(
            number,
            Pending {
                caller: source.to_string(),
                generation,
                id,
                responder,
                topic: topic.name.clone(),
                deadline: now + timeout,
            },
        );
        drop(state);
        self.mail.notify_all();
        Ok(())
    }

    /// The answer of `responder` to request `number`: the value, or why it failed.
    pub fn respond(
        &self,
        responder: &str,
        generation: u32,
        number: u64,
        answer: Result<Value, String>,
    ) -> Result<(), Refused> {
        let mut state = self.state();
        if state.nodes.get(responder).and_then(|m| m.generation) != Some(generation) {
            return Err(Refused::StaleGeneration);
        }
        match state.pending.get(&number) {
            Some(p) if p.responder == responder && p.deadline > Instant::now() => {}
            _ => return Err(Refused::NoRequest),
        }
        let Some(request) = state.pending.remove(&number) else {
            return Err(Refused::NoRequest);
        };
        let schema = self
            .topics
            .get(&request.topic)
            .and_then(|t| t.reply.as_ref());
        let checked =
            answer.map(
                |value| match mvf_graph::values::validate(schema, &value, &request.topic) {
                    Ok(()) => Ok(value),
                    Err(why) => Err(why),
                },
            );
        let (body, refused) = match checked {
            Ok(Ok(value)) => (serde_json::json!({"ok": true, "payload": value}), None),
            Ok(Err(why)) => {
                let body = serde_json::json!({"ok": false, "error": why.clone()});
                (body, Some(Refused::Schema(why)))
            }
            Err(why) => (serde_json::json!({"ok": false, "error": why}), None),
        };
        request.answer(&mut state.nodes, body);
        drop(state);
        self.mail.notify_all();
        refused.map_or(Ok(()), Err)
    }

    /// Tells `node` something about its publish number `id`.
    pub fn reply(&self, node: &str, generation: u32, id: u64, body: Value) {
        let mut state = self.state();
        if let Some(mailbox) = state.nodes.get_mut(node)
            && mailbox.generation == Some(generation)
        {
            mailbox.reply(Reply { id, body });
        }
        drop(state);
        self.mail.notify_all();
    }

    /// The next answer for `node`, waiting at most `timeout`.
    pub fn receive_reply(&self, node: &str, generation: u32, timeout: Duration) -> Option<Reply> {
        let until = Instant::now() + timeout;
        let mut state = self.state();
        loop {
            let mailbox = state.nodes.get_mut(node)?;
            if mailbox.generation != Some(generation) {
                return None;
            }
            if let Some(reply) = mailbox.replies.pop_front() {
                return Some(reply);
            }
            let left = until.checked_duration_since(Instant::now())?;
            state = self
                .mail
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// The handler of `node` finished a message of `topic`.
    pub fn delivered(&self, node: &str, topic: &str) {
        count(&mut self.state().counts, topic, node).delivered += 1;
    }

    /// Every topic and node that has done something, ordered by both.
    pub fn counts(&self) -> Vec<Count> {
        self.state().counts.values().cloned().collect()
    }

    fn check(
        &self,
        source: &str,
        topic: &Topic,
        target: Option<&str>,
        payload: &Value,
    ) -> Result<usize, Refused> {
        if !topic.publishers.contains(source)
            || target.is_some_and(|t| !topic.subscribers.contains(t))
        {
            return Err(Refused::NotAllowed);
        }
        if topic.kind == Kind::Command && target.is_none() {
            return Err(Refused::NoTarget);
        }
        mvf_graph::values::validate(Some(&topic.schema), payload, &topic.name)
            .map_err(Refused::Schema)?;
        Ok(payload.to_string().len())
    }

    /// Counts a publish as taken or refused.
    fn counted(
        &self,
        state: &mut State,
        source: &str,
        generation: u32,
        topic: &Topic,
        checked: Result<usize, Refused>,
    ) -> Result<usize, Refused> {
        let checked = checked.and_then(|bytes| {
            if state.nodes.get(source).and_then(|m| m.generation) == Some(generation) {
                Ok(bytes)
            } else {
                Err(Refused::StaleGeneration)
            }
        });
        let count = count(&mut state.counts, &topic.name, source);
        match &checked {
            Ok(_) => count.published += 1,
            Err(_) => count.refused += 1,
        }
        checked
    }

    #[allow(clippy::too_many_arguments)]
    fn message(
        &self,
        state: &mut State,
        source: &str,
        generation: u32,
        topic: &Topic,
        payload: Value,
        ttl: Option<Duration>,
        bytes: usize,
    ) -> Message {
        state.sequence += 1;
        let now = Instant::now();
        Message {
            topic: topic.name.clone(),
            source: source.to_string(),
            generation,
            sequence: state.sequence,
            payload: Arc::new(payload),
            published: now,
            request: None,
            expires: ttl.map(|t| now + t),
            bytes,
        }
    }

    fn put(
        &self,
        state: &mut State,
        topic: &Topic,
        target: Option<&str>,
        message: &Message,
    ) -> Vec<(String, Admission)> {
        let State { nodes, counts, .. } = state;
        topic
            .subscribers
            .iter()
            .filter(|s| target.is_none_or(|t| t == s.as_str()))
            .map(|subscriber| {
                let mut dropped = Vec::new();
                let admission = nodes
                    .get_mut(subscriber)
                    .map_or(Admission::Unavailable, |m| {
                        m.put(message.clone(), topic, self.limits, &mut dropped)
                    });
                for old in dropped {
                    count(counts, &old, subscriber).dropped += 1;
                }
                match admission {
                    Admission::Accepted => {}
                    Admission::Full => count(counts, &topic.name, subscriber).refused += 1,
                    Admission::Unavailable => count(counts, &topic.name, subscriber).dropped += 1,
                }
                (subscriber.clone(), admission)
            })
            .collect()
    }

    /// Acts on what a node wrote on its event channel: publishes it, asks (`request`), answers
    /// (`respond`), and tells the node what became of it when it wants to hear (`ack`). Returns
    /// the line for the node's log and the subscribers whose mailbox was full, or why nothing
    /// happened.
    pub fn take_line(
        &self,
        node: &str,
        generation: u32,
        message: &str,
    ) -> Result<(String, Vec<String>), String> {
        let mut sent: Value =
            serde_json::from_str(message).map_err(|_| "an event that is not JSON")?;
        let payload = sent["payload"].take();
        if let Some(number) = sent["respond"].as_u64() {
            let answer = match sent["error"].as_str() {
                Some(why) => Err(why.to_string()),
                None => Ok(payload),
            };
            let text = match &answer {
                Ok(value) => format!("reply {value}"),
                Err(why) => format!("reply failed: {why}"),
            };
            return match self.respond(node, generation, number, answer) {
                Ok(()) => Ok((text, Vec::new())),
                Err(refused) => Err(format!("reply refused: {refused:?}")),
            };
        }
        let topic = sent["topic"].as_str().ok_or("an event without a topic")?;
        let refused = |refused| format!("event `{topic}` refused: {refused:?}");
        if let Some(id) = sent["request"].as_u64() {
            let timeout = sent["timeoutMs"].as_u64().unwrap_or(1000).clamp(1, 600_000);
            let timeout = Duration::from_millis(timeout);
            let text = format!("{topic}? {payload}");
            return match self.request(node, generation, topic, payload, timeout, id) {
                Ok(()) => Ok((text, Vec::new())),
                Err(why) => {
                    let message = refused(why);
                    let body = json!({"ok": false, "error": message});
                    self.reply(node, generation, id, body);
                    Err(message)
                }
            };
        }
        let ack = sent["ack"].as_u64();
        let text = format!("{topic} {payload}");
        match self.publish(node, generation, topic, None, payload, None) {
            Ok(outcomes) => {
                if let Some(id) = ack {
                    let outcomes: serde_json::Map<String, Value> = outcomes
                        .iter()
                        .map(|(subscriber, admission)| {
                            let admission = match admission {
                                Admission::Accepted => "accepted",
                                Admission::Full => "full",
                                Admission::Unavailable => "unavailable",
                            };
                            (subscriber.clone(), admission.into())
                        })
                        .collect();
                    let body = json!({"ok": true, "outcomes": outcomes});
                    self.reply(node, generation, id, body);
                }
                let full = outcomes
                    .into_iter()
                    .filter_map(|(subscriber, a)| (a == Admission::Full).then_some(subscriber))
                    .collect();
                Ok((text, full))
            }
            Err(why) => {
                let message = refused(why);
                if let Some(id) = ack {
                    let body = json!({"ok": false, "error": message});
                    self.reply(node, generation, id, body);
                }
                Err(message)
            }
        }
    }

    /// The next message for `node`, waiting at most `timeout`. `None` when none came, or `node` is
    /// no longer attached with this generation.
    pub fn receive(&self, node: &str, generation: u32, timeout: Duration) -> Option<Message> {
        let until = Instant::now() + timeout;
        let mut state = self.state();
        loop {
            let State { nodes, counts, .. } = &mut *state;
            let mailbox = nodes.get_mut(node)?;
            if mailbox.generation != Some(generation) {
                return None;
            }
            while let Some(message) = mailbox.remove(0) {
                if message.expires.is_some_and(|at| at <= Instant::now()) {
                    mailbox.stats.expired += 1;
                    count(counts, &message.topic, node).dropped += 1;
                    continue;
                }
                return Some(message);
            }
            let left = until.checked_duration_since(Instant::now())?;
            state = self
                .mail
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// The counters of `node`'s mailbox.
    pub fn stats(&self, node: &str) -> Stats {
        self.state()
            .nodes
            .get(node)
            .map_or_else(Stats::default, |m| Stats {
                depth: m.queue.len(),
                ..m.stats
            })
    }
}
