//! Watching a line through the fleet server: its graph, and what every node produced in a cycle.
//!
//! Nothing flows until someone asks. The server tells the PC which lines are watched in the answer
//! to its report; the agent then reads the line's egress records on the PC, samples them and sends
//! them out over its own connection. The server keeps the last few in memory and nothing on disk.
//! The line never waits for any of it.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mvf_management::Client;
use mvf_management::egress::wire::{Decoded, Received, Shape, decode};
use mvf_management::preview::{base64, picture};
use serde_json::{Value, json};

use super::line::Line;
use super::remote::Remote;

/// Cycles the server keeps of a watched line.
const KEEP: usize = 40;
/// A line not asked for this long is no longer watched.
const WANTED_MS: u64 = 10_000;
/// At most one cycle is sent in this time.
const EVERY: Duration = Duration::from_millis(500);
/// A larger JSON output is left out.
const MAX_JSON: usize = 8 * 1024;
/// Values shown of a tensor.
const MAX_VALUES: usize = 64;
/// An image is downscaled to this.
const MAX_PIXELS: u64 = 320 * 240;
/// Data beyond this in one cycle is left out, so that it fits in one request.
const MAX_CYCLE: usize = 4 << 20;

#[derive(Default)]
struct Watch {
    until_ms: u64,
    topology: Value,
    error: Value,
    cycles: VecDeque<(u64, Value)>,
    last: u64,
}

/// The server's side: who is watched, and what has arrived of it.
#[derive(Default)]
pub struct Watched(Mutex<BTreeMap<(String, String), Watch>>);

impl Watched {
    /// The watched lines of `device`; those nobody asks for any more are forgotten.
    pub fn wanted(&self, device: &str, now: u64) -> Vec<String> {
        let Ok(mut lines) = self.0.lock() else {
            return Vec::new();
        };
        lines.retain(|_, w| w.until_ms > now);
        lines
            .keys()
            .filter(|(d, _)| d == device)
            .map(|(_, line)| line.clone())
            .collect()
    }

    /// What a PC sends. Returns whether anyone still asks for it.
    pub fn publish(&self, device: &str, request: &Value, now: u64) -> bool {
        let line = request["name"].as_str().unwrap_or_default().to_string();
        let Ok(mut lines) = self.0.lock() else {
            return false;
        };
        let Some(watch) = lines.get_mut(&(device.to_string(), line)) else {
            return false;
        };
        if !request["topology"].is_null() {
            watch.topology = request["topology"].clone();
        }
        watch.error = request["error"].clone();
        if !request["cycle"].is_null() {
            watch.last += 1;
            watch
                .cycles
                .push_back((watch.last, request["cycle"].clone()));
            if watch.cycles.len() > KEEP {
                watch.cycles.pop_front();
            }
        }
        watch.until_ms > now
    }

    /// What a viewer gets after sequence `after`, and whether nobody watched the line before.
    /// Without `data` the values the nodes produced are left out.
    pub fn watch(
        &self,
        device: &str,
        line: &str,
        after: u64,
        data: bool,
        now: u64,
    ) -> (Value, bool) {
        let Ok(mut lines) = self.0.lock() else {
            return (
                json!({"ok": false, "text": "the server is stopping"}),
                false,
            );
        };
        let key = (device.to_string(), line.to_string());
        let new = lines.get(&key).is_none_or(|w| w.until_ms <= now);
        let watch = lines.entry(key).or_default();
        watch.until_ms = now + WANTED_MS;
        // A viewer from before the line was forgotten starts over.
        let after = if after > watch.last { 0 } else { after };
        let cycles: Vec<Value> = watch
            .cycles
            .iter()
            .filter(|(seq, _)| *seq > after)
            .map(|(_, cycle)| {
                let mut cycle = cycle.clone();
                if !data {
                    for node in cycle["nodes"].as_array_mut().into_iter().flatten() {
                        if let Some(output) = node["output"].as_object_mut() {
                            output.remove("data");
                        }
                    }
                }
                cycle
            })
            .collect();
        let reply = json!({
            "ok": true,
            "topology": watch.topology,
            "error": watch.error,
            "cycles": cycles,
            "next": watch.last,
        });
        (reply, new)
    }
}

