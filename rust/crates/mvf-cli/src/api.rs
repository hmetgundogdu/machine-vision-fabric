//! The fleet server's HTTPS API (`fleet serve --api`). It only mediates: each request becomes the
//! same operation `mvf fleet` sends, from the same certificate with the same role. There is no
//! other way to sign in, and nothing is stored that the server did not store before.
//!
//! Only what this needs of HTTP/1.1 is implemented: a request with a `Content-Length` body, and
//! a JSON answer. It is described by `/v1/openapi.json`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use mvf_management::Role;
use mvf_management::preview::base64;
use rustls::{ServerConnection, StreamOwned};
use serde_json::{Map, Value, json};

use super::fleet::{Refusal, Server};
use super::remote;

pub const OPENAPI: &str = include_str!("fleet-openapi.json");
/// The request line and headers together.
const MAX_HEAD: u64 = 16 * 1024;
/// One body: a site file, or one part of a bundle.
const MAX_BODY: usize = 4 << 20;
const IDLE: Duration = Duration::from_secs(60);

struct Request {
    method: String,
    path: String,
    query: String,
    content_type: String,
    body: Vec<u8>,
    close: bool,
}

/// A request that could not be read, and whether the other end is worth an answer.
type Unread = Option<(u16, &'static str)>;

fn read_request(stream: &mut BufReader<impl Read + Write>) -> Result<Request, Unread> {
    let mut head = (&mut *stream).take(MAX_HEAD);
    let mut line = || -> Result<String, Unread> {
        let mut line = String::new();
        match head.read_line(&mut line) {
            Ok(n) if n > 0 && line.ends_with('\n') => Ok(line.trim_end().to_string()),
            Ok(n) if n > 0 => Err(Some((431, "the headers are too large"))),
            _ => Err(None),
        }
    };
    let first = line()?;
    let mut words = first.split(' ');
    let (Some(method), Some(target), Some(version)) = (words.next(), words.next(), words.next())
    else {
        return Err(Some((400, "not an HTTP request")));
    };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut request = Request {
        method: method.into(),
        path: path.into(),
        query: query.into(),
        content_type: String::new(),
        body: Vec::new(),
        close: version != "HTTP/1.1",
    };
    let mut length = None;
    let mut expects = false;
    loop {
        let header = line()?;
        if header.is_empty() {
            break;
        }
        let Some((name, value)) = header.split_once(':') else {
            return Err(Some((400, "a header without a colon")));
        };
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => match value.parse::<usize>() {
                Ok(n) if length.is_none_or(|l| l == n) => length = Some(n),
                _ => return Err(Some((400, "a bad Content-Length"))),
            },
            "transfer-encoding" => return Err(Some((501, "send the body with Content-Length"))),
            "content-type" => {
                let kind = value.split(';').next().unwrap_or_default();
                request.content_type = kind.trim().to_ascii_lowercase();
            }
            "connection" => request.close |= value.eq_ignore_ascii_case("close"),
            "expect" => expects = value.eq_ignore_ascii_case("100-continue"),
            _ => {}
        }
    }
    let length = length.unwrap_or(0);
    if length > MAX_BODY {
        return Err(Some((413, "the body is larger than 4 MiB")));
    }
    if expects && length > 0 {
        let out = stream.get_mut();
        out.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .and_then(|()| out.flush())
            .map_err(|_| None)?;
    }
    request.body = vec![0; length];
    stream.read_exact(&mut request.body).map_err(|_| None)?;
    Ok(request)
}

fn respond(out: &mut impl Write, status: u16, body: &str, close: bool) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Content",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        _ => "Error",
    };
    let connection = if close { "close" } else { "keep-alive" };
    write!(
        out,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: {connection}\r\n\r\n",
        body.len()
    )?;
    out.write_all(body.as_bytes())?;
    out.flush()
}

/// A number of the query string.
fn number(query: &str, name: &str) -> Option<u64> {
    query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| *k == name)
        .and_then(|(_, v)| v.parse().ok())
}

/// What a request asks of the server, as the operation `mvf fleet` would send; and how to shape
/// the answer.
#[derive(Debug)]
enum Route {
    Document,
    Operation(Value),
    Inventory {
        device: Option<String>,
        line: Option<String>,
    },
}

