//! The whole path: a real engine, its local endpoint, the gateway, and viewers on every transport.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mvf_egress::ws::Admission;
use mvf_egress::{Gateway, GatewayConfig, Pki, TlsIdentity, Url, Viewer};
use mvf_engine::builtins::SyntheticSource;
use mvf_engine::*;
use mvf_graph::build_graph;
use mvf_management::egress::wire::{Decoded, Header, Record, decode};
use mvf_management::{
    EgressConfig, EgressHub, EgressStats, EgressTap, Feed, FeedConfig, Role, RuntimeInfo, Server,
    ServerOptions, Tap, Tee, Topology,
};
use mvf_remote::{AccessList, pki};

const SECRET: &str = "s3cret-at-10.9.8.7";
const SILENCE: Duration = Duration::from_secs(10);

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mvfe-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    dir
}

struct Line {
    dir: PathBuf,
    size: u64,
    interval_ms: u64,
    pass: &'static str,
    published: Vec<String>,
    pipelined: bool,
}

impl Line {
    fn new(name: &str, published: &[&str]) -> Self {
        Self {
            dir: temp(name),
            size: 8,
            interval_ms: 5,
            pass: "builtin: passthrough",
            published: published.iter().map(|s| s.to_string()).collect(),
            pipelined: false,
        }
    }

    /// Starts a run on its own thread, registered under the line's directory.
    fn start(&self) -> Run {
        let text = format!(
            "apiVersion: mvf.dev/v1alpha1\nkind: Pipeline\nmetadata: {{ name: egress }}\nspec:\n  execution:\n    policy: legacy-native\n  nodes:\n    - {{ id: cam, builtin: synthetic-source, config: {{ width: {0}, height: {0}, channels: 3, frames: 1000000, intervalMs: {1}, seed: 424242, arena: true }} }}\n    - {{ id: pass, {2} }}\n    - {{ id: count, builtin: counter }}\n    - {{ id: sink, builtin: record }}\n    - {{ id: secret, primitive: value, config: {{ type: string, literal: {SECRET} }} }}\n  edges:\n    data:\n      - {{ from: cam.frame, to: pass.frame }}\n      - {{ from: cam.frame, to: count.frame }}\n      - {{ from: pass.frame, to: sink.frame }}\n      - {{ from: count.count, to: sink.json }}\n",
            self.size, self.interval_ms, self.pass
        );
        let graph = build_graph(&text, &HostResolver::new(&self.dir)).expect("graph");
        let services = HostServices::default();
        let mut engine = Engine::build(graph, &default_backends(), &services).expect("build");
        let info = RuntimeInfo {
            pipeline: "egress".into(),
            version: "test".into(),
            mode: "serial".into(),
        };
        let feed = Feed::new(info, FeedConfig::default());
        feed.set_topology(&Topology::of(engine.graph(), &[]));
        let hub = EgressHub::start(EgressConfig {
            payload_nodes: self.published.clone(),
            ..EgressConfig::default()
        })
        .expect("hub");
        let mut egress = EgressTap::new(hub.clone(), engine.graph());
        feed.enable_egress(hub.clone());
        let server = Server::start(
            feed.clone(),
            ServerOptions {
                dir: Some(self.dir.join("run")),
                ..ServerOptions::default()
            },
        )
        .expect("server");
        let endpoint = server.endpoint().to_string();
        let cancel = CancellationToken::new();
        let options = RunOptions {
            cancel: cancel.clone(),
            pipelined: self.pipelined,
            ..RunOptions::default()
        };
        let mine = hub.clone();
        let thread = std::thread::spawn(move || {
            let mut tap = Tap::new(feed, engine.graph().nodes.iter().map(|n| n.id.clone()));
            let report = engine.run(&options, &mut Tee::new(&mut tap, &mut egress));
            tap.finish(&report);
            egress.finish(&report);
            mine.drain(Duration::from_secs(2));
            drop(server);
            report
        });
        Run {
            endpoint,
            hub,
            services,
            cancel,
            thread: Some(thread),
        }
    }
}

struct Run {
    endpoint: String,
    hub: Arc<EgressHub>,
    services: HostServices,
    cancel: CancellationToken,
    thread: Option<JoinHandle<RunReport>>,
}

impl Run {
    fn stop(mut self) -> (RunReport, EgressStats) {
        self.cancel.cancel();
        let report = self
            .thread
            .take()
            .expect("running")
            .join()
            .expect("the run must not panic");
        // The encoder may give its last frame back a moment after the engine wrote its report.
        until("every arena slot comes back", || {
            self.services
                .arena_if_created()
                .is_none_or(|a| a.in_use() == 0)
        });
        (report, self.hub.stats())
    }

