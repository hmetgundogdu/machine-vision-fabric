//! `mvf deploy`: native bundles on this PC.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Subcommand;

use super::{bundle, line};

#[derive(Debug, Subcommand)]
pub enum DeployCommand {
    /// Install a bundle beside the running version, check it, and switch to it. A version that does
    /// not become ready is rolled back.
    Apply {
        bundle: PathBuf,
        /// Line name (default: the bundle's).
        #[arg(long)]
        name: Option<String>,
        /// This PC's config. Kept across updates until another is given.
        #[arg(long)]
        site: Option<PathBuf>,
        /// Require a signature by this key (`ed25519:<hex>` or a `signer.pub` file; repeatable).
        #[arg(long = "trust-signer")]
        trust_signer: Vec<String>,
        /// Install without starting.
        #[arg(long)]
        no_start: bool,
    },
    /// Start an installed line.
    Start { name: String },
    /// Stop a line; it stays installed.
    Stop { name: String },
    /// State and versions of one line, or of every line.
    Status { name: Option<String> },
    /// The line's log.
    Logs {
        name: String,
        /// Last lines to print.
        #[arg(long, default_value_t = 100)]
        tail: usize,
    },
    /// Back to the previous version and its site config.
    Rollback { name: String },
}

fn execute(command: DeployCommand) -> Result<String, String> {
    match command {
        DeployCommand::Apply {
            bundle: file,
            name,
            site,
            trust_signer,
            no_start,
        } => {
            let name = match name {
                Some(name) => name,
                None => bundle::read(&file, None)?.id,
            };
            line::Line::open(&name)?.apply(&file, site.as_deref(), &trust_signer, !no_start)
        }
        DeployCommand::Start { name } => {
            line::Line::installed(&name)?.start()?;
            Ok(format!("{name}: running"))
        }
        DeployCommand::Stop { name } => {
            let was = line::Line::installed(&name)?.stop()?;
            Ok(format!(
                "{name}: {}",
                if was { "stopped" } else { "was not running" }
            ))
        }
        DeployCommand::Status { name } => {
            let names = match name {
                Some(name) => vec![name],
                None => line::names(),
            };
            let mut out = Vec::new();
            for name in names {
                out.push(line::Line::installed(&name)?.status());
            }
            Ok(if out.is_empty() {
                "no lines are installed".into()
            } else {
                out.join("\n")
            })
        }
        DeployCommand::Logs { name, tail } => {
            let path = line::Line::installed(&name)?.log_path();
            let text = std::fs::read(&path).unwrap_or_default();
            let text = String::from_utf8_lossy(&text).into_owned();
            let lines: Vec<&str> = text.lines().collect();
            Ok(lines[lines.len().saturating_sub(tail)..].join("\n"))
        }
        DeployCommand::Rollback { name } => line::Line::installed(&name)?.rollback(),
    }
}

pub fn run(command: DeployCommand) -> ExitCode {
    match execute(command) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => super::fail(1, e),
    }
}
