//! `tcp://host:port`, `ws://…`, `tcps://…`, `wss://…`.

use std::net::IpAddr;
use std::str::FromStr;

/// How records travel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transport {
    /// Inside TLS.
    pub tls: bool,
    /// As WebSocket messages; otherwise a length-prefixed byte stream.
    pub websocket: bool,
}

/// A listener's or server's address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    /// Transport.
    pub transport: Transport,
    /// Host name or IP address, without brackets.
    pub host: String,
    /// Port.
    pub port: u16,
}

impl Url {
    /// The scheme.
    pub fn scheme(&self) -> &'static str {
        match (self.transport.tls, self.transport.websocket) {
            (false, false) => "tcp",
            (false, true) => "ws",
            (true, false) => "tcps",
            (true, true) => "wss",
        }
    }

    /// `host:port`, with brackets around an IPv6 address.
    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

impl std::fmt::Display for Url {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}://{}", self.scheme(), self.authority())
    }
}

impl FromStr for Url {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let bad = |why: &str| format!("{s:?}: {why} (tcp|ws|tcps|wss://host:port)");
        let (scheme, rest) = s.split_once("://").ok_or_else(|| bad("no scheme"))?;
        let (tls, websocket) = match scheme {
            "tcp" => (false, false),
            "ws" => (false, true),
            "tcps" => (true, false),
            "wss" => (true, true),
            _ => return Err(bad("unknown scheme")),
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (host, port) = split_host(rest).ok_or_else(|| bad("not host:port"))?;
        let port = port.ok_or_else(|| bad("no port"))?;
        Ok(Self {
            transport: Transport { tls, websocket },
            host: host.to_string(),
            port,
        })
    }
}

/// `host`, `host:port`, `[v6]` or `[v6]:port`.
pub fn split_host(s: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        host.parse::<std::net::Ipv6Addr>().ok()?;
        match tail {
            "" => (host, None),
            t => (host, Some(t.strip_prefix(':')?)),
        }
    } else {
        match s.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (s, None),
        }
    };
    if host.is_empty() || host.contains(['/', '@', '?', '#', ' ']) {
        return None;
    }
    Some(match port {
        Some(p) => (host, Some(p.parse().ok()?)),
        None => (host, None),
    })
}

/// Whether `host` names this machine only.
pub fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|a| a.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_read_and_written() {
        for (text, scheme, host, port) in [
            ("tcp://127.0.0.1:9000", "tcp", "127.0.0.1", 9000),
            ("ws://localhost:1/", "ws", "localhost", 1),
            ("tcps://[::1]:8", "tcps", "::1", 8),
            ("wss://panel-07:443", "wss", "panel-07", 443),
        ] {
            let u: Url = text.parse().expect(text);
            assert_eq!((u.scheme(), u.host.as_str(), u.port), (scheme, host, port));
            assert_eq!(u.to_string(), text.trim_end_matches('/'));
        }
        for bad in [
            "127.0.0.1:9000",
            "udp://127.0.0.1:1",
            "ws://host",
            "ws://:80",
            "ws://a@b:80",
            "ws://h:99999",
            "ws://[nope]:1",
            "ws://h:1/path",
        ] {
            assert!(bad.parse::<Url>().is_err(), "{bad}");
        }
        assert!(is_loopback("LOCALHOST") && is_loopback("127.9.9.9") && is_loopback("::1"));
        assert!(!is_loopback("0.0.0.0") && !is_loopback("localhost.evil.example"));
    }
}
