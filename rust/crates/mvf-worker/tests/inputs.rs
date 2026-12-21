//! Node processes with more than one frame in (#39): joins, values by port name and control outputs,
//! which a container-only graph needs because it has no host builtins to do them.

use std::path::Path;

use mvf_engine::*;
use mvf_graph::build_graph;
use mvf_worker::WorkerBackend;

fn run(contract: &str, config: &str) -> (Result<RunReport, String>, HostServices) {
    let text = format!(
        "apiVersion: mvf.dev/v1alpha1\nkind: Pipeline\nmetadata: {{ name: j }}\nspec:\n  execution:\n    policy: legacy-native\n  nodes:\n    - {{ id: cam, builtin: synthetic-source, config: {{ width: 4, height: 2 }} }}\n    - {{ id: count, builtin: counter }}\n    - {{ id: j, contract: {contract}{config} }}\n    - {{ id: all, builtin: record }}\n    - {{ id: gated, builtin: record }}\n  edges:\n    data:\n      - {{ from: cam.frame, to: count.frame }}\n      - {{ from: cam.frame, to: j.frame }}\n      - {{ from: count.count, to: j.v }}\n      - {{ from: j.out, to: all.json }}\n      - {{ from: j.out, to: gated.json }}\n    control:\n      - {{ from: j.even, to: gated.enable }}\n  run: {{ maxCycles: 6 }}\n"
    );
    let resolver = HostResolver::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures"));
    let services = HostServices::default();
    let graph = build_graph(&text, &resolver).expect("graph");
    let registry = default_backends().with(WorkerBackend::from_env());
    let report = Engine::build(graph, &registry, &services)
        .map(|mut e| e.run(&RunOptions::default(), &mut NullObserver))
        .map_err(|e| e.to_string());
    (report, services)
}

fn values(services: &HostServices, node: &str) -> Vec<(u64, serde_json::Value)> {
    services
        .recorder
        .records()
        .into_iter()
        .filter(|r| r.node == node)
        .filter_map(|r| match r.value {
            RecordedValue::Json { value } => Some((r.cycle, value)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_node_joins_a_frame_with_a_value_and_gates_another_node() {
    let (report, services) = run("join.yaml", "");
    let report = report.expect("build");
    assert_eq!(report.cycles_completed, 6, "{:?}", report.end);
    let all = values(&services, "all");
    assert_eq!(all.len(), 6);
    for (cycle, v) in &all {
        // The value on port `v` belongs to the same cycle as the frame.
        assert_eq!(v["seq"], *cycle, "{v}");
        assert_eq!(v["v"]["count"], *cycle, "{v}");
        assert_eq!(v["keys"], serde_json::json!(["v"]));
        assert!(v["first"].is_u64(), "the frame came with it: {v}");
    }
    let gated: Vec<u64> = values(&services, "gated").iter().map(|(c, _)| *c).collect();
    assert_eq!(
        gated,
        [2, 4, 6],
        "the signal the node emits controls the edge"
    );
}

#[test]
fn a_signal_on_an_undeclared_port_fails_the_node() {
    let (report, _) = run("join.yaml", ", config: { m: undeclared }");
    let end = format!("{:?}", report.expect("build").end);
    assert!(end.contains("undeclared control output `nope`"), "{end}");
}

#[test]
fn a_child_that_cannot_take_the_inputs_is_refused_at_start() {
    let (report, _) = run("old-sdk.yaml", "");
    let end = format!("{:?}", report.expect("build").end);
    assert!(
        end.contains("does not advertise the `inputs` feature"),
        "{end}"
    );
}
