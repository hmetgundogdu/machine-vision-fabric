//! What the router promises (ADR-0011).

use std::sync::Arc;
use std::time::Duration;

use mvf_events::*;
use serde_json::json;

const NOW: Duration = Duration::ZERO;

fn topic(name: &str, kind: Kind, publishers: &[&str], subscribers: &[&str]) -> Topic {
    Topic {
        name: name.into(),
        kind,
        schema: json!({"type": "object", "required": ["n"], "properties": {"n": {"type": "integer"}}}),
        publishers: publishers.iter().map(|s| s.to_string()).collect(),
        subscribers: subscribers.iter().map(|s| s.to_string()).collect(),
        reply: None,
        overflow: Overflow::Reject,
    }
}

fn router(topics: Vec<Topic>) -> Router {
    Router::new(
        topics,
        Limits {
            messages: 2,
            bytes: 1024,
        },
    )
    .expect("topics")
}

fn n(message: Option<Message>) -> Option<i64> {
    message.and_then(|m| m.payload["n"].as_i64())
}

#[test]
fn only_declared_typed_messages_from_the_current_generation_pass() {
    let r = router(vec![topic("alarm.reset", Kind::Command, &["ui"], &["plc"])]);
    r.attach("ui", 2);
    r.attach("plc", 1);
    let send = |source, generation, topic, target, payload| {
        r.publish(source, generation, topic, target, payload, None)
    };
    let plc = Some("plc");
    let good = json!({"n": 1});
    assert_eq!(
        send("ui", 2, "other", plc, good.clone()),
        Err(Refused::UnknownTopic)
    );
    assert_eq!(
        send("plc", 1, "alarm.reset", plc, good.clone()),
        Err(Refused::NotAllowed)
    );
    assert_eq!(
        send("ui", 2, "alarm.reset", Some("ui"), good.clone()),
        Err(Refused::NotAllowed)
    );
    assert_eq!(
        send("ui", 2, "alarm.reset", None, good.clone()),
        Err(Refused::NoTarget)
    );
    assert_eq!(
        send("ui", 1, "alarm.reset", plc, good.clone()),
        Err(Refused::StaleGeneration)
    );
    assert!(matches!(
        send("ui", 2, "alarm.reset", plc, json!({"n": "one"})),
        Err(Refused::Schema(_))
    ));
    assert_eq!(r.stats("plc").accepted, 0);
    assert_eq!(
        send("ui", 2, "alarm.reset", plc, good),
        Ok(vec![("plc".into(), Admission::Accepted)])
    );
    assert_eq!(n(r.receive("plc", 1, NOW)), Some(1));
    assert_eq!(n(r.receive("plc", 1, NOW)), None);
}

#[test]
fn a_slow_or_absent_subscriber_affects_only_itself() {
    let r = router(vec![topic(
        "part.done",
        Kind::Event,
        &["inspect"],
        &["gone", "slow", "store"],
    )]);
    for node in ["inspect", "slow", "store"] {
        r.attach(node, 1);
    }
    for i in 0..3 {
        let outcome = r.publish("inspect", 1, "part.done", None, json!({"n": i}), None);
        let slow = if i < 2 {
            Admission::Accepted
        } else {
            Admission::Full
        };
        assert_eq!(
            outcome,
            Ok(vec![
                ("gone".into(), Admission::Unavailable),
                ("slow".into(), slow),
                ("store".into(), Admission::Accepted),
            ])
        );
        assert_eq!(n(r.receive("store", 1, NOW)), Some(i), "in order");
    }
    let stats = r.stats("slow");
    assert_eq!((stats.depth, stats.high_water, stats.rejected), (2, 2, 1));
}

#[test]
fn a_best_effort_topic_drops_its_oldest() {
    let mut t = topic("telemetry", Kind::Event, &["a"], &["b"]);
    t.overflow = Overflow::DropOldest;
    let r = router(vec![t]);
    r.attach("a", 1);
    r.attach("b", 1);
    for i in 0..5 {
        r.publish("a", 1, "telemetry", None, json!({"n": i}), None)
            .expect("publish");
    }
    assert_eq!(n(r.receive("b", 1, NOW)), Some(3));
    assert_eq!(n(r.receive("b", 1, NOW)), Some(4));
    assert_eq!(r.stats("b").dropped, 3);
}

#[test]
fn state_is_the_latest_value_also_for_a_late_or_restarted_subscriber() {
    let r = router(vec![topic(
        "alarm.state",
        Kind::State,
        &["preview"],
        &["plc"],
    )]);
    r.attach("preview", 1);
    for i in 0..3 {
        let outcome = r.publish("preview", 1, "alarm.state", None, json!({"n": i}), None);
        assert_eq!(outcome, Ok(vec![("plc".into(), Admission::Unavailable)]));
    }
    r.attach("plc", 1);
    assert_eq!(n(r.receive("plc", 1, NOW)), Some(2), "snapshot on attach");
    for i in 3..6 {
        r.publish("preview", 1, "alarm.state", None, json!({"n": i}), None)
            .expect("publish");
    }
    assert_eq!(r.stats("plc").depth, 1, "only the newest waits");
    r.detach("plc");
    r.attach("plc", 2);
    assert_eq!(
        n(r.receive("plc", 1, NOW)),
        None,
        "the old generation reads nothing"
    );
    assert_eq!(n(r.receive("plc", 2, NOW)), Some(5));
}

