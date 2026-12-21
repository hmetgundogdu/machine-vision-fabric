//! Worker state recovery over the protocol's `checkpoint`/`restore` messages, with real Python.

use std::path::{Path, PathBuf};

use mvf_engine::*;
use mvf_graph::build_graph;
use mvf_worker::WorkerBackend;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn pipeline(node: &str, frames: u64, run: &str) -> String {
    format!(
        "apiVersion: mvf.dev/v1alpha1\nkind: Pipeline\nmetadata: {{ name: wr }}\nspec:\n  execution:\n    policy: legacy-native\n  nodes:\n    - {{ id: cam, builtin: synthetic-source, config: {{ frames: {frames}, arena: true }} }}\n    - {{ id: w, {node} }}\n    - {{ id: sink, builtin: record }}\n  edges:\n    data:\n      - {{ from: cam.frame, to: w.frame }}\n      - {{ from: w.class, to: sink.class }}\n      - {{ from: cam.frame, to: sink.frame }}\n  run: {{ {run} }}\n"
    )
}

fn engine(text: &str, services: &HostServices) -> Engine {
    let resolver = HostResolver::new(fixtures()).with_module_root(repo().join("modules"));
    let graph = build_graph(text, &resolver).expect("graph");
    Engine::build(
        graph,
        &default_backends().with(WorkerBackend::from_env()),
        services,
    )
    .expect("build")
}

