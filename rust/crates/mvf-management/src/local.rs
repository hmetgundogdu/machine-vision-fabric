//! A small request/reply endpoint on the same authenticated local transport: one JSON line in,
//! one JSON line out. The agent listens here; `mvf agent …` talks to it.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::sys::{Listener, connect};

/// The largest request or reply line.
const MAX_LINE: u64 = 8 * 1024 * 1024;

fn read_line(reader: impl std::io::Read) -> std::io::Result<Option<Value>> {
    let mut line = String::new();
    let mut limited = BufReader::new(std::io::Read::take(reader, MAX_LINE));
    if limited.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    serde_json::from_str(&line)
        .map(Some)
        .map_err(std::io::Error::other)
}

/// Serves `handler` on the endpoint `name` (in `dir` on Unix) until the process ends. Only the
/// listening user and the machine's administrators are answered. Each connection has its own
/// thread, so a slow operation does not delay the others.
pub fn serve(
    dir: &Path,
    name: &str,
    handler: Arc<dyn Fn(Value) -> Value + Send + Sync>,
) -> std::io::Result<()> {
    crate::endpoint::ensure_private(dir)?;
    let (mut listener, _) = Listener::bind_for_administrators(dir, name)?;
    loop {
        let (mut conn, authorized) = listener.accept()?;
        let handler = handler.clone();
        std::thread::spawn(move || {
            let reply = if !authorized {
                json!({"ok": false, "text": "this agent answers its own user and administrators only"})
            } else {
                match conn.duplicate().and_then(read_line) {
                    Ok(Some(request)) => handler(request),
                    Ok(None) => return,
                    Err(e) => json!({"ok": false, "text": format!("bad request: {e}")}),
                }
            };
            let mut line = reply.to_string();
            line.push('\n');
            let _ = conn.write_all(line.as_bytes()).and_then(|()| conn.flush());
        });
    }
}

/// Sends one request to `endpoint` and returns the reply.
pub fn call(endpoint: &str, request: &Value) -> std::io::Result<Value> {
    let mut conn = connect(endpoint)?;
    let mut line = request.to_string();
    line.push('\n');
    conn.write_all(line.as_bytes())?;
    conn.flush()?;
    read_line(conn)?.ok_or_else(|| std::io::Error::other("the agent closed the connection"))
}
