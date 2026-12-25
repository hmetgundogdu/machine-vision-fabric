//! Events a node publishes (#21, ADR-0011). A node writes them on its log channel, which the host
//! reads all the time, so a node that runs by itself is heard between cycles and no cycle waits.
//! The router checks topic, publisher and schema; what it takes goes into each subscriber's
//! mailbox (the worker backend delivers it) and becomes an `event` log line.

use std::sync::Arc;

use mvf_engine::LogEvent;
use mvf_events::{Admission, Limits, Router, Topic};
use serde_json::Value;

#[derive(Debug)]
pub struct Events {
    router: Arc<Router>,
}

impl Events {
    pub fn new(topics: Vec<Topic>) -> Result<Self, String> {
        Ok(Self {
            router: Arc::new(Router::new(topics, Limits::default())?),
        })
    }

    /// The router, for the backend that attaches nodes and delivers to them.
    pub fn router(&self) -> Arc<Router> {
        Arc::clone(&self.router)
    }

    /// An `event` line as it goes on: the topic and payload, or a warning that says why it was
    /// refused. Other lines pass unchanged.
    pub fn admit(&self, mut line: LogEvent) -> LogEvent {
        if line.level != "event" {
            return line;
        }
        match self.publish(&line.node, line.generation, &line.message) {
            Ok((message, full)) if full.is_empty() => line.message = message,
            // Overflow is never silent: the publisher's log says who missed it.
            Ok((message, full)) => {
                line.level = "warn".into();
                line.message = format!("{message} (mailbox full: {})", full.join(", "));
            }
            Err(why) => {
                line.level = "warn".into();
                line.message = why;
            }
        }
        line
    }

    fn publish(
        &self,
        node: &str,
        generation: u64,
        message: &str,
    ) -> Result<(String, Vec<String>), String> {
        let sent: Value = serde_json::from_str(message).map_err(|_| "an event that is not JSON")?;
        let topic = sent["topic"].as_str().ok_or("an event without a topic")?;
        let payload = sent["payload"].clone();
        let generation = u32::try_from(generation).unwrap_or(u32::MAX);
        let outcomes = self
            .router
            .publish(node, generation, topic, None, payload.clone(), None)
            .map_err(|refused| format!("event `{topic}` refused: {refused:?}"))?;
        let full = outcomes
            .into_iter()
            .filter_map(|(subscriber, a)| (a == Admission::Full).then_some(subscriber))
            .collect();
        Ok((format!("{topic} {payload}"), full))
    }
}

#[cfg(test)]
mod tests {
    use mvf_events::{Kind, Overflow};
    use serde_json::json;

    use super::*;

    fn line(node: &str, message: &str) -> LogEvent {
        LogEvent {
            node: node.into(),
            generation: 1,
            level: "event".into(),
            message: message.into(),
        }
    }

    #[test]
    fn only_a_declared_publisher_with_a_fitting_payload_gets_through() {
        let events = Events::new(vec![Topic {
            name: "door.open".into(),
            kind: Kind::State,
            schema: json!({"type": "boolean"}),
            publishers: ["door".to_string()].into(),
            subscribers: Default::default(),
            overflow: Overflow::default(),
        }])
        .expect("topics");
        events.router().attach("door", 1);
        let sent = r#"{"topic": "door.open", "payload": true}"#;
        let taken = events.admit(line("door", sent));
        assert_eq!(
            (taken.level.as_str(), taken.message.as_str()),
            ("event", "door.open true")
        );
        assert_eq!(events.admit(line("other", sent)).level, "warn");
        let wrong = r#"{"topic": "door.open", "payload": "yes"}"#;
        assert_eq!(events.admit(line("door", wrong)).level, "warn");
        assert_eq!(events.admit(line("door", "nonsense")).level, "warn");
    }
}
