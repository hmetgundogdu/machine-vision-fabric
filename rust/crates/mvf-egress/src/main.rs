//! `mvf-egress`: serve a run's live stream to viewers, or watch one.
//!
//! On the edge box, next to `mvf run --manage --egress --egress-node cam`:
//!   mvf-egress serve --listen ws://127.0.0.1:8091 --listen tcp://127.0.0.1:8092
//!   mvf-egress serve --listen wss://0.0.0.0:8443 --pki pki --allow-origin https://panel.example
//! Anywhere:
//!   mvf-egress watch ws://127.0.0.1:8091

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use mvf_egress::ws::Admission;
use mvf_egress::{Gateway, GatewayConfig, Pki, TlsIdentity, Url, Viewer};
use mvf_management::egress::wire::{Decoded, decode};
use serde_json::{Value, json};

#[derive(Debug, Parser)]
#[command(
    name = "mvf-egress",
    version,
    about = "Serves the live stream of an MVF run to viewers (ADR-0009)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve the local runtime's stream (`mvf run --manage --egress`) until Ctrl+C.
    Serve {
        /// Where to listen: `tcp://`, `ws://`, `tcps://` or `wss://` HOST:PORT (repeatable). The same
        /// records go out on all of them.
        #[arg(long, required = true)]
        listen: Vec<Url>,
        /// Certificates for `tcps` and `wss`: a directory made by `mvf-remote pki init`. Viewers need
        /// a certificate from it (`mvf-remote pki issue --role previewer`; `observer` sees state only).
        #[arg(long)]
        pki: Option<PathBuf>,
        /// With --pki: let viewers in without a certificate, for browsers. The connection is still
        /// encrypted, but anyone who reaches the address sees everything published.
        #[arg(long, requires = "pki")]
        allow_anonymous: bool,
        /// Allow `tcp` and `ws` on an address other machines can reach. Anyone on that network can
        /// then read the stream.
        #[arg(long)]
        allow_plaintext: bool,
        /// A web origin, like `https://panel.example`, whose pages may open a WebSocket (repeatable).
        /// Pages from the viewer's own machine (localhost) always may.
        #[arg(long)]
        allow_origin: Vec<String>,
        /// A host name viewers use for this machine (repeatable). The listening address always works.
        #[arg(long)]
        allow_host: Vec<String>,
        /// Local endpoint (default: the only runtime registered for this user).
        #[arg(long)]
        endpoint: Option<String>,
        /// Exit when the runtime at --endpoint ends (`mvf up` uses it).
        #[arg(long, requires = "endpoint")]
        until_end: bool,
        /// Viewers at once.
        #[arg(long, default_value_t = 16)]
        max_clients: usize,
        /// MiB kept for a viewer that falls behind; then its oldest records are dropped.
        #[arg(long, default_value_t = 8)]
        client_buffer: usize,
    },
    /// Print the records of a gateway, one JSON line each (payloads as their size).
    Watch {
        /// `tcp://`, `ws://`, `tcps://` or `wss://` HOST:PORT.
        url: Url,
        /// The CA of a TLS gateway (`ca.pem`).
        #[arg(long)]
        ca: Option<PathBuf>,
        /// This viewer's certificate.
        #[arg(long, requires_all = ["ca", "key"])]
        cert: Option<PathBuf>,
        /// Its key.
        #[arg(long, requires = "cert")]
        key: Option<PathBuf>,
        /// Stop after this many records.
        #[arg(long)]
        records: Option<u64>,
        /// Print only a summary at the end.
        #[arg(long)]
        summary: bool,
    },
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn describe(d: &Decoded) -> Value {
    match d {
        Decoded::Topology { header, shape } => json!({
            "kind": "topology", "run": hex(&header.run), "pipeline": shape.name,
            "nodes": shape.nodes.iter().map(|n| json!({"id": n.id, "category": n.category, "module": n.module})).collect::<Vec<_>>(),
            "edges": shape.edges.iter().map(|(_, a, b, c, d)| format!("{a}.{b} -> {c}.{d}")).collect::<Vec<_>>(),
        }),
        Decoded::Cycle {
            header,
            total,
            accepted,
            this_accepted,
            elapsed_ms,
        } => json!({
            "kind": "cycle", "seq": header.seq, "cycle": header.cycle, "total": total,
            "acceptedTotal": accepted, "accepted": this_accepted, "elapsedMs": elapsed_ms,
        }),
        Decoded::Node {
            header,
            node,
            port,
            micros,
            has_output,
            faulted,
            bytes,
            payload,
        } => {
            let payload = payload.as_ref().map(|p| {
                let media = ["blob", "tensor", "image", "json"].get(usize::from(p.media));
                let mut v = json!({"media": media, "shape": p.shape, "bytes": p.bytes.len()});
                if p.media == 3 && p.bytes.len() <= 2000 {
                    v["json"] = serde_json::from_slice(&p.bytes).unwrap_or(Value::Null);
                }
                v
            });
            json!({
                "kind": "node", "seq": header.seq, "cycle": header.cycle, "node": node, "port": port,
                "us": micros, "output": has_output, "faulted": faulted, "bytes": bytes, "payload": payload,
            })
        }
    }
}