fn topology(shape: &Shape) -> Value {
    let ports = |ports: &[mvf_management::egress::wire::ShapePort]| -> Vec<Value> {
        ports
            .iter()
            .map(|p| json!({"name": p.name, "channel": p.channel, "type": p.data_type}))
            .collect()
    };
    let nodes: Vec<Value> = shape
        .nodes
        .iter()
        .map(|n| {
            json!({"id": n.id, "category": n.category, "module": n.module, "builtin": n.builtin,
                   "inputs": ports(&n.inputs), "outputs": ports(&n.outputs)})
        })
        .collect();
    let edges: Vec<Value> = shape
        .edges
        .iter()
        .map(|(control, from, from_port, to, to_port)| {
            json!({"control": control, "from": from, "fromPort": from_port,
                   "to": to, "toPort": to_port})
        })
        .collect();
    json!({"name": shape.name, "nodes": nodes, "edges": edges})
}

/// The first values of a tensor, by element type (`protocol/worker-v2.md`); `None` for the half
/// precision types.
fn values(element: u8, bytes: &[u8]) -> Option<Vec<Value>> {
    fn take<const N: usize>(bytes: &[u8], f: impl Fn([u8; N]) -> Value) -> Vec<Value> {
        bytes
            .chunks_exact(N)
            .take(MAX_VALUES)
            .filter_map(|c| c.try_into().ok().map(&f))
            .collect()
    }
    Some(match element {
        0 => take::<1>(bytes, |b| json!(b[0])),
        1 => take(bytes, |b| json!(i8::from_le_bytes(b))),
        2 => take(bytes, |b| json!(u16::from_le_bytes(b))),
        3 => take(bytes, |b| json!(i16::from_le_bytes(b))),
        4 => take(bytes, |b| json!(u32::from_le_bytes(b))),
        5 => take(bytes, |b| json!(i32::from_le_bytes(b))),
        6 => take(bytes, |b| json!(u64::from_le_bytes(b))),
        7 => take(bytes, |b| json!(i64::from_le_bytes(b))),
        10 => take(bytes, |b| json!(f32::from_le_bytes(b))),
        11 => take(bytes, |b| json!(f64::from_le_bytes(b))),
        _ => return None,
    })
}

/// One output as a viewer shows it, by its type.
fn output(payload: &Received) -> Value {
    let shape: Vec<u64> = payload
        .shape
        .iter()
        .filter_map(|d| u64::try_from(*d).ok())
        .collect();
    if payload.media == 3 {
        return match serde_json::from_slice::<Value>(&payload.bytes) {
            Ok(value) if payload.bytes.len() <= MAX_JSON => json!({"type": "json", "data": value}),
            _ => json!({"type": "json", "omitted": "too large"}),
        };
    }
    let pixels = payload.media == 2
        || payload.bytes.starts_with(b"BM")
        || (payload.element == 0 && matches!(shape.as_slice(), [_, _, 1 | 3 | 4]));
    if pixels && let Some(p) = picture(&shape, &payload.bytes, MAX_PIXELS) {
        return json!({"type": "image", "shape": shape, "width": p.width, "height": p.height,
                      "sourceWidth": p.source_width, "sourceHeight": p.source_height,
                      "data": base64(&p.png)});
    }
    if payload.media == 1
        && let Some(data) = values(payload.element, &payload.bytes)
    {
        return json!({"type": "tensor", "shape": shape, "element": payload.element, "data": data});
    }
    json!({"type": "bytes", "shape": shape, "omitted": "no view for this type"})
}

struct Node {
    node: String,
    port: String,
    micros: i64,
    faulted: bool,
    bytes: i64,
    payload: Option<Received>,
}

fn cycle(number: u32, accepted: bool, elapsed_ms: i64, skipped: u64, nodes: Vec<Node>) -> Value {
    let mut used = 0;
    let nodes: Vec<Value> = nodes
        .into_iter()
        .map(|n| {
            let mut out = n.payload.as_ref().map(output);
            if let Some(out) = &mut out {
                let size = out["data"].to_string().len();
                if used + size > MAX_CYCLE {
                    if let Some(o) = out.as_object_mut() {
                        o.remove("data");
                        o.insert("omitted".into(), json!("too large"));
                    }
                } else {
                    used += size;
                }
            }
            json!({"node": n.node, "port": n.port, "micros": n.micros, "failed": n.faulted,
                   "bytes": n.bytes, "output": out})
        })
        .collect();
    json!({"cycle": number, "accepted": accepted, "elapsedMs": elapsed_ms,
           "skipped": skipped, "nodes": nodes})
}