fn measurements(s: &HostServices) -> Vec<(u64, u64)> {
    s.recorder
        .records()
        .into_iter()
        .filter_map(|r| match r.value {
            RecordedValue::Classification(c) => {
                Some((r.cycle, c.measurement.unwrap_or(-1.0) as u64))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn crashed_stateful_worker_restarts_with_its_checkpointed_state() {
    let s = HostServices::default();
    let text = pipeline(
        "contract: counting-crash.yaml, onError: { mode: restart, limit: 3, backoffMs: 1 }",
        12,
        "checkpoint: { everyCycles: 1 }",
    );
    let r = engine(&text, &s).run(&RunOptions::default(), &mut NullObserver);
    assert_eq!(
        r.end,
        EndReason::SourceExhausted { node: "cam".into() },
        "{:?}",
        s.logs.events()
    );
    // The process died at count 7; the fresh process got count 6 back and redid cycle 7.
    assert_eq!(
        measurements(&s),
        (1..=12).map(|c| (c, c)).collect::<Vec<_>>()
    );
    let w = r.nodes.iter().find(|n| n.id == "w").expect("w");
    assert_eq!((w.restarts, w.generation), (1, 2));
    let kinds: Vec<_> = r
        .recoveries
        .iter()
        .filter(|e| e.node.as_deref() == Some("w"))
        .map(|e| e.kind)
        .collect();
    assert_eq!(kinds, [RecoveryKind::Restored, RecoveryKind::Restarted]);
    assert!(
        r.recoveries
            .iter()
            .any(|e| e.kind == RecoveryKind::Restarted && e.cycle == 7)
    );
}

struct CancelAfter(u64, CancellationToken);
impl Observer for CancelAfter {
    fn cycle_completed(&mut self, cycle: u64) {
        if cycle == self.0 {
            self.1.cancel();
        }
    }
}

#[test]
fn unchanged_sdk_module_state_survives_an_engine_restart() {
    let dir = std::env::temp_dir().join(format!("mvf-worker-ckpt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let text = pipeline("module: py.frame-counter", 20, "");
    let options = |cancel: CancellationToken| RunOptions {
        cancel,
        checkpoint_every: Some(5),
        checkpoint_dir: Some(dir.clone()),
        ..RunOptions::default()
    };
    let s1 = HostServices::default();
    let cancel = CancellationToken::new();
    let r1 = engine(&text, &s1).run(&options(cancel.clone()), &mut CancelAfter(12, cancel));
    assert_eq!(r1.end, EndReason::Cancelled);
    assert!(
        dir.join("epoch-10/w.state").is_file(),
        "the worker's own state was persisted"
    );

    let s2 = HostServices::default();
    let r2 = engine(&text, &s2).run(&options(CancellationToken::new()), &mut NullObserver);
    assert_eq!(r2.resumed_from_cycle, Some(10));
    assert_eq!(
        measurements(&s2),
        (11..=20).map(|c| (c, c)).collect::<Vec<_>>(),
        "{:?}",
        s2.logs.events()
    );
    assert!(!dir.exists());
}

#[test]
fn stateful_worker_is_live_replaced_without_losing_its_count() {
    struct Driver(ControlHandle, Option<ReplacementRequest>);
    impl Observer for Driver {
        fn cycle_completed(&mut self, cycle: u64) {
            if cycle == 9
                && let Some(r) = self.1.take()
            {
                assert!(self.0.replace(r));
            }
        }
    }
    let s = HostServices::default();
    let text = pipeline("module: py.frame-counter", 40, "")
        .replace("arena: true", "arena: true, intervalMs: 10");
    let mut e = engine(&text, &s);
    let resolver = HostResolver::new(fixtures());
    let request = ReplacementRequest::resolve(
        &resolver,
        "w",
        &NodeReference::Contract("counter-v2/node.yaml".into()),
        Default::default(),
        5,
    )
    .expect("v2");
    let mut d = Driver(e.control(), Some(request));
    let r = e.run(&RunOptions::default(), &mut d);
    let promoted = r
        .replacements
        .iter()
        .find(|ev| ev.kind == ReplacementEventKind::Promoted)
        .unwrap_or_else(|| panic!("{:?}", r.replacements));
    assert_eq!(
        promoted.to_version.as_deref(),
        Some("py.frame-counter@2.0.0")
    );
    assert_eq!(
        measurements(&s),
        (1..=40).map(|c| (c, c)).collect::<Vec<_>>(),
        "count continued across processes"
    );
}

/// Sends commands at the boundary before a cycle.
struct Script(ControlHandle, Vec<(u64, &'static str)>);

impl Observer for Script {
    fn cycle_completed(&mut self, cycle: u64) {
        for (at, label) in &self.1 {
            if *at == cycle + 1 {
                self.0.configure("w", "label", serde_json::json!(label));
            }
        }
    }
}

#[test]
fn a_worker_takes_a_bound_config_field_live_and_is_reopened_when_it_refuses() {
    let s = HostServices::default();
    let text = pipeline(
        "contract: configurable.yaml, config: { label: a }, bindings: { label: { type: string, binding: w.label } }",
        6,
        "",
    );
    let mut e = engine(&text, &s);
    let mut script = Script(e.control(), vec![(3, "b"), (5, "refuse")]);
    let r = e.run(&RunOptions::default(), &mut script);
    assert_eq!(
        r.end,
        EndReason::SourceExhausted { node: "cam".into() },
        "{:?}",
        s.logs.events()
    );
    let seen: Vec<(String, u64)> = s
        .recorder
        .records()
        .into_iter()
        .filter_map(|r| match r.value {
            RecordedValue::Classification(c) => {
                Some((c.label, c.measurement.unwrap_or(0.0) as u64))
            }
            _ => None,
        })
        .collect();
    let labels: Vec<&str> = seen.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(labels, ["a", "a", "b", "b", "refuse", "refuse"]);
    assert_eq!(seen[1].1, seen[2].1, "live: the same process took `b`");
    assert_ne!(
        seen[3].1, seen[4].1,
        "refused live: reopened as a new process"
    );
    let kinds: Vec<_> = r.live.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [LiveEventKind::Reconfigured, LiveEventKind::Reopened]
    );
    assert_eq!(
        r.nodes.iter().find(|n| n.id == "w").map(|n| n.generation),
        Some(2)
    );
}

/// A live edit belongs to the node, not to the generation that happened to run when it was made: a
/// replacement (`mvf deploy apply`, `restart --node`) and a rollback keep it, as a restart does.
#[test]
fn a_live_edit_survives_a_replacement_and_the_rollback() {
    struct Driver {
        control: ControlHandle,
        step: u8,
        at: u64,
    }
    impl Observer for Driver {
        fn cycle_completed(&mut self, cycle: u64) {
            let next = match self.step {
                0 if cycle == 3 => {
                    self.control.configure("w", "label", "b".into());
                    // Prepared while `b` is in force, but asked for with the pipeline's own config.
                    let config = [("label".to_string(), "a".into())].into_iter().collect();
                    let request = ReplacementRequest::resolve(
                        &HostResolver::new(fixtures()),
                        "w",
                        &NodeReference::Contract("configurable-replaceable.yaml".into()),
                        config,
                        1000,
                    )
                    .expect("resolve");
                    assert!(self.control.replace(request));
                    // An edit while the candidate is being prepared reaches it too.
                    self.control.configure("w", "label", "c".into());
                    1
                }
                2 if cycle == self.at + 3 => {
                    self.control.configure("w", "label", "d".into());
                    3
                }
                3 if cycle == self.at + 6 => {
                    self.control.rollback("w");
                    4
                }
                s => s,
            };
            self.step = next;
        }
        fn events(&mut self, events: &EngineEvents<'_>) {
            if let Some(e) = events
                .replacements
                .iter()
                .find(|e| e.kind == ReplacementEventKind::Promoted)
            {
                (self.step, self.at) = (2, e.cycle);
            }
        }
    }
    let s = HostServices::default();
    let text = pipeline(
        "contract: configurable-replaceable.yaml, config: { label: a }, bindings: { label: { type: string, binding: w.label } }",
        900,
        "",
    )
    .replace("arena: true", "arena: true, intervalMs: 5");
    let mut e = engine(&text, &s);
    let mut driver = Driver {
        control: e.control(),
        step: 0,
        at: 0,
    };
    let r = e.run(
        &RunOptions {
            max_cycles: Some(900),
            ..RunOptions::default()
        },
        &mut driver,
    );
    let mut seen: Vec<(String, u64)> = s
        .recorder
        .records()
        .into_iter()
        .filter_map(|r| match r.value {
            RecordedValue::Classification(c) => {
                Some((c.label, c.measurement.unwrap_or(0.0) as u64))
            }
            _ => None,
        })
        .collect();
    seen.dedup();
    let labels: Vec<&str> = seen.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(labels, ["a", "c", "c", "d", "d"], "{:?}", r.replacements);
    assert_eq!(seen[0].1, seen[1].1, "the first edits were live");
    assert_ne!(seen[1].1, seen[2].1, "the candidate is a new process");
    assert_eq!(seen[2].1, seen[3].1);
    assert_eq!(seen[4].1, seen[0].1, "back in the first process, with `d`");
}
