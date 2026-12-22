//! The child's side of the protocol for a small Rust node: messages as JSON values over the
//! process's stdio.

use std::io::{Read, Write};

use serde_json::{Value, json};

use crate::{Execute, FrameError, Header, Kind, ResultFlags, ResultMsg, read_frame, write_frame};

/// The channel to the engine that started this process.
pub struct Channel {
    session: String,
    generation: u32,
}

impl std::fmt::Debug for Channel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Channel")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl Default for Channel {
    fn default() -> Self {
        Self::from_env()
    }
}

impl Channel {
    /// The launch's session and generation, as the engine put them in the environment.
    pub fn from_env() -> Self {
        Self {
            session: std::env::var("MVF_SESSION").unwrap_or_default(),
            generation: std::env::var("MVF_GENERATION")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1),
        }
    }

    fn write(&self, kind: Kind, id: u64, body: &[u8]) {
        let mut out = std::io::stdout().lock();
        let header = Header::new(kind, id, self.generation);
        if write_frame(&mut out, header, body).is_err() || out.flush().is_err() {
            std::process::exit(0); // the engine is gone
        }
    }

    /// Sends `hello`, `ready`, `result`, `error` or `log`.
    pub fn send(&self, message: &Value) {
        let id = message["id"].as_u64().unwrap_or(0);
        match message["type"].as_str() {
            Some("hello") => {
                let mut hello = message.clone();
                hello["protocol"] = json!(2);
                hello["session"] = json!(self.session);
                self.write(Kind::Hello, 0, hello.to_string().as_bytes());
            }
            Some("ready") => self.write(Kind::Ready, 0, message.to_string().as_bytes()),
            Some("error") => self.write(
                Kind::Error,
                id,
                json!({ "message": message["message"] })
                    .to_string()
                    .as_bytes(),
            ),
            Some("log") => eprintln!(
                "{}",
                json!({ "level": message["level"], "message": message["message"] })
            ),
            Some("result") => {
                let mut flags = 0;
                let mut offset = 0;
                if let Some(frame) = message.get("frame") {
                    match frame["shm"]["offset"].as_u64() {
                        Some(o) => {
                            flags |= ResultFlags::FRAME;
                            offset = o;
                        }
                        None => flags |= ResultFlags::DROP,
                    }
                }
                let tail: serde_json::Map<String, Value> = ["classification", "value", "signals"]
                    .iter()
                    .filter(|k| !message[**k].is_null())
                    .map(|k| ((*k).to_string(), message[*k].clone()))
                    .collect();
                let body = ResultMsg {
                    flags,
                    out: offset,
                    sequence: 0,
                    tail: (!tail.is_empty()).then_some(Value::Object(tail)),
                }
                .encode();
                self.write(Kind::Result, id, &body);
            }
            _ => {}
        }
    }

    /// The next `execute` or `shutdown`; `None` when the engine closed the channel.
    pub fn receive(&self, input: &mut impl Read) -> Option<Value> {
        let mut body = Vec::new();
        loop {
            let header = match read_frame(input, crate::MAX_FRAME, &mut body) {
                Ok(header) => header,
                Err(FrameError::Eof | _) => return None,
            };
            match header.kind {
                Kind::Shutdown => return Some(json!({ "type": "shutdown" })),
                Kind::Ping => self.write(Kind::Pong, header.id, &[]),
                Kind::Execute => {
                    let e = Execute::decode(&body).ok()?;
                    let mut message = json!({ "type": "execute", "id": header.id });
                    if let Some(offset) = e.input {
                        message["frame"] =
                            json!({ "shm": { "offset": offset }, "sequence": e.sequence });
                    }
                    if let Some((offset, capacity)) = e.out {
                        message["out"] = json!({ "offset": offset, "capacity": capacity });
                    }
                    if let Some(inputs) = e.inputs {
                        message["inputs"] = inputs;
                    }
                    return Some(message);
                }
                _ => {}
            }
        }
    }
}
