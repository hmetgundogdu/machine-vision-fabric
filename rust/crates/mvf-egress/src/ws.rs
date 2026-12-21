//! The part of WebSocket (RFC 6455) this stream needs: the opening handshake with Host and Origin
//! checks, binary messages out, and ping and close in.

use std::io::{Read, Write};
use std::net::IpAddr;

use mvf_management::preview::{base64, unbase64};

use crate::url::{is_loopback, split_host};

/// The longest opening request.
const MAX_HEAD: usize = 8 * 1024;
/// The longest message accepted from a viewer. It has nothing to say but ping and close.
const MAX_INCOMING: usize = 64 * 1024;
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Who may open a WebSocket.
#[derive(Debug, Clone, Default)]
pub struct Admission {
    /// Extra host names viewers may use to reach the gateway.
    pub hosts: Vec<String>,
    /// Web origins (`https://panel.example`) whose pages may connect.
    pub origins: Vec<String>,
}

impl Admission {
    /// The `Host` header must name this listener. Otherwise a page of `evil.example`, whose name was
    /// pointed at this address (DNS rebinding), would look like a page of our own.
    fn host(&self, host: &str, local: IpAddr) -> bool {
        let Some((name, _)) = split_host(host) else {
            return false;
        };
        self.hosts.iter().any(|h| h.eq_ignore_ascii_case(name))
            || (local.is_loopback() && is_loopback(name))
            || name.parse::<IpAddr>() == Ok(local)
    }

    /// Browsers name the page that opens a socket, and let any page open one to anywhere: the check
    /// is ours. Pages served from the viewer's own machine are let in; anything else must be listed.
    fn origin(&self, origin: &str) -> bool {
        if self
            .origins
            .iter()
            .any(|o| o.trim_end_matches('/').eq_ignore_ascii_case(origin))
        {
            return true;
        }
        origin
            .strip_prefix("http://")
            .or_else(|| origin.strip_prefix("https://"))
            .and_then(split_host)
            .is_some_and(|(host, _)| is_loopback(host))
    }
}

/// Reads the head of an HTTP message, up to and including the empty line.
fn read_head(s: &mut impl Read) -> Result<String, String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    // One byte at a time: what follows the head belongs to the frames.
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_HEAD {
            return Err("the request is too long".into());
        }
        match s.read(&mut byte) {
            Ok(0) => return Err("closed during the handshake".into()),
            Ok(_) => head.push(byte[0]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("handshake: {e}")),
        }
    }
    String::from_utf8(head).map_err(|_| "the request is not text".into())
}

/// The value of header `name`, if it appears exactly once.
fn header<'a>(head: &'a str, name: &str) -> Result<Option<&'a str>, String> {
    let mut found = head
        .split("\r\n")
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim());
    let first = found.next();
    if found.next().is_some() {
        return Err(format!("{name} is given twice"));
    }
    Ok(first)
}

fn accept_key(key: &str) -> String {
    let digest = ring::digest::digest(
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        format!("{key}{GUID}").as_bytes(),
    );
    base64(digest.as_ref())
}

/// Answers a viewer's opening request, or refuses it and says why.
pub fn accept<S: Read + Write>(
    s: &mut S,
    admission: &Admission,
    local: IpAddr,
) -> Result<(), String> {
    let head = read_head(s)?;
    let checked = check(&head, admission, local);
    let reply = match &checked {
        Ok(key) => format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            accept_key(key)
        ),
        Err((status, why)) => format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\nSec-WebSocket-Version: 13\r\n\r\n{why}\n",
            why.len() + 1
        ),
    };
    let sent = s.write_all(reply.as_bytes()).and_then(|()| s.flush());
    checked.map_err(|(_, why)| why)?;
    sent.map_err(|e| e.to_string())
}