/// The PC's side: sends a running line to the server for as long as someone asks for it.
pub fn publish(server: &str, pki: &Path, device: &str, name: &str) -> Result<(), String> {
    let remote = Remote::connect(server, pki, device)?;
    let send = |mut body: Value| -> Result<bool, String> {
        body["op"] = json!("publish");
        body["name"] = json!(name);
        Ok(remote.call(&body)?["watched"] == true)
    };
    let stream = Line::installed(name)
        .ok()
        .and_then(|l| l.endpoint())
        .ok_or_else(|| "the line is not running".to_string())
        .and_then(|e| {
            Client::connect(&e, "mvf-fleet")
                .and_then(Client::egress)
                .map_err(|e| e.to_string())
        });
    let stream = match stream {
        Ok(stream) => stream,
        Err(e) => return send(json!({"error": e})).map(|_| ()),
    };
    let mut nodes = Vec::new();
    let mut sent: Option<Instant> = None;
    let mut skipped = 0;
    for record in stream {
        let record = record.map_err(|e| e.to_string())?;
        let body = match decode(record.body())? {
            Decoded::Topology { shape, .. } => json!({"topology": topology(&shape)}),
            Decoded::Node {
                node,
                port,
                micros,
                faulted,
                bytes,
                payload,
                ..
            } => {
                nodes.push(Node {
                    node,
                    port,
                    micros,
                    faulted,
                    bytes,
                    payload,
                });
                continue;
            }
            Decoded::Cycle {
                header,
                this_accepted,
                elapsed_ms,
                ..
            } => {
                let nodes = std::mem::take(&mut nodes);
                if sent.is_some_and(|at| at.elapsed() < EVERY) {
                    skipped += 1;
                    continue;
                }
                sent = Some(Instant::now());
                let cycle = cycle(header.cycle, this_accepted, elapsed_ms, skipped, nodes);
                skipped = 0;
                json!({"cycle": cycle})
            }
        };
        if !send(body)? {
            break;
        }
    }
    Ok(())
}

/// The viewer's side: prints the graph and then each cycle as a line of JSON.
pub fn follow(
    remote: &Remote,
    device: &str,
    line: &str,
    cycles: Option<u64>,
) -> Result<(), String> {
    let mut after = 0;
    let mut shown = 0;
    let mut graph = Value::Null;
    let mut error = Value::Null;
    let mut heard = Instant::now();
    loop {
        let reply =
            remote.call(&json!({"op": "watch", "device": device, "line": line, "after": after}))?;
        if reply["ok"] != true {
            return Err(reply["text"].as_str().unwrap_or("refused").into());
        }
        if reply["topology"] != graph {
            graph = reply["topology"].clone();
            println!("{}", json!({"topology": graph}));
        }
        if reply["error"] != error {
            error = reply["error"].clone();
            if let Some(e) = error.as_str() {
                eprintln!("{device}/{line}: {e}");
            }
        }
        for cycle in reply["cycles"].as_array().into_iter().flatten() {
            println!("{cycle}");
            heard = Instant::now();
            shown += 1;
            if Some(shown) == cycles {
                return Ok(());
            }
        }
        after = reply["next"].as_u64().unwrap_or(0);
        if cycles.is_some() && heard.elapsed() > Duration::from_secs(60) {
            return Err(format!("{device}/{line}: nothing arrived for 60 s"));
        }
        std::thread::sleep(EVERY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_is_only_for_those_who_may_see_it_and_forgotten_when_nobody_asks() {
        let watched = Watched::default();
        let publish = |now| {
            let cycle = json!({"nodes": [{"node": "a", "output": {"type": "json", "data": 1}}]});
            watched.publish("pc", &json!({"name": "line", "cycle": cycle}), now)
        };
        assert!(!publish(0), "nobody asked");
        assert!(watched.watch("pc", "line", 0, true, 0).1);
        assert_eq!(watched.wanted("pc", 1), ["line"]);
        assert!(publish(1));
        let (seen, new) = watched.watch("pc", "line", 0, true, 2);
        assert!(!new);
        assert_eq!(seen["cycles"][0]["nodes"][0]["output"]["data"], 1);
        let (seen, _) = watched.watch("pc", "line", 0, false, 3);
        assert!(seen["cycles"][0]["nodes"][0]["output"]["data"].is_null());
        assert_eq!(seen["cycles"][0]["nodes"][0]["output"]["type"], "json");
        assert!(watched.wanted("pc", 3 + WANTED_MS).is_empty());
        assert!(!publish(3 + WANTED_MS));
    }

    #[test]
    fn a_tensor_shows_its_first_values() {
        let bytes: Vec<u8> = [1.5f32, -2.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let tensor = output(&Received {
            media: 1,
            element: 10,
            shape: vec![2],
            bytes,
        });
        assert_eq!(tensor["data"], json!([1.5, -2.0]));
    }
}
