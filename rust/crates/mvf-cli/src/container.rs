//! `mvf container …`: the application containers on this host, their cgroup usage, and clean-up.

use std::process::ExitCode;

use clap::Subcommand;
use mvf_container::{OciBackend, host};

#[derive(Debug, Subcommand)]
pub enum ContainerCommand {
    /// Containers with node, module, image and live memory/CPU/pids from their cgroup.
    Ls {
        /// JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Remove containers whose engine died, and rootfs/layer caches no stored image uses.
    Prune,
    /// Describe this host's Intel GPU as a CDI device (`intel.com/gpu=all`) so contracts can ask
    /// for it. Prints the spec; `--write` stores it.
    Cdi {
        /// Write to this file (e.g. /etc/cdi/intel.json) instead of printing.
        #[arg(long)]
        write: Option<std::path::PathBuf>,
    },
}

fn mib(b: Option<u64>) -> String {
    b.map_or_else(|| "-".into(), |b| format!("{:.1}", b as f64 / 1048576.0))
}

pub fn run(backend: Option<OciBackend>, command: ContainerCommand) -> ExitCode {
    if let ContainerCommand::Cdi { write } = &command {
        let spec = match mvf_container::cdi::generate_intel(std::path::Path::new("/")) {
            Ok(s) => serde_json::to_string_pretty(&s).unwrap_or_default(),
            Err(e) => return super::fail(2, e),
        };
        let Some(path) = write else {
            println!("{spec}");
            return ExitCode::SUCCESS;
        };
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(path, spec));
        return match written {
            Ok(()) => {
                println!("wrote {}", path.display());
                ExitCode::SUCCESS
            }
            Err(e) => super::fail(2, format!("{}: {e}", path.display())),
        };
    }
    let Some(backend) = backend else {
        let d = host::diagnose();
        return super::fail(
            2,
            format!(
                "no container backend on this host:\n  - {}",
                d.findings.join("\n  - ")
            ),
        );
    };
    match command {
        ContainerCommand::Ls { json } => {
            let list = host::containers(&backend);
            if json {
                println!("{}", serde_json::to_string(&list).unwrap_or_default());
                return ExitCode::SUCCESS;
            }
            println!(
                "{:<14} {:<4} {:<9} {:>8} {:>9} {:>9} {:>8} {:>5}  {:<30} IMAGE",
                "NODE", "GEN", "STATUS", "PID", "MEM MiB", "PEAK MiB", "CPU s", "PIDS", "MODULE"
            );
            for c in list {
                println!(
                    "{:<14} {:<4} {:<9} {:>8} {:>9} {:>9} {:>8} {:>5}  {:<30} {} {}",
                    c.node,
                    c.generation,
                    c.status,
                    c.pid,
                    mib(c.memory_bytes),
                    mib(c.memory_peak_bytes),
                    c.cpu_usec
                        .map_or_else(|| "-".into(), |u| format!("{:.2}", u as f64 / 1e6)),
                    c.pids.map_or_else(|| "-".into(), |p| p.to_string()),
                    c.module,
                    c.image,
                    c.digest.get(..19).unwrap_or(&c.digest),
                );
            }
            ExitCode::SUCCESS
        }
        ContainerCommand::Prune => {
            for id in host::sweep_orphans(&backend) {
                println!("removed orphan {id}");
            }
            let store = match mvf_oci::ContentStore::open(super::image::default_store()) {
                Ok(s) => s,
                Err(e) => return super::fail(2, e),
            };
            match host::prune(backend.state_dir(), &store) {
                Ok(r) => {
                    println!(
                        "removed {} rootfs and {} layer cache(s)",
                        r.rootfs, r.layers
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => super::fail(1, e),
            }
        }
        ContainerCommand::Cdi { .. } => ExitCode::SUCCESS,
    }
}
