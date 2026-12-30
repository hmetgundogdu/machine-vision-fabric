//! Delivery of subscribed messages to one worker process (#21, ADR-0011).
//!
//! A thread per subscribing process takes from the node's router mailbox and writes one `deliver`
//! frame at a time: the next one goes only after the child said its handler finished. So the
//! backlog stays in the bounded mailbox, never in the pipe, and nothing on the frame path waits
//! for a handler.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mvf_engine::{LogEvent, Logs};
use mvf_events::Router;
use mvf_ipc::frame::{Header, Kind};

use crate::process::{Stdin, WorkerProcess, write_frame};

/// How often the thread looks for a request to stop.
const SLICE: Duration = Duration::from_millis(20);

/// The delivery thread of one process. Dropping it stops it without waiting.
#[derive(Debug)]
pub(crate) struct Delivery {
    /// Deliver what is waiting, then end.
    drain: Arc<AtomicBool>,
    /// End now.
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Delivery {
    pub(crate) fn start(
        router: Arc<Router>,
        node: &str,
        generation: u32,
        process: &mut WorkerProcess,
        logs: Logs,
    ) -> Option<Self> {
        let (stdin, handled) = process.delivery_channel()?;
        let drain = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let pump = Pump {
            router,
            node: node.to_string(),
            generation,
            stdin,
            handled,
            logs,
            drain: Arc::clone(&drain),
            stop: Arc::clone(&stop),
        };
        let thread = std::thread::Builder::new()
            .name("mvf-delivery".into())
            .spawn(move || pump.run())
            .ok()?;
        Some(Self {
            drain,
            stop,
            thread: Some(thread),
        })
    }

    /// Delivers what is already in the mailbox, waiting at most `budget`.
    pub(crate) fn finish(mut self, budget: Duration) {
        self.drain.store(true, Ordering::SeqCst);
        let until = Instant::now() + budget;
        while self.thread.as_ref().is_some_and(|t| !t.is_finished()) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(2));
        }
        if let Some(thread) = self.thread.take_if(|t| t.is_finished()) {
            let _ = thread.join();
        }
    }
}

impl Drop for Delivery {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// A `deliver` frame: a message, or the answer to something the node published.
fn frame(number: u64, generation: u32, body: &serde_json::Value) -> Vec<u8> {
    let body = body.to_string();
    let mut header = Header::new(Kind::Deliver, number, generation);
    header.length = body.len() as u32;
    let mut frame = header.encode().to_vec();
    frame.extend_from_slice(body.as_bytes());
    frame
}

/// Writes the answers to what one process published, as they come: beside [`Delivery`], so that a
/// handler that waits for an answer gets it. Dropping it stops it without waiting.
#[derive(Debug)]
pub(crate) struct Replies {
    stop: Arc<AtomicBool>,
}

impl Replies {
    pub(crate) fn start(
        router: Arc<Router>,
        node: &str,
        generation: u32,
        process: &WorkerProcess,
    ) -> Option<Self> {
        let stdin = process.stdin();
        let node = node.to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("mvf-replies".into())
            .spawn(move || {
                while !stopped.load(Ordering::SeqCst) {
                    let Some(reply) = router.receive_reply(&node, generation, SLICE) else {
                        if router.generation(&node) != Some(generation) {
                            return;
                        }
                        continue;
                    };
                    let mut body = reply.body;
                    body["reply"] = reply.id.into();
                    if !write_frame(&stdin, &frame(reply.id, generation, &body)) {
                        return;
                    }
                }
            })
            .ok()?;
        Some(Self { stop })
    }
}

impl Drop for Replies {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

struct Pump {
    router: Arc<Router>,
    node: String,
    generation: u32,
    stdin: Stdin,
    handled: Receiver<()>,
    logs: Logs,
    drain: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Pump {
    fn run(self) {
        while !self.stop.load(Ordering::SeqCst) {
            // Read before looking, so that nothing accepted before `finish` is left behind.
            let drain = self.drain.load(Ordering::SeqCst);
            let wait = if drain { Duration::ZERO } else { SLICE };
            let Some(message) = self.router.receive(&self.node, self.generation, wait) else {
                if drain || self.router.generation(&self.node) != Some(self.generation) {
                    return;
                }
                // Only the child's end of the log channel closes this while we wait.
                if matches!(
                    self.handled.recv_timeout(Duration::ZERO),
                    Err(RecvTimeoutError::Disconnected)
                ) {
                    return self.lost();
                }
                continue;
            };
            let mut body = serde_json::json!({
                "topic": message.topic,
                "source": message.source,
                "payload": &*message.payload,
            });
            if let Some(number) = message.request {
                body["request"] = number.into();
            }
            if !write_frame(
                &self.stdin,
                &frame(message.sequence, self.generation, &body),
            ) {
                return self.lost();
            }
            loop {
                match self.handled.recv_timeout(SLICE) {
                    Ok(()) => {
                        self.router.delivered(&self.node, &message.topic);
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) if !self.stop.load(Ordering::SeqCst) => {}
                    Err(RecvTimeoutError::Timeout) => return,
                    Err(RecvTimeoutError::Disconnected) => return self.lost(),
                }
            }
        }
    }

    /// The process went away on its own: its mailbox goes with it.
    fn lost(&self) {
        if self.stop.load(Ordering::SeqCst) || self.drain.load(Ordering::SeqCst) {
            return;
        }
        if self.router.generation(&self.node) == Some(self.generation) {
            self.router.detach(&self.node);
            self.logs.push(LogEvent {
                node: self.node.clone(),
                generation: u64::from(self.generation),
                level: "warn".into(),
                message: "the process is gone; no more events are delivered to it".into(),
            });
        }
    }
}
