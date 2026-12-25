//! Typed event fabric (#21, ADR-0011): declared topics routed between the nodes of one runtime.
//!
//! Publishing never blocks on a subscriber: a message is put in each subscriber's bounded mailbox
//! or refused, and the publisher is told which. Delivery is at most once, in order per publisher
//! and topic. A `state` topic keeps its latest value, hands it to a subscriber when it attaches and
//! keeps only the newest one waiting.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use mvf_contract::validate::is_valid_id;
use serde_json::Value;

/// What a topic carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Something happened.
    Event,
    /// A request to act, sent to one node.
    Command,
    /// The latest value of something, with one writer.
    State,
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

#[derive(Debug, Default)]
struct Mailbox {
    generation: Option<u32>,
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

    fn put(&mut self, message: Message, topic: &Topic, limits: Limits) -> Admission {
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
            self.remove(at);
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
        let State { nodes, latest, .. } = &mut *state;
        let mailbox = nodes.entry(node.to_string()).or_default();
        mailbox.stats.dropped += mailbox.queue.len() as u64;
        mailbox.queue.clear();
        mailbox.bytes = 0;
        mailbox.generation = Some(generation);
        for (name, message) in latest.iter() {
            if let Some(topic) = self.topics.get(name)
                && topic.subscribers.contains(node)
            {
                mailbox.put(message.clone(), topic, self.limits);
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

    /// A node stopped or died. What it had not read is lost and counted.
    pub fn detach(&self, node: &str) {
        if let Some(mailbox) = self.state().nodes.get_mut(node) {
            mailbox.stats.dropped += mailbox.queue.len() as u64;
            mailbox.queue.clear();
            mailbox.bytes = 0;
            mailbox.generation = None;
        }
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
        if !topic.publishers.contains(source)
            || target.is_some_and(|t| !topic.subscribers.contains(t))
        {
            return Err(Refused::NotAllowed);
        }
        if topic.kind == Kind::Command && target.is_none() {
            return Err(Refused::NoTarget);
        }
        mvf_graph::values::validate(Some(&topic.schema), &payload, &topic.name)
            .map_err(Refused::Schema)?;
        let bytes = payload.to_string().len();

        let mut state = self.state();
        if state.nodes.get(source).and_then(|m| m.generation) != Some(generation) {
            return Err(Refused::StaleGeneration);
        }
        state.sequence += 1;
        let now = Instant::now();
        let message = Message {
            topic: topic.name.clone(),
            source: source.to_string(),
            generation,
            sequence: state.sequence,
            payload: Arc::new(payload),
            published: now,
            expires: ttl.map(|t| now + t),
            bytes,
        };
        if topic.kind == Kind::State {
            state.latest.insert(topic.name.clone(), message.clone());
        }
        let outcomes = topic
            .subscribers
            .iter()
            .filter(|s| target.is_none_or(|t| t == s.as_str()))
            .map(|subscriber| {
                let admission = state
                    .nodes
                    .get_mut(subscriber)
                    .map_or(Admission::Unavailable, |m| {
                        m.put(message.clone(), topic, self.limits)
                    });
                (subscriber.clone(), admission)
            })
            .collect();
        drop(state);
        self.mail.notify_all();
        Ok(outcomes)
    }

    /// The next message for `node`, waiting at most `timeout`. `None` when none came, or `node` is
    /// no longer attached with this generation.
    pub fn receive(&self, node: &str, generation: u32, timeout: Duration) -> Option<Message> {
        let until = Instant::now() + timeout;
        let mut state = self.state();
        loop {
            let mailbox = state.nodes.get_mut(node)?;
            if mailbox.generation != Some(generation) {
                return None;
            }
            while let Some(message) = mailbox.remove(0) {
                if message.expires.is_some_and(|at| at <= Instant::now()) {
                    mailbox.stats.expired += 1;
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