fn check(
    head: &str,
    admission: &Admission,
    local: IpAddr,
) -> Result<String, (&'static str, String)> {
    const BAD: &str = "400 Bad Request";
    const FORBIDDEN: &str = "403 Forbidden";
    let get = |name: &str| header(head, name).map_err(|e| (BAD, e));
    let bad = |why: &str| (BAD, why.to_string());
    let mut request = head.split("\r\n").next().unwrap_or_default().split(' ');
    if request.next() != Some("GET") || request.nth(1) != Some("HTTP/1.1") {
        return Err(bad("this port speaks WebSocket"));
    }
    // Before anything else: who asks, and under which name they found us.
    let host = get("Host")?.ok_or_else(|| bad("no Host"))?;
    if !admission.host(host, local) {
        return Err((
            FORBIDDEN,
            format!("host {host:?} is not this gateway (`--allow-host`)"),
        ));
    }
    if let Some(origin) = get("Origin")?
        && !admission.origin(origin)
    {
        return Err((
            FORBIDDEN,
            format!("pages of {origin:?} may not connect (`--allow-origin`)"),
        ));
    }
    let has = |v: Option<&str>, token: &str| {
        v.is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
    };
    if !has(get("Upgrade")?, "websocket") || !has(get("Connection")?, "upgrade") {
        return Err(bad("this port speaks WebSocket"));
    }
    if get("Sec-WebSocket-Version")? != Some("13") {
        return Err(("426 Upgrade Required", "WebSocket version 13 only".into()));
    }
    let key = get("Sec-WebSocket-Key")?.unwrap_or_default();
    if unbase64(key).is_none_or(|k| k.len() != 16) {
        return Err(bad("no valid Sec-WebSocket-Key"));
    }
    Ok(key.to_string())
}

/// Opens a WebSocket as a viewer.
pub fn connect<S: Read + Write>(s: &mut S, host: &str, origin: Option<&str>) -> Result<(), String> {
    let mut nonce = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut nonce)
        .map_err(|_| "no random numbers")?;
    let key = base64(&nonce);
    let origin = origin.map_or_else(String::new, |o| format!("Origin: {o}\r\n"));
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n{origin}\r\n"
    );
    s.write_all(request.as_bytes())
        .and_then(|()| s.flush())
        .map_err(|e| e.to_string())?;
    let head = read_head(s)?;
    let status = head.split("\r\n").next().unwrap_or_default();
    if status.split(' ').nth(1) != Some("101") {
        let length = header(&head, "Content-Length")?
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let mut why = String::new();
        let _ = Read::by_ref(s)
            .take(length.min(1024))
            .read_to_string(&mut why);
        return Err(format!("refused: {status}: {}", why.trim()));
    }
    if header(&head, "Sec-WebSocket-Accept")? != Some(accept_key(&key).as_str()) {
        return Err("the server did not prove it speaks WebSocket".into());
    }
    Ok(())
}

/// Frame kinds.
pub mod opcode {
    /// A continued message.
    pub const CONTINUATION: u8 = 0;
    /// Text.
    pub const TEXT: u8 = 1;
    /// Binary.
    pub const BINARY: u8 = 2;
    /// Close.
    pub const CLOSE: u8 = 8;
    /// Ping.
    pub const PING: u8 = 9;
    /// Pong.
    pub const PONG: u8 = 10;
}

