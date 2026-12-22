//! Execution policy: native is the default; a `containers` pipeline (bundle and deploy, until #45)
//! never turns into native execution. Enforced when the graph is validated and again by the engine.

use mvf_contract::{ExecutionPolicy, parse_contract};
use mvf_engine::{
    BackendRegistry, Engine, HostResolver, HostServices, InstantiateRequest, NodeErrorKind,
    NullObserver, RunOptions, default_backends,
};
use mvf_graph::{ContractOrigin, build_graph};

fn pipeline(execution: &str, source: &str) -> String {
    format!(
        "apiVersion: mvf.dev/v1alpha1\nkind: Pipeline\nmetadata: {{ name: policy }}\nspec:\n{execution}  nodes:\n    - {{ id: cam, {source} }}\n    - {{ id: split, primitive: fork }}\n  edges:\n    data:\n      - {{ from: cam.frame, to: split.frame }}\n  run: {{ maxCycles: 1 }}\n"
    )
}

fn package(name: &str, artifacts: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("mvf-policy-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(
        dir.join("cam.yaml"),
        format!(
            "apiVersion: mvf.dev/v1alpha1\nkind: NodeContract\nmetadata: {{ id: t.cam, version: 1.0.0 }}\nspec:\n  ports:\n    outputs: [ {{ name: frame, channel: data, type: frame }} ]\n  artifacts: [ {artifacts} ]\n"
        ),
    )
    .expect("contract");
    dir
}

const WORKER: &str = "{ backend: worker, runtime: executable, entry: cam, protocol: 1 }";

fn oci() -> String {
    format!(
        "{{ backend: oci, image: \"t/cam:1\", digest: \"sha256:{}\" }}",
        "a".repeat(64)
    )
}

#[test]
fn a_containers_pipeline_does_not_validate_native_nodes() {
    let containers = "  execution: { policy: containers }\n";
    // A builtin source.
    let err = build_graph(
        &pipeline(containers, "builtin: synthetic-source"),
        &HostResolver::new("."),
    )
    .expect_err("a builtin is native code");
    assert_eq!(err.codes(), ["graph.execution.native-node"]);
    // A worker process; and a container contract that keeps a worker "just in case".
    let both = format!("{}, {WORKER}", oci());
    for (name, artifacts) in [("worker", WORKER), ("both", both.as_str())] {
        let dir = package(name, artifacts);
        let err = build_graph(
            &pipeline(
                "  execution: { policy: containers }\n",
                "contract: cam.yaml",
            ),
            &HostResolver::new(&dir),
        )
        .expect_err("a worker artifact");
        assert_eq!(err.codes(), ["graph.execution.native-node"], "{name}");
        assert!(err.to_string().contains("only as OCI images"), "{err}");
    }
    // The primitive in the same graph is engine infrastructure and stays allowed.
    let dir = package("oci", &oci());
    let graph = build_graph(
        &pipeline(
            "  execution: { policy: containers }\n",
            "contract: cam.yaml",
        ),
        &HostResolver::new(&dir),
    )
    .expect("container-only graph");
    assert_eq!(graph.execution, ExecutionPolicy::Containers);
}

#[test]
fn a_host_without_a_container_runtime_fails_instead_of_running_natively() {
    let dir = package("no-runtime", &oci());
    let graph = build_graph(
        &pipeline(
            "  execution: { policy: containers }\n",
            "contract: cam.yaml",
        ),
        &HostResolver::new(&dir),
    )
    .expect("graph");
    let err = Engine::build(graph, &default_backends(), &HostServices::default())
        .expect_err("no OCI backend is registered");
    assert_eq!(err.error.kind, NodeErrorKind::Unsupported);
    assert!(
        err.error
            .message
            .contains("negotiation.backend-unavailable"),
        "{}",
        err.error.message
    );
}

/// The engine does not trust the graph check: a native contract handed to a registry under the
/// containers policy (as a live replacement or a restart would) is refused before it starts.
#[test]
fn the_engine_refuses_native_contracts_even_when_the_graph_check_is_bypassed() {
    let native = parse_contract(
        "apiVersion: mvf.dev/v1alpha1\nkind: NodeContract\nmetadata: { id: t.invert, version: 1.0.0 }\nspec:\n  ports:\n    inputs: [ { name: frame, channel: data, type: frame } ]\n    outputs: [ { name: frame, channel: data, type: frame } ]\n  artifacts: [ { backend: in-process, builtin: invert } ]\n",
    )
    .expect("contract");
    let services = HostServices::default();
    let attempt = |registry: &BackendRegistry| {
        registry
            .instantiate(&InstantiateRequest {
                node_id: "n",
                contract: &native,
                origin: &ContractOrigin::Builtin("invert".into()),
                config: &serde_json::Map::new(),
                generation: 2,
                services: &services,
                network: None,
                storage: &[],
                target: mvf_contract::Target::Cpu,
            })
            .map(|_| ())
    };
    let containers = default_backends().under(ExecutionPolicy::Containers);
    let err = attempt(&containers).expect_err("forbidden");
    assert!(
        err.message
            .contains("negotiation.native-execution-forbidden"),
        "{}",
        err.message
    );
    attempt(&containers.under(ExecutionPolicy::Native)).expect("the native policy");
}

#[test]
fn native_is_the_default() {
    let text = pipeline("", "builtin: synthetic-source");
    let graph = build_graph(&text, &HostResolver::new(".")).expect("graph");
    let mut engine =
        Engine::build(graph, &default_backends(), &HostServices::default()).expect("engine");
    let report = engine.run(&RunOptions::default(), &mut NullObserver);
    assert_eq!(report.cycles_completed, 1);
}

#[test]
fn the_default_refuses_a_container_artifact_and_says_where_containers_went() {
    let dir = package("native-oci", &oci());
    let err = build_graph(
        &pipeline("", "contract: cam.yaml"),
        &HostResolver::new(&dir),
    )
    .expect_err("an OCI artifact");
    assert_eq!(err.codes(), ["graph.execution.containers-removed"]);
    assert!(
        err.to_string().contains("archive/container-runtime"),
        "{err}"
    );
}
