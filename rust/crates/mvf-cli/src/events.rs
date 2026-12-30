//! Events a node publishes (#21, ADR-0011). A node writes them on its log channel, which the host
//! reads all the time, so a node that runs by itself is heard between cycles and no cycle waits.
//! The router checks topic, publisher and schema; what it takes goes into each subscriber's
//! mailbox (the worker backend delivers it) and becomes an `event` log line.

use std::sync::Arc;

use mvf_engine::LogEvent;
use mvf_events::{Limits, Router, Topic};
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
    /// refused. Other lines pass unchanged. A line may also ask something (`request`), answer
    /// (`respond`) or want to hear what became of it (`ack`).
    pub fn admit(&self, mut line: LogEvent) -> LogEvent {
        if line.level != "event" {
            return line;
        }
        let generation = u32::try_from(line.generation).unwrap_or(u32::MAX);
        match self.router.take_line(&line.node, generation, &line.message) {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use mvf_events::{Kind, Overflow};
    use serde_json::json;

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
            reply: None,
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

    #[test]
    fn a_publisher_that_asks_hears_what_became_of_it() {
        let events = Events::new(vec![Topic {
            name: "part.seen".into(),
            kind: Kind::Event,
            schema: json!({"type": "object"}),
            publishers: ["cam".to_string()].into(),
            subscribers: ["ui".to_string()].into(),
            reply: None,
            overflow: Overflow::default(),
        }])
        .expect("topics");
        let router = events.router();
        router.attach("cam", 1);
        events.admit(line(
            "cam",
            r#"{"topic": "part.seen", "payload": {}, "ack": 4}"#,
        ));
        let reply = router.receive_reply("cam", 1, Duration::ZERO).expect("ack");
        assert_eq!(reply.id, 4);
        assert_eq!(reply.body["outcomes"]["ui"], "unavailable");
        events.admit(line(
            "cam",
            r#"{"topic": "part.seen", "payload": 3, "ack": 5}"#,
        ));
        let reply = router.receive_reply("cam", 1, Duration::ZERO).expect("ack");
        assert_eq!((reply.id, &reply.body["ok"]), (5, &json!(false)));
    }
}