#[test]
fn an_expired_message_is_counted_not_delivered() {
    let r = router(vec![topic("e", Kind::Event, &["a"], &["b"])]);
    r.attach("a", 1);
    r.attach("b", 1);
    r.publish("a", 1, "e", None, json!({"n": 1}), Some(Duration::ZERO))
        .expect("publish");
    assert_eq!(n(r.receive("b", 1, NOW)), None);
    assert_eq!(r.stats("b").expired, 1);
}

#[test]
fn a_waiting_receiver_is_woken() {
    let r = Arc::new(router(vec![topic("e", Kind::Event, &["a"], &["b"])]));
    r.attach("a", 1);
    r.attach("b", 1);
    let waiting = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || n(r.receive("b", 1, Duration::from_secs(10))))
    };
    r.publish("a", 1, "e", None, json!({"n": 7}), None)
        .expect("publish");
    assert_eq!(waiting.join().expect("thread"), Some(7));
}

#[test]
fn mistakes_in_the_declaration_are_refused_at_load() {
    let two = topic("s", Kind::State, &["a", "b"], &[]);
    let mut lossy = topic("c", Kind::Command, &["a"], &["b"]);
    lossy.overflow = Overflow::DropOldest;
    for bad in [two, lossy, topic("No Good", Kind::Event, &["a"], &["b"])] {
        assert!(Router::new(vec![bad], Limits::default()).is_err());
    }
}

#[test]
fn counts_say_what_each_node_did_with_each_topic() {
    let r = router(vec![topic(
        "part.seen",
        Kind::Event,
        &["cam"],
        &["ui", "log"],
    )]);
    r.attach("cam", 1);
    r.attach("ui", 1);
    for n in 0..3 {
        r.publish("cam", 1, "part.seen", None, json!({"n": n}), None)
            .expect("published");
    }
    assert!(
        r.publish("cam", 1, "part.seen", None, json!({}), None)
            .is_err()
    );
    assert_eq!(n(r.receive("ui", 1, NOW)), Some(0));
    r.delivered("ui", "part.seen");
    r.detach("ui");
    let counts = r.counts();
    let of = |node: &str| {
        counts
            .iter()
            .find(|c| c.node == node)
            .map(|c| (c.published, c.delivered, c.refused, c.dropped))
    };
    assert_eq!(of("cam"), Some((3, 0, 1, 0)));
    // One handled, one refused by the full mailbox, one left when it stopped.
    assert_eq!(of("ui"), Some((0, 1, 1, 1)));
    // It never ran: every message is lost.
    assert_eq!(of("log"), Some((0, 0, 0, 3)));
}

#[test]
fn a_request_is_answered_once_by_its_one_subscriber() {
    let mut asked = topic("recipe.get", Kind::Request, &["ui"], &["store"]);
    asked.reply = Some(json!({"type": "string"}));
    let r = router(vec![asked]);
    r.attach("ui", 1);
    let ask = |id, n| {
        r.request(
            "ui",
            1,
            "recipe.get",
            json!({"n": n}),
            Duration::from_secs(5),
            id,
        )
    };
    assert_eq!(
        ask(1, 1),
        Err(Refused::NotTaken(Admission::Unavailable)),
        "nobody to ask"
    );
    r.attach("store", 1);
    ask(2, 2).expect("asked");
    let message = r.receive("store", 1, NOW).expect("mail");
    let number = message.request.expect("a request");
    assert_eq!(
        r.respond("ui", 1, number, Ok(json!("x"))),
        Err(Refused::NoRequest),
        "not the one asked"
    );
    r.respond("store", 1, number, Ok(json!("M8")))
        .expect("answered");
    assert_eq!(
        r.respond("store", 1, number, Ok(json!("M8"))),
        Err(Refused::NoRequest)
    );
    let reply = r.receive_reply("ui", 1, NOW).expect("reply");
    assert_eq!((reply.id, reply.body["payload"].as_str()), (2, Some("M8")));

    // A reply that does not fit is an error for the caller, not a value.
    ask(3, 3).expect("asked");
    let number = r
        .receive("store", 1, NOW)
        .and_then(|m| m.request)
        .expect("request");
    assert!(matches!(
        r.respond("store", 1, number, Ok(json!(7))),
        Err(Refused::Schema(_))
    ));
    assert_eq!(
        r.receive_reply("ui", 1, NOW).expect("reply").body["ok"],
        false
    );

    // The one asked stops: the caller hears it at once.
    ask(4, 4).expect("asked");
    r.detach("store");
    let reply = r.receive_reply("ui", 1, NOW).expect("reply");
    assert_eq!((reply.id, &reply.body["ok"]), (4, &json!(false)));
}