    fn gateway(&self, listen: &[&str]) -> Gateway {
        self.gateway_with(listen, GatewayConfig::default())
    }

    fn gateway_with(&self, listen: &[&str], config: GatewayConfig) -> Gateway {
        Gateway::start(GatewayConfig {
            listen: listen.iter().map(|u| u.parse().expect("url")).collect(),
            endpoint: Some(self.endpoint.clone()),
            ..config
        })
        .expect("gateway")
    }
}

fn watch(url: &Url, tls: Option<&TlsIdentity>) -> Viewer {
    Viewer::connect(url, tls, None, SILENCE).expect("connect")
}

fn header(d: &Decoded) -> &Header {
    match d {
        Decoded::Cycle { header, .. }
        | Decoded::Node { header, .. }
        | Decoded::Topology { header, .. } => header,
    }
}

fn read(r: &Record) -> Decoded {
    decode(r.body()).expect("a valid record")
}

/// Waits for `f`, which must happen soon.
fn until(what: &str, f: impl Fn() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < SILENCE, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn certificates(dir: &Path) -> PathBuf {
    let dir = dir.join("pki");
    pki::init(&dir, &["localhost".into(), "127.0.0.1".into()]).expect("init");
    let (from, to) = pki::validity(2);
    pki::issue(&dir, "pia", Some(Role::Previewer), from, to).expect("pia");
    pki::issue(&dir, "omar", Some(Role::Observer), from, to).expect("omar");
    pki::issue(&dir, "nobody", None, from, to).expect("nobody");
    dir
}

fn identity(dir: &Path, who: Option<&str>) -> TlsIdentity {
    let file = |w: &str, ext: &str| dir.join(format!("clients/{w}.{ext}"));
    TlsIdentity {
        ca: dir.join("ca.pem"),
        certificate: who.map(|w| (file(w, "pem"), file(w, "key"))),
    }
}

/// The same bytes on tcp, ws, tcps and wss; the pixels the camera made; and never a config value.
#[test]
fn every_transport_carries_the_same_records_and_no_config() {
    let line = Line::new("same", &["cam", "count"]);
    let certs = certificates(&line.dir);
    let run = line.start();
    let gateway = run.gateway_with(
        &[
            "tcp://127.0.0.1:0",
            "ws://127.0.0.1:0",
            "tcps://127.0.0.1:0",
            "wss://127.0.0.1:0",
        ],
        GatewayConfig {
            pki: Some(Pki {
                dir: certs.clone(),
                anonymous: false,
            }),
            ..GatewayConfig::default()
        },
    );
    let pia = identity(&certs, Some("pia"));
    let viewers: Vec<Viewer> = gateway
        .urls()
        .iter()
        .map(|u| watch(u, Some(&pia)))
        .collect();
    until("all four are seated", || gateway.stats().admitted == 4);
    let from = run.hub.stats().published as u32;
    let streams: Vec<Vec<Record>> = viewers
        .into_iter()
        .map(|v| {
            std::thread::spawn(move || {
                v.map(|r| r.expect("record"))
                    .take_while(|r| header(&read(r)).seq < from + 400)
                    .collect::<Vec<_>>()
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|t| t.join().expect("viewer"))
        .collect();
    let (report, stats) = run.stop();
    assert_eq!(report.end, EndReason::Cancelled);
    assert_eq!(stats.dropped, 0, "{stats:?}");

    let common = |s: &[Record]| -> BTreeMap<u32, Record> {
        s.iter()
            .map(|r| (header(&read(r)).seq, r.clone()))
            .filter(|(seq, _)| *seq >= from)
            .collect()
    };
    let first = common(&streams[0]);
    assert!(first.len() >= 400, "{}", first.len());
    assert!(
        first
            .keys()
            .zip(first.keys().skip(1))
            .all(|(a, b)| a + 1 == *b)
    );
    for s in &streams {
        assert!(s[0].is_topology(), "the graph comes first");
        assert_eq!(common(s), first, "the same bytes everywhere");
        for r in s {
            let text = String::from_utf8_lossy(r.framed()).into_owned();
            assert!(!text.contains(SECRET) && !text.contains("424242"));
        }
    }

    let Decoded::Topology { shape, .. } = read(&streams[0][0]) else {
        panic!("no topology");
    };
    let ids: Vec<_> = shape
        .nodes
        .iter()
        .map(|n| (n.id.as_str(), n.category.as_str(), n.kind.as_str()))
        .collect();
    assert_eq!(
        ids,
        [
            ("cam", "source", "runtime-builtin"),
            ("pass", "compute", "runtime-builtin"),
            ("count", "compute", "runtime-builtin"),
            ("sink", "sink", "runtime-builtin"),
            ("secret", "value", "embedded-primitive"),
        ]
    );
    assert_eq!(shape.edges.len(), 4);

    let mut seen = BTreeMap::new();
    let mut left_out = 0;
    for r in first.values() {
        match read(r) {
            Decoded::Node {
                header,
                node,
                port,
                bytes,
                payload,
                has_output,
                ..
            } => {
                *seen.entry(node.clone()).or_insert(0) += 1;
                match (node.as_str(), payload) {
                    ("cam", Some(p)) => {
                        assert_eq!((p.media, p.element, bytes), (2, 0, 192));
                        assert_eq!((port.as_str(), p.shape), ("frame", vec![8, 8, 3]));
                        let sequence = u64::from(header.cycle) + 1;
                        assert_eq!(p.bytes, SyntheticSource::pixels(424_242, sequence, 192));
                    }
                    ("count", Some(p)) => {
                        assert_eq!((p.media, port.as_str()), (3, "count"));
                        let v: serde_json::Value =
                            serde_json::from_slice(&p.bytes).expect("a JSON document");
                        assert_eq!(v["count"], header.cycle + 1);
                    }
                    // A machine too busy to encode leaves a picture out, and counts it.
                    ("cam", None) if bytes == 192 => left_out += 1,
                    ("pass" | "secret" | "sink", None) => assert_eq!(bytes, -1),
                    other => panic!("{other:?}: only the named nodes are published"),
                }
                assert_eq!(has_output, node != "sink");
            }
            Decoded::Cycle {
                header,
                total,
                accepted,
                this_accepted,
                ..
            } => {
                assert_eq!((total, this_accepted), (header.cycle + 1, true));
                assert_eq!(accepted, total);
            }
            Decoded::Topology { .. } => {}
        }
    }
    assert!(left_out <= stats.payloads_dropped, "{left_out} {stats:?}");
    assert!(left_out < seen["cam"] / 2, "{left_out} of {seen:?}");
    assert_eq!(seen.len(), 5, "every node's state: {seen:?}");
    let _ = std::fs::remove_dir_all(&line.dir);
}

/// A viewer that reads nothing loses records, by count, and nobody else notices.
#[test]
fn a_stuck_viewer_costs_the_line_and_the_others_nothing() {
    let mut line = Line::new("stuck", &["cam"]);
    (line.size, line.interval_ms) = (600, 4); // 1 MB per frame
    let run = line.start();
    let gateway = run.gateway(&["tcp://127.0.0.1:0", "ws://127.0.0.1:0"]);
    let alone = run.hub.stats();
    assert_eq!(alone.published, 1, "nothing but the graph without a viewer");
    // How fast this machine is with one good viewer: the measure for everything after.
    let mut good = watch(&gateway.urls()[0], None);
    let pace = |good: &mut Viewer, n: u32| {
        let (mut cycles, t0) = (0, Instant::now());
        while cycles < n {
            let d = read(&good.next().expect("open").expect("record"));
            cycles += u32::from(matches!(d, Decoded::Cycle { .. }));
        }
        t0.elapsed().as_secs_f64() * 1e3 / f64::from(n)
    };
    let normal = pace(&mut good, 100);
    let stuck: Vec<Viewer> = gateway.urls().iter().map(|u| watch(u, None)).collect();
    until("both are seated", || gateway.stats().admitted == 3);
    let t0 = Instant::now();
    while gateway.stats().dropped <= 200 {
        good.next().expect("open").expect("record");
        assert!(t0.elapsed() < 2 * SILENCE, "the stuck ones never overflow");
    }
    // Meanwhile the good one: whatever it misses, it misses because the runtime counted it.
    let (mut last, mut gaps, mut cycles) = (None, 0u64, 0u32);
    let before = run.hub.stats().dropped;
    let t0 = Instant::now();
    while cycles < 200 {
        let d = read(&good.next().expect("open").expect("record"));
        let seq = header(&d).seq;
        gaps += last.map_or(0, |l| u64::from(seq - l - 1));
        last = Some(seq);
        cycles += u32::from(matches!(d, Decoded::Cycle { .. }));
    }
    let per_cycle = t0.elapsed().as_secs_f64() * 1e3 / 200.0;
    let (report, stats) = run.stop();
    assert!(gaps <= stats.dropped - before, "{gaps} {stats:?}");
    // Waiting for a stuck viewer would take seconds, not a few times longer.
    assert!(
        per_cycle < 3.0 * normal + 10.0,
        "{per_cycle:.1} ms per cycle, {normal:.1} without the stuck viewers"
    );
    assert_eq!(report.end, EndReason::Cancelled);
    drop(stuck);
    let _ = std::fs::remove_dir_all(&line.dir);
}

/// The access list decides who gets in and who sees pictures.
#[test]
fn certificates_and_roles_decide_who_sees_what() {
    let line = Line::new("roles", &["cam"]);
    let certs = certificates(&line.dir);
    let run = line.start();
    let listen = ["wss://127.0.0.1:0", "tcps://127.0.0.1:0"];
    let config = |anonymous| GatewayConfig {
        pki: Some(Pki {
            dir: certs.clone(),
            anonymous,
        }),
        ..GatewayConfig::default()
    };
    let gateway = run.gateway_with(&listen, config(false));
    let payloads = |url: &Url, who: Option<&str>| -> Result<usize, String> {
        let v = Viewer::connect(url, Some(&identity(&certs, who)), None, SILENCE)?;
        let mut n = 0;
        let mut records = 0;
        for r in v.take(60) {
            let d = read(&r.map_err(|e| e.to_string())?);
            records += 1;
            n += usize::from(matches!(
                d,
                Decoded::Node {
                    payload: Some(_),
                    ..
                }
            ));
        }
        if records == 60 {
            Ok(n)
        } else {
            Err(format!("closed after {records}"))
        }
    };
    for url in gateway.urls() {
        assert!(payloads(url, Some("pia")).expect("previewer") > 5);
        assert_eq!(payloads(url, Some("omar")), Ok(0), "state only");
        assert!(payloads(url, Some("nobody")).is_err(), "not in the list");
        assert!(payloads(url, None).is_err(), "no certificate");
        let plain = Url {
            transport: mvf_egress::Transport {
                tls: false,
                ..url.transport
            },
            ..url.clone()
        };
        let r = Viewer::connect(&plain, None, None, SILENCE)
            .and_then(|mut v| v.next().ok_or("closed")?.map_err(|e| e.to_string()));
        assert!(r.is_err(), "no TLS, no records");
    }
    let refused = gateway.stats().refused;
    assert_eq!(refused, 6);

    let access = certs.join("access.json");
    let mut list = AccessList::load(&access).expect("list");
    assert_eq!(list.revoke("pia"), 1);
    list.save(&access).expect("save");
    assert!(
        payloads(&gateway.urls()[0], Some("pia")).is_err(),
        "revoked"
    );

    // Browsers: encrypted, but open to anyone who reaches it. That takes a flag of its own.
    let open = run.gateway_with(&listen, config(true));
    for url in open.urls() {
        assert!(payloads(url, None).expect("anonymous") > 5);
    }
    run.stop();
    let _ = std::fs::remove_dir_all(&line.dir);
}

/// Nothing leaves the machine in the clear, or listens at all, unless someone asked for it.
#[test]
fn exposure_must_be_asked_for() {
    let start = |listen: &str, allow_plaintext| {
        Gateway::start(GatewayConfig {
            listen: vec![listen.parse().expect("url")],
            endpoint: Some("nowhere".into()),
            allow_plaintext,
            ..GatewayConfig::default()
        })
    };
    for url in ["ws://0.0.0.0:0", "tcp://0.0.0.0:0", "ws://[::]:0"] {
        let e = start(url, false).expect_err("refused");
        assert!(e.contains("--allow-plaintext"), "{e}");
    }
    let e = start("wss://127.0.0.1:0", true).expect_err("no certificates");
    assert!(e.contains("--pki"), "{e}");
    let open = start("ws://0.0.0.0:0", true).expect("asked for");
    assert_ne!(open.urls()[0].port, 0);
    assert!(Gateway::start(GatewayConfig::default()).is_err());
}

/// A page from somewhere else cannot read the stream; a ping is answered.
#[test]
fn foreign_pages_are_refused_and_pings_answered() {
    let line = Line::new("origin", &[]);
    let run = line.start();
    let gateway = run.gateway_with(
        &["ws://127.0.0.1:0"],
        GatewayConfig {
            admission: Admission {
                origins: vec!["https://panel.example".into()],
                hosts: Vec::new(),
            },
            max_clients: 2,
            ..GatewayConfig::default()
        },
    );
    let url = &gateway.urls()[0];
    let open = |origin| Viewer::connect(url, None, Some(origin), SILENCE);
    let e = open("https://evil.example").expect_err("refused");
    assert!(e.contains("403") && e.contains("--allow-origin"), "{e}");
    let mut a = open("https://panel.example").expect("listed");
    let mut b = open("http://localhost:5173").expect("local page");
    a.ping(b"hello").expect("ping");
    for v in [&mut a, &mut b] {
        for _ in 0..100 {
            v.next()
                .expect("open")
                .expect("the stream goes on after a ping");
        }
    }
    assert!(open("https://panel.example").is_err(), "two seats only");
    drop(a);
    until("a seat is free", || gateway.stats().connected < 2);
    assert!(open("https://panel.example").is_ok());
    drop(gateway);
    // The viewer is told, not cut off.
    for r in b {
        r.expect("a clean close");
    }
    run.stop();
    let _ = std::fs::remove_dir_all(&line.dir);
}

/// The runtime restarts; the viewer stays connected and sees the new run, its graph first.
#[test]
fn viewers_outlive_a_restart_of_the_runtime() {
    let line = Line::new("restart", &["cam"]);
    let first = line.start();
    let gateway = Gateway::start(GatewayConfig {
        listen: vec!["ws://127.0.0.1:0".parse().expect("url")],
        runtime_dir: Some(line.dir.join("run")),
        ..GatewayConfig::default()
    })
    .expect("gateway");
    let mut v = watch(&gateway.urls()[0], None);
    let mut next = || read(&v.next().expect("still connected").expect("record"));
    let one = header(&next()).run;
    for _ in 0..50 {
        assert_eq!(header(&next()).run, one);
    }
    first.stop();
    let second = line.start();
    let two = loop {
        let d = next();
        if header(&d).run != one {
            break d;
        }
    };
    assert!(matches!(two, Decoded::Topology { .. }), "{two:?}");
    assert_eq!(gateway.stats().admitted, 1, "one connection for both runs");
    second.stop();
    let _ = std::fs::remove_dir_all(&line.dir);
}

/// Started for one run, the gateway knows when that run is over.
#[test]
fn a_gateway_for_one_run_ends_with_it() {
    let line = Line::new("until", &[]);
    let run = line.start();
    let gateway = run.gateway_with(
        &["tcp://127.0.0.1:0"],
        GatewayConfig {
            until_end: true,
            runtime_dir: Some(line.dir.join("run")),
            ..GatewayConfig::default()
        },
    );
    assert!(!gateway.ended());
    run.stop();
    until("the end is seen", || gateway.ended());
    let _ = std::fs::remove_dir_all(&line.dir);
}

/// A failing node shows as faulted, a skipped one as idle, and the run's end reaches the viewer.
#[test]
fn faults_and_the_end_of_the_run_are_visible() {
    let mut line = Line::new("fault", &[]);
    line.pass = "builtin: fault, config: { failAtCycle: 200 }, onError: skip";
    let run = line.start();
    let gateway = run.gateway(&["tcp://127.0.0.1:0"]);
    let v = watch(&gateway.urls()[0], None);
    let mut faulted = None;
    for r in v {
        if let Decoded::Node {
            header,
            node,
            faulted: true,
            has_output,
            ..
        } = read(&r.expect("record"))
        {
            faulted = Some((header.cycle, node, has_output));
            break;
        }
    }
    assert_eq!(faulted, Some((199, "pass".into(), false)));
    run.stop();
    let _ = std::fs::remove_dir_all(&line.dir);
}

/// The pipelined executor samples published nodes; what arrives is right.
#[test]
fn the_pipelined_executor_publishes_too() {
    let mut line = Line::new("pipelined", &["cam", "pass"]);
    line.pipelined = true;
    let run = line.start();
    let gateway = run.gateway(&["tcp://127.0.0.1:0"]);
    let mut pictures = BTreeMap::new();
    for r in watch(&gateway.urls()[0], None).take(1500) {
        if let Decoded::Node {
            header,
            node,
            payload: Some(p),
            ..
        } = read(&r.expect("record"))
        {
            let sequence = u64::from(header.cycle) + 1;
            assert_eq!(p.bytes, SyntheticSource::pixels(424_242, sequence, 192));
            *pictures.entry(node).or_insert(0) += 1;
        }
    }
    run.stop();
    assert!(
        pictures.get("cam").is_some_and(|n| *n > 50)
            && pictures.get("pass").is_some_and(|n| *n > 50),
        "{pictures:?}"
    );
    let _ = std::fs::remove_dir_all(&line.dir);
}