fn body_of(request: &Request) -> Result<Map<String, Value>, Refusal> {
    if request.body.is_empty() {
        return Ok(Map::new());
    }
    // What a JSON error quotes may be a secret.
    serde_json::from_slice(&request.body).map_err(|_| "the body is not a JSON object".into())
}

fn route(request: &Request) -> Result<Route, Refusal> {
    let parts: Vec<&str> = request.path.split('/').filter(|p| !p.is_empty()).collect();
    let method = request.method.as_str();
    // A web page cannot send these with the browser's certificate without asking first, which is
    // never answered.
    let wanted = match (method, parts.as_slice()) {
        ("GET", _) => None,
        ("PUT", ["v1", "bundles", _]) => Some("application/octet-stream"),
        _ => Some("application/json"),
    };
    if wanted.is_some_and(|w| w != request.content_type) {
        let why = format!("send it as {}", wanted.unwrap_or_default());
        return Err(Refusal::new(415, why));
    }
    let operation = |value: Value| Ok(Route::Operation(value));
    let inventory = |device: Option<&str>, line: Option<&str>| {
        Ok(Route::Inventory {
            device: device.map(str::to_string),
            line: line.map(str::to_string),
        })
    };
    match (method, parts.as_slice()) {
        ("GET", ["v1", "openapi.json"]) => Ok(Route::Document),
        ("GET", ["v1", "devices"]) => inventory(None, None),
        ("GET", ["v1", "devices", device]) => inventory(Some(device), None),
        ("GET", ["v1", "devices", device, "lines", line]) => inventory(Some(device), Some(line)),
        ("GET", ["v1", "devices", device, "lines", line, "records"]) => operation(json!({
            "op": "watch", "device": device, "line": line,
            "after": number(&request.query, "after").unwrap_or(0),
        })),
        (
            "POST",
            [
                "v1",
                "devices",
                device,
                "lines",
                line,
                op @ ("start" | "stop" | "restart" | "rollback"),
            ],
        ) => operation(json!({"op": op, "device": device, "line": line})),
        ("PUT", ["v1", "devices", device, "lines", line, "site"]) => {
            let body = body_of(request)?;
            let site = body.get("site").and_then(Value::as_str);
            let site = site.ok_or("`site` is the text of a site file")?;
            operation(json!({"op": "config", "device": device, "line": line, "site": site}))
        }
        ("POST", ["v1", "devices", device, "lines", line, "settings"]) => {
            let mut body = body_of(request)?;
            body.insert("op".into(), json!("set"));
            body.insert("device".into(), json!(device));
            body.insert("line".into(), json!(line));
            operation(Value::Object(body))
        }
        ("PUT", ["v1", "bundles", digest]) => operation(json!({
            "op": "upload", "bundle": digest, "data": base64(&request.body),
            "offset": number(&request.query, "offset").unwrap_or(0),
        })),
        ("PUT", ["v1", "bundles", digest, "signature"]) => {
            let body = body_of(request)?;
            let signature = body.get("signature").and_then(Value::as_str);
            let signature = signature.ok_or("`signature` is the text of the .sig file")?;
            operation(json!({
                "op": "upload", "bundle": digest, "data": "", "offset": 0,
                "keep": true, "signature": signature,
            }))
        }
        ("POST", ["v1", "rollouts"]) => {
            let body = body_of(request)?;
            operation(json!({
                "op": "rollout", "bundle": body.get("bundle"), "devices": body.get("devices"),
            }))
        }
        _ => Err(Refusal::new(404, "no such route")),
    }
}

/// The status and body that answer one request.
fn handle(
    server: &Server,
    who: &str,
    role: Role,
    until: Option<i64>,
    request: &Request,
) -> Result<(u16, String), Refusal> {
    match route(request)? {
        Route::Document => Ok((200, OPENAPI.to_string())),
        Route::Operation(operation) => {
            let write = request.method != "GET";
            let mut reply = server.answer(who, role, until, &operation)?;
            if let Some(reply) = reply.as_object_mut() {
                reply.remove("ok");
            }
            // Asked for, not yet done: the PC does it when it next reports.
            let later = write && !matches!(operation["op"].as_str(), Some("upload"));
            Ok((if later { 202 } else { 200 }, reply.to_string()))
        }
        Route::Inventory { device, line } => {
            let all = server.answer(who, role, until, &json!({"op": "inventory"}))?;
            let Some(device) = device else {
                return Ok((200, all.to_string()));
            };
            let found = |list: &Value, name: &str| {
                list.as_array()
                    .into_iter()
                    .flatten()
                    .find(|v| v["name"] == name)
                    .cloned()
                    .ok_or_else(|| Refusal::new(404, format!("no `{name}`")))
            };
            let mut result = found(&all["devices"], &device)?;
            if let Some(line) = line {
                result = found(&result["lines"], &line)?;
            }
            Ok((200, result.to_string()))
        }
    }
}

