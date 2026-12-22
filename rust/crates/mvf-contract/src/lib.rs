//! # mvf-contract — the Universal Node Contract
//!
//! A node is a logical workload with a versioned typed interface, executable artifacts, placement,
//! isolation, memory, lifecycle and resource policy. This crate owns that contract and nothing else:
//! it has **no host-specific dependencies** (no processes, no shared memory, no GPU), so the graph,
//! the engine and every backend can share one definition.
//!
//! - [`yaml`] — the strict, bounded YAML loader used by every MVF YAML document;
//! - [`model`] — the typed contract (`apiVersion: mvf.dev/v1alpha1`, `kind: NodeContract`);
//! - [`validate`] — semantic validation with stable error codes and field paths;
//! - [`negotiate`] — backend capability negotiation (reject, never silently weaken).
//!
//! See `docs/reference/node-contract.md` for the specification.

pub mod model;
pub mod negotiate;
pub mod validate;
pub mod yaml;

pub use model::*;
pub use negotiate::{
    BackendCapabilities, Cancellation, DisplaySupport, NegotiatedPlacement, NegotiationError,
    PlacementNote, Rejection, RejectionReason, StorageSupport, negotiate,
};
pub use validate::{
    ContractIssue, is_safe_mount_target, is_safe_relative_path, is_valid_digest, validate,
};

/// Loading a contract failed: either the YAML was rejected or the contract is invalid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ContractError {
    /// The YAML was malformed, unsafe, or did not match the schema.
    #[error(transparent)]
    Yaml(#[from] yaml::YamlError),
    /// The contract parsed but violates semantic rules.
    #[error("invalid node contract: {}", .0.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))]
    Invalid(Vec<ContractIssue>),
}

impl ContractError {
    /// Every stable error code carried by this error.
    pub fn codes(&self) -> Vec<&'static str> {
        match self {
            ContractError::Yaml(e) => vec![e.code],
            ContractError::Invalid(issues) => issues.iter().map(|i| i.code).collect(),
        }
    }
}

/// Parses and validates a node contract from YAML text with default limits.
/// Where the last container runtime lives: said by every error about a container document.
pub const CONTAINERS_REMOVED: &str = "MVF runs nodes as native processes. The last container runtime is on the branch `archive/container-runtime` of the MVF repository";

/// Whether a contract names a container artifact.
fn names_a_container(input: &str) -> bool {
    yaml::parse_value(input, &yaml::YamlLimits::default())
        .ok()
        .and_then(|v| v["spec"]["artifacts"].as_array().cloned())
        .is_some_and(|a| a.iter().any(|a| a["backend"] == "oci"))
}

pub fn parse_contract(input: &str) -> Result<NodeContract, ContractError> {
    let contract: NodeContract = match yaml::from_str(input, &yaml::YamlLimits::default()) {
        Ok(contract) => contract,
        Err(_) if names_a_container(input) => {
            return Err(ContractError::Invalid(vec![ContractIssue {
                code: "contract.containers-removed",
                path: "spec.artifacts".into(),
                message: format!("`backend: oci` is not supported: {CONTAINERS_REMOVED}"),
            }]));
        }
        Err(e) => return Err(e.into()),
    };
    let issues = validate(&contract);
    if issues.is_empty() {
        Ok(contract)
    } else {
        Err(ContractError::Invalid(issues))
    }
}