fn watch(
    url: &Url,
    tls: Option<&TlsIdentity>,
    limit: Option<u64>,
    summary: bool,
) -> Result<(), String> {
    let viewer = Viewer::connect(url, tls, None, Duration::from_secs(30))?;
    let started = std::time::Instant::now();
    let (mut records, mut bytes, mut missing, mut last) = (0u64, 0u64, 0u64, None::<u32>);
    let mut kinds: BTreeMap<String, u64> = BTreeMap::new();
    for record in viewer {
        let record = record.map_err(|e| e.to_string())?;
        let decoded = decode(record.body())?;
        records += 1;
        bytes += record.framed().len() as u64;
        let (name, seq) = match &decoded {
            Decoded::Topology { .. } => {
                last = None; // perhaps a new run
                ("topology".to_string(), None)
            }
            Decoded::Cycle { header, .. } => ("cycle".to_string(), Some(header.seq)),
            Decoded::Node {
                header,
                node,
                payload,
                ..
            } => (
                format!("{node}{}", if payload.is_some() { " +payload" } else { "" }),
                Some(header.seq),
            ),
        };
        if let Some(seq) = seq {
            missing += last.map_or(0, |l| u64::from(seq.wrapping_sub(l).saturating_sub(1)));
            last = Some(seq);
        }
        *kinds.entry(name).or_default() += 1;
        if !summary {
            println!("{}", describe(&decoded));
        }
        if limit.is_some_and(|l| records >= l) {
            break;
        }
    }
    let seconds = started.elapsed().as_secs_f64();
    if summary {
        println!(
            "{}",
            json!({"url": url.to_string(), "records": records, "bytes": bytes, "missing": missing, "seconds": (seconds * 100.0).round() / 100.0, "kinds": kinds})
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::Watch {
            url,
            ca,
            cert,
            key,
            records,
            summary,
        } => {
            let tls = ca.map(|ca| TlsIdentity {
                ca,
                certificate: cert.zip(key),
            });
            watch(&url, tls.as_ref(), records, summary)
        }
        Command::Serve {
            listen,
            pki,
            allow_anonymous,
            allow_plaintext,
            allow_origin,
            allow_host,
            endpoint,
            until_end,
            max_clients,
            client_buffer,
        } => Gateway::start(GatewayConfig {
            listen,
            endpoint,
            until_end,
            pki: pki.map(|dir| Pki {
                dir,
                anonymous: allow_anonymous,
            }),
            allow_plaintext,
            admission: Admission {
                hosts: allow_host,
                origins: allow_origin,
            },
            max_clients,
            client_bytes: client_buffer.max(1) << 20,
            ..GatewayConfig::default()
        })
        .map(|gateway| {
            for url in gateway.urls() {
                eprintln!("mvf-egress: serving {url}");
            }
            // The threads do the work; Ctrl+C ends the process, and with it only the viewers.
            while !gateway.ended() {
                std::thread::sleep(Duration::from_millis(500));
            }
            eprintln!("mvf-egress: the run ended");
        }),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