fn error(text: &str) -> String {
    json!({ "error": text }).to_string()
}

pub fn serve(
    server: &Server,
    tls: Arc<rustls::ServerConfig>,
    mut tcp: TcpStream,
) -> std::io::Result<()> {
    tcp.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut connection = ServerConnection::new(tls).map_err(std::io::Error::other)?;
    remote::handshake(&mut connection, &mut tcp, remote::HANDSHAKE)?;
    tcp.set_read_timeout(Some(IDLE))?;
    let mut stream = BufReader::new(StreamOwned::new(connection, tcp));
    loop {
        let request = match read_request(&mut stream) {
            Ok(request) => request,
            Err(Some((status, why))) => {
                return respond(stream.get_mut(), status, &error(why), true);
            }
            Err(None) => return Ok(()),
        };
        let Some((who, role, until)) = server.admit(&stream.get_ref().conn) else {
            server.refused_certificate();
            let why = error("this certificate is refused");
            return respond(stream.get_mut(), 401, &why, true);
        };
        let (status, body) = handle(server, &who, role, until, &request)
            .unwrap_or_else(|refusal| (refusal.status, error(&refusal.text)));
        respond(stream.get_mut(), status, &body, request.close)?;
        if request.close {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: &str, path: &str, content_type: &str) -> Request {
        Request {
            method: method.into(),
            path: path.into(),
            query: String::new(),
            content_type: content_type.into(),
            body: br#"{"site": "", "signature": ""}"#.to_vec(),
            close: false,
        }
    }

    #[test]
    fn every_path_of_the_document_is_served() {
        let document: Value = serde_json::from_str(OPENAPI).expect("JSON");
        assert_eq!(document["openapi"], "3.1.0");
        let mut routes = 0;
        for (path, methods) in document["paths"].as_object().expect("paths") {
            let path: String = path
                .split('/')
                .map(|part| if part.starts_with('{') { "x" } else { part })
                .collect::<Vec<_>>()
                .join("/");
            for (method, described) in methods.as_object().expect("methods") {
                if method == "parameters" {
                    continue;
                }
                let kind = described["requestBody"]["content"]
                    .as_object()
                    .and_then(|c| c.keys().next().cloned())
                    .unwrap_or_else(|| "application/json".into());
                let request = request(&method.to_uppercase(), &path, &kind);
                route(&request).unwrap_or_else(|e| panic!("{method} {path}: {}", e.text));
                routes += 1;
            }
        }
        assert_eq!(routes, 14);
    }

    #[test]
    fn a_write_a_web_page_could_forge_is_refused() {
        for kind in ["", "text/plain", "application/x-www-form-urlencoded"] {
            let forged = request("POST", "/v1/devices/pc/lines/line/stop", kind);
            assert_eq!(route(&forged).expect_err("refused").status, 415);
        }
    }

    #[test]
    fn requests_are_bounded() {
        let read = |text: &str| {
            let stream = std::io::Cursor::new(text.as_bytes().to_vec());
            read_request(&mut BufReader::new(stream)).map(|r| (r.method, r.path, r.query, r.body))
        };
        let ok = read("GET /v1/devices?a=1 HTTP/1.1\r\nHost: x\r\n\r\n").expect("read");
        assert_eq!(
            (ok.0.as_str(), ok.1.as_str(), ok.2.as_str()),
            ("GET", "/v1/devices", "a=1")
        );
        let status = |text: &str| read(text).err().flatten().map(|e| e.0);
        assert_eq!(
            status("GET / HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n"),
            Some(413)
        );
        assert_eq!(
            status("GET / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n"),
            Some(501)
        );
        let long = format!("GET / HTTP/1.1\r\nA: {}\r\n\r\n", "a".repeat(20_000));
        assert_eq!(status(&long), Some(431));
    }
}