/// The head of a final, unmasked frame of `len` bytes, as a server sends it.
pub fn frame_head(op: u8, len: usize) -> Vec<u8> {
    let mut head = vec![0x80 | op];
    match len {
        0..=125 => head.push(len as u8),
        126..=0xFFFF => {
            head.push(126);
            head.extend_from_slice(&(len as u16).to_be_bytes());
        }
        _ => {
            head.push(127);
            head.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    head
}

/// A masked frame, as a client sends it.
pub fn masked(op: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut f = frame_head(op, payload.len());
    f[1] |= 0x80;
    f.extend_from_slice(&mask);
    f.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
    f
}

/// What a peer sent.
#[derive(Debug, PartialEq, Eq)]
pub struct Incoming {
    /// Frame kind.
    pub op: u8,
    /// Unmasked payload.
    pub payload: Vec<u8>,
}

/// Takes frames apart as their bytes come in.
#[derive(Debug, Default)]
pub struct Parser(Vec<u8>);

impl Parser {
    /// Adds received bytes.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    /// The next complete frame from a viewer, or why the connection must end.
    pub fn incoming(&mut self) -> Result<Option<Incoming>, String> {
        self.take(true, MAX_INCOMING)
    }

    /// The next complete frame of at most `max` bytes; `mask` says whether frames must be masked
    /// (a client's) or must not (a server's).
    pub fn take(&mut self, mask: bool, max: usize) -> Result<Option<Incoming>, String> {
        let b = &self.0;
        let (Some(&first), Some(&second)) = (b.first(), b.get(1)) else {
            return Ok(None);
        };
        let op = first & 0x0F;
        if first & 0x70 != 0 {
            return Err("reserved bits are set".into());
        }
        if (second & 0x80 != 0) != mask {
            return Err("wrong masking".into());
        }
        let short = usize::from(second & 0x7F);
        if op >= 8 && (short > 125 || first & 0x80 == 0) {
            return Err("a control frame is short and whole".into());
        }
        let extended = match short {
            126 => 2,
            127 => 8,
            _ => 0,
        };
        let Some(size) = b.get(2..2 + extended) else {
            return Ok(None);
        };
        let len = if extended == 0 {
            short as u64
        } else {
            size.iter().fold(0u64, |n, b| (n << 8) | u64::from(*b))
        };
        if len > max as u64 {
            return Err(format!("a message of {len} bytes"));
        }
        let start = 2 + extended + if mask { 4 } else { 0 };
        let end = start + len as usize;
        if b.len() < end {
            return Ok(None);
        }
        let mut payload = b[start..end].to_vec();
        if mask {
            let key = [b[start - 4], b[start - 3], b[start - 2], b[start - 1]];
            for (p, m) in payload.iter_mut().zip(key.iter().cycle()) {
                *p ^= m;
            }
        }
        self.0.drain(..end);
        Ok(Some(Incoming { op, payload }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Peer {
        request: std::io::Cursor<Vec<u8>>,
        reply: Vec<u8>,
    }

    impl Read for Peer {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.request.read(b)
        }
    }

    impl Write for Peer {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.reply.extend_from_slice(b);
            Ok(b.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    const LOCAL: &str = "127.0.0.1";

    /// `(status, outcome)` of an opening request with these headers.
    fn open(headers: &str, admission: &Admission, local: &str) -> (String, Result<(), String>) {
        let request = format!("GET / HTTP/1.1\r\n{headers}\r\n");
        let mut p = Peer {
            request: std::io::Cursor::new(request.into_bytes()),
            reply: Vec::new(),
        };
        let r = accept(&mut p, admission, local.parse().expect("ip"));
        let reply = String::from_utf8(p.reply).expect("text");
        (reply.split(' ').nth(1).unwrap_or_default().into(), r)
    }

    fn ask(host: &str, origin: Option<&str>) -> String {
        let origin = origin.map_or_else(String::new, |o| format!("Origin: {o}\r\n"));
        format!(
            "Host: {host}\r\n{origin}Upgrade: WebSocket\r\nConnection: keep-alive, Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n"
        )
    }

    #[test]
    fn the_accept_key_is_the_one_in_the_rfc() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn only_our_own_names_and_local_pages_get_in() {
        let none = Admission::default();
        let listed = Admission {
            hosts: vec!["panel-07".into()],
            origins: vec!["https://panel.example".into()],
        };
        let external = "192.0.2.7";
        for (host, origin, admission, local, status) in [
            ("localhost:8091", None, &none, LOCAL, "101"),
            (
                "127.0.0.1:8091",
                Some("http://localhost:5173"),
                &none,
                LOCAL,
                "101",
            ),
            ("[::1]:8091", Some("https://127.0.0.1"), &none, "::1", "101"),
            // DNS rebinding: the page and the host are the attacker's name for our address.
            (
                "evil.example:8091",
                Some("http://evil.example:8091"),
                &none,
                LOCAL,
                "403",
            ),
            (
                "localhost:8091",
                Some("https://evil.example"),
                &none,
                LOCAL,
                "403",
            ),
            (
                "localhost:8091",
                Some("http://localhost.evil.example"),
                &none,
                LOCAL,
                "403",
            ),
            (
                "localhost:8091",
                Some("http://localhost@evil.example"),
                &none,
                LOCAL,
                "403",
            ),
            ("localhost:8091", Some("null"), &none, LOCAL, "403"),
            ("localhost:8091", Some("file://"), &none, LOCAL, "403"),
            // On an outside address: that address, or a listed name.
            ("192.0.2.7:8443", None, &none, external, "101"),
            ("localhost:8443", None, &none, external, "403"),
            ("panel-07:8443", None, &none, external, "403"),
            (
                "PANEL-07:8443",
                Some("https://panel.example"),
                &listed,
                external,
                "101",
            ),
            (
                "panel-07:8443",
                Some("http://panel.example"),
                &listed,
                external,
                "403",
            ),
            (
                "panel-07:8443",
                Some("https://panel.example:444"),
                &listed,
                external,
                "403",
            ),
        ] {
            let (got, r) = open(&ask(host, origin), admission, local);
            assert_eq!(got, status, "{host} {origin:?} on {local}: {r:?}");
            assert_eq!(r.is_ok(), status == "101");
        }
    }

    #[test]
    fn a_request_that_is_not_a_websocket_is_refused() {
        let a = Admission::default();
        let good = ask("localhost", None);
        for (broken, status) in [
            (good.replace("Host: localhost\r\n", ""), "400"),
            (good.clone() + "Host: evil.example\r\n", "400"),
            (good.replace("Upgrade: WebSocket\r\n", ""), "400"),
            (good.replace("Version: 13", "Version: 8"), "426"),
            (good.replace("dGhlIHNhbXBsZSBub25jZQ==", "short"), "400"),
        ] {
            let (got, r) = open(&broken, &a, LOCAL);
            assert_eq!(got, status, "{broken}");
            assert!(r.is_err());
        }
        assert!(open(&"X: y\r\n".repeat(3000), &a, LOCAL).1.is_err());
    }

    #[test]
    fn frames_of_every_size_survive_and_arrive_in_pieces() {
        for len in [0, 1, 125, 126, 127, 0xFFFF, 0x1_0000] {
            let payload: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let wire = masked(opcode::BINARY, &payload, [1, 2, 3, 4]);
            let mut p = Parser::default();
            let mut got = None;
            for piece in wire.chunks(7919) {
                assert_eq!(got, None);
                p.feed(piece);
                got = p.incoming().expect("frame");
            }
            let got = got.expect("whole");
            assert_eq!((got.op, got.payload == payload), (opcode::BINARY, true));
            let mut server = Parser::default();
            server.feed(&frame_head(opcode::BINARY, len));
            server.feed(&payload);
            let got = server.take(false, 1 << 20).expect("frame").expect("whole");
            assert_eq!(got.payload, payload);
        }
    }

    #[test]
    fn broken_frames_end_the_connection() {
        for bad in [
            frame_head(opcode::BINARY, 3),                  // not masked
            vec![0xC2, 0x80, 0, 0, 0, 0],                   // reserved bit
            vec![0x09, 0x80, 0, 0, 0, 0],                   // a control frame in parts
            vec![0x89, 0xFE, 0, 126, 0, 0, 0, 0],           // a long control frame
            vec![0x82, 0xFF, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0], // absurd length
        ] {
            let mut p = Parser::default();
            p.feed(&bad);
            assert!(p.incoming().is_err(), "{bad:?}");
        }
    }
}
