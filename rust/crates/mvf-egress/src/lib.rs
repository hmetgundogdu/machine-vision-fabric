//! The egress gateway (ADR-0009): serves a run's live stream to viewers on a network.
//!
//! The runtime never listens on a network and links no TLS (ADR-0007). It offers egress records on its
//! local management endpoint; this separate process reads them there as an ordinary client and serves
//! the same bytes on any number of listeners:
//!
//! | URL | transport |
//! |---|---|
//! | `tcp://` | records with a `u32` length prefix |
//! | `ws://` | one record per binary WebSocket message, without the prefix |
//! | `tcps://`, `wss://` | the same inside TLS 1.3, by default with client certificates |
//!
//! A gateway that crashes, hangs or is compromised reaches the runtime only through the local
//! endpoint's checks; the line does not notice it. The record format is `protocol/egress-v2.md`.

pub mod client;
pub mod gateway;
pub mod url;
pub mod ws;

pub use client::{TlsIdentity, Viewer};
pub use gateway::{Gateway, GatewayConfig, GatewayStats, Pki};
pub use url::{Transport, Url};
