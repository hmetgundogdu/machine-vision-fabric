//! Documents written for the removed container runtime are refused, and say where it went.

use mvf_contract::parse_contract;
use mvf_graph::parse_document;

#[test]
fn a_container_artifact_is_refused_by_name() {
    let text = format!(
        "apiVersion: mvf.dev/v1alpha1\nkind: NodeContract\nmetadata: {{ id: t.cam, version: 1.0.0 }}\nspec:\n  ports:\n    outputs: [ {{ name: frame, channel: data, type: frame }} ]\n  artifacts: [ {{ backend: oci, image: \"t/cam:1\", digest: \"sha256:{}\" }} ]\n",
        "a".repeat(64)
    );
    let err = parse_contract(&text).expect_err("containers are gone");
    assert_eq!(err.codes(), ["contract.containers-removed"]);
    assert!(
        err.to_string().contains("archive/container-runtime"),
        "{err}"
    );
}

#[test]
fn an_execution_policy_is_refused_by_name() {
    for policy in ["containers", "legacy-native", "native"] {
        let text = format!(
            "apiVersion: mvf.dev/v1alpha1\nkind: Pipeline\nmetadata: {{ name: old }}\nspec:\n  execution: {{ policy: {policy} }}\n  nodes:\n    - {{ id: cam, builtin: synthetic-source }}\n"
        );
        let err = parse_document(&text).expect_err("the field is gone");
        assert_eq!(err.codes(), ["graph.execution.removed"], "{policy}");
        assert!(
            err.to_string().contains("archive/container-runtime"),
            "{err}"
        );
    }
}
