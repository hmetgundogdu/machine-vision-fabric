//! Nodes without ports (#21, ADR-0011). They run beside the graph: up before it, so they miss
//! nothing it publishes, and down after it, so they get its last events. No cycle would notice one
//! that died, so a thread of their own watches them and applies their failure policy.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mvf_engine::{CancellationToken, HostServices, LifecycleContext, NodeError, NodeHandle};
use mvf_graph::FailureMode;
use mvf_worker::NodeEnv;

use super::project::Resident;

/// How often the processes are looked at.
const WATCH: Duration = Duration::from_millis(100);
/// A node that stayed up this long starts its count of restarts afresh.
const STABLE: Duration = Duration::from_secs(60);

struct Running {
    node: Resident,
    handle: Option<Box<dyn NodeHandle>>,
    generation: u64,
    attempts: u32,
    up_since: Instant,
    /// When to bring up the next one.
    restart_at: Option<Instant>,
}

/// The watched nodes of one run.
pub struct Residents {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Option<String>>>,
}

struct Supervisor {
    nodes: Vec<Running>,
    env: BTreeMap<String, NodeEnv>,
    services: HostServices,
    cancel: CancellationToken,
    /// Why the run has to end.
    failed: Option<String>,
}

impl Supervisor {
    fn start(&self, node: &Resident, generation: u64) -> Result<Box<dyn NodeHandle>, NodeError> {
        // It moves no payloads, but the SDK maps an arena: a tiny one of its own.
        let mut own = self.services.clone();
        own.arena_cell = Default::default();
        own.arena_config.slot_size = 4096;
        own.arena_config.slot_count = 1;
        let lifecycle = &node.contract.spec.lifecycle;
        let registry = super::backends_for(Some(&self.env), false);
        let (mut handle, _) = registry.instantiate(&mvf_engine::InstantiateRequest {
            node_id: &node.id,
            contract: &node.contract,
            origin: &mvf_graph::ContractOrigin::File(node.source.clone()),
            config: &node.config,
            generation,
            services: &own,
            storage: &[],
            target: mvf_contract::Target::Cpu,
        })?;
        handle.start(&LifecycleContext {
            node_id: &node.id,
            generation,
            budget: Duration::from_millis(lifecycle.readiness_timeout_ms),
            cancel: &self.cancel,
        })?;
        Ok(handle)
    }

    fn log(&self, node: &str, generation: u64, level: &str, message: impl Into<String>) {
        self.services.log(node, generation, level, message);
    }

    /// The node at `at` is gone, or could not be brought up again.
    fn lost(&mut self, at: usize, why: &str) {
        let running = &mut self.nodes[at];
        if running.up_since.elapsed() >= STABLE {
            running.attempts = 0;
        }
        running.attempts += 1;
        let (id, generation, attempt) = (
            running.node.id.clone(),
            running.generation,
            running.attempts,
        );
        match &running.node.on_error {
            Some(policy) if policy.allows(attempt) => {
                let pause = policy.backoff(attempt);
                running.restart_at = Some(Instant::now() + pause);
                let pause = pause.as_millis();
                self.log(
                    &id,
                    generation,
                    "warn",
                    format!("{why}; restart {attempt} in {pause} ms"),
                );
            }
            Some(policy) if policy.mode != FailureMode::Skip => {
                let reason = format!("node `{id}`: {why}");
                self.log(&id, generation, "error", format!("{why}; the run ends"));
                self.failed = Some(reason);
                self.cancel.cancel();
            }
            _ => self.log(
                &id,
                generation,
                "warn",
                format!("{why}; the line carries on without it"),
            ),
        }
    }

    fn stop_one(&mut self, at: usize) {
        let running = &mut self.nodes[at];
        if let Some(mut handle) = running.handle.take() {
            handle.stop(&LifecycleContext {
                node_id: &running.node.id,
                generation: running.generation,
                budget: Duration::from_millis(
                    running.node.contract.spec.lifecycle.drain_timeout_ms,
                ),
                cancel: &self.cancel,
            });
        }
    }

    fn look(&mut self) {
        for at in 0..self.nodes.len() {
            if self.cancel.is_cancelled() {
                return;
            }
            let running = &mut self.nodes[at];
            if running.restart_at.is_some_and(|t| t <= Instant::now()) {
                running.restart_at = None;
                self.stop_one(at);
                let node = self.nodes[at].node.clone();
                let generation = self.nodes[at].generation + 1;
                self.nodes[at].generation = generation;
                match self.start(&node, generation) {
                    Ok(handle) => {
                        self.nodes[at].handle = Some(handle);
                        self.nodes[at].up_since = Instant::now();
                        self.log(&node.id, generation, "supervisor", "restarted");
                    }
                    Err(e) if !self.cancel.is_cancelled() => {
                        self.nodes[at].up_since = Instant::now();
                        self.lost(at, &format!("it did not start again: {e}"));
                    }
                    Err(_) => {}
                }
            } else if running.restart_at.is_none()
                && running.handle.as_mut().is_some_and(|h| !h.alive())
            {
                // Its own lines still to be read and its mail are dealt with by stopping it.
                self.stop_one(at);
                self.lost(at, "the process is gone");
            }
        }
    }

    fn run(mut self, stop: &AtomicBool) -> Option<String> {
        while !stop.load(Ordering::SeqCst) {
            self.look();
            std::thread::park_timeout(WATCH);
        }
        for at in (0..self.nodes.len()).rev() {
            self.stop_one(at);
        }
        self.failed
    }
}

impl Residents {
    /// Starts every node, or none.
    pub fn start(
        nodes: Vec<Resident>,
        env: BTreeMap<String, NodeEnv>,
        services: HostServices,
        cancel: CancellationToken,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        if nodes.is_empty() {
            return Ok(Self { stop, thread: None });
        }
        let stopped = Arc::clone(&stop);
        let (started, ready) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("mvf-residents".into())
            .spawn(move || {
                let mut supervisor = Supervisor {
                    nodes: Vec::new(),
                    env,
                    services,
                    cancel,
                    failed: None,
                };
                for node in nodes {
                    match supervisor.start(&node, 1) {
                        Ok(handle) => supervisor.nodes.push(Running {
                            node,
                            handle: Some(handle),
                            generation: 1,
                            attempts: 0,
                            up_since: Instant::now(),
                            restart_at: None,
                        }),
                        Err(e) => {
                            for at in (0..supervisor.nodes.len()).rev() {
                                supervisor.stop_one(at);
                            }
                            let _ = started.send(Err(format!("node `{}`: {e}", node.id)));
                            return None;
                        }
                    }
                }
                let _ = started.send(Ok(()));
                supervisor.run(&stopped)
            })
            .map_err(|e| e.to_string())?;
        ready
            .recv()
            .map_err(|_| "the nodes without ports did not start".to_string())??;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    /// Stops every node; why one of them ended the run, if one did.
    pub fn stop(mut self) -> Option<String> {
        self.stop.store(true, Ordering::SeqCst);
        let thread = self.thread.take()?;
        thread.thread().unpark();
        thread.join().ok().flatten()
    }
}
