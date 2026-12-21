//! The gateway: one reader of the runtime's local egress stream, any number of listeners and viewers.
//!
//! - **The line never waits.** The runtime hands records to this process through a bounded outbox, and
//!   this process hands them to every viewer through another one. A slow viewer loses its oldest
//!   records; the loss is counted, logged and visible to it as a gap in the sequence.
//! - **Nothing is read while nobody watches.** The gateway attaches to the runtime with its first
//!   viewer and lets go after its last, so an unwatched run costs nothing.
//! - **It follows the runtime.** When the runtime restarts, viewers stay connected and get the new
//!   run's graph and records.

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mvf_management::Role;
use mvf_management::egress::wire::Record;
use mvf_management::egress::{Next, Outbox};
use mvf_remote::AccessList;
use rustls::{ServerConfig, ServerConnection, StreamOwned};

use crate::url::{Transport, Url};
use crate::ws::{self, Admission, opcode};

/// Certificates for `tcps` and `wss` (a directory made by `mvf-remote pki init`).
#[derive(Debug, Clone)]
pub struct Pki {
    /// The directory.
    pub dir: PathBuf,
    /// Let viewers in without a client certificate. They see everything that is published.
    pub anonymous: bool,
}

/// Gateway settings.
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    /// Where to listen. Nothing listens unless it is named here.
    pub listen: Vec<Url>,
    /// Local endpoint of the runtime. `None`: the only runtime registered for this user.
    pub endpoint: Option<String>,
    /// End with the runtime at `endpoint` instead of waiting for the next one.
    pub until_end: bool,
    /// Where runtimes register themselves (default: this user's runtime directory).
    pub runtime_dir: Option<PathBuf>,
    /// TLS identity and client policy.
    pub pki: Option<Pki>,
    /// Allow `tcp` and `ws` on an address other machines can reach.
    pub allow_plaintext: bool,
    /// Who may open a WebSocket.
    pub admission: Admission,
    /// Viewers at once (default 16).
    pub max_clients: usize,
    /// Bytes kept for a viewer that falls behind (default 8 MiB).
    pub client_bytes: usize,
    /// Limit for TLS and WebSocket handshakes (default 5 s).
    pub handshake_timeout: Duration,
    /// A viewer that takes nothing for this long is disconnected (default 10 s).
    pub write_timeout: Duration,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            listen: Vec::new(),
            endpoint: None,
            until_end: false,
            runtime_dir: None,
            pki: None,
            allow_plaintext: false,
            admission: Admission::default(),
            max_clients: 16,
            client_bytes: 8 << 20,
            handshake_timeout: Duration::from_secs(5),
            write_timeout: Duration::from_secs(10),
        }
    }
}

/// Counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GatewayStats {
    /// Viewers connected now.
    pub connected: usize,
    /// Viewers admitted so far.
    pub admitted: u64,
    /// Connections refused.
    pub refused: u64,
    /// Records received from the runtime.
    pub received: u64,
    /// Records sent, over all viewers.
    pub sent: u64,
    /// Records dropped for slow viewers.
    pub dropped: u64,
}

#[derive(Debug)]
struct Seat {
    outbox: Arc<Outbox>,
    /// May see published outputs, not only state.
    payloads: bool,
}

#[derive(Debug, Default)]
struct Room {
    seats: Vec<Seat>,
    /// The current run's graph. Absent while no runtime is attached.
    shape: Option<Record>,
}

#[derive(Debug, Default)]
struct Shared {
    room: Mutex<Room>,
    stop: AtomicBool,
    connected: AtomicUsize,
    admitted: AtomicU64,
    refused: AtomicU64,
    received: AtomicU64,
    sent: AtomicU64,
    dropped: AtomicU64,
}

impl Shared {
    fn room(&self) -> MutexGuard<'_, Room> {
        self.room.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Hands a record to every viewer.
    fn deliver(&self, record: &Record) {
        self.received.fetch_add(1, Ordering::Relaxed);
        let mut room = self.room();
        if record.is_topology() {
            room.shape = Some(record.clone());
        }
        let mut state = None;
        for seat in &room.seats {
            if seat.payloads {
                seat.outbox.push(record);
            } else {
                seat.outbox
                    .push(state.get_or_insert_with(|| record.without_payload()));
            }
        }
    }
}

/// A running gateway. Dropping it stops listening and closes its viewers.
#[derive(Debug)]
pub struct Gateway {
    urls: Vec<Url>,
    config: Arc<GatewayConfig>,
    shared: Arc<Shared>,
}

fn log(message: impl std::fmt::Display) {
    eprintln!("mvf-egress: {message}");
}

/// Refuses a configuration that would expose the stream without saying so.
fn exposure(config: &GatewayConfig, url: &Url, address: IpAddr) -> Result<(), String> {
    if address.is_loopback() || url.transport.tls || config.allow_plaintext {
        return Ok(());
    }
    Err(format!(
        "{url}: other machines can reach this address and the stream is not encrypted; use {}, or add --allow-plaintext if everyone on that network may see it",
        if url.transport.websocket {
            "wss"
        } else {
            "tcps"
        }
    ))
}

impl Gateway {
    /// Opens every listener, or none.
    pub fn start(config: GatewayConfig) -> Result<Self, String> {
        if config.listen.is_empty() {
            return Err("nothing to listen on".into());
        }
        let tls = match &config.pki {
            None => None,
            Some(p) => {
                let (cert, key) = (p.dir.join("server.pem"), p.dir.join("server.key"));
                let made = if p.anonymous {
                    mvf_remote::tls::server_anonymous(&cert, &key)
                } else {
                    // Fail now, not at the first viewer.
                    AccessList::load(&p.dir.join("access.json"))
                        .and_then(|_| mvf_remote::tls::server(&p.dir.join("ca.pem"), &cert, &key))
                };
                Some(made.map_err(|e| format!("{}: {e}", p.dir.display()))?)
            }
        };
        let mut open = Vec::new();
        for url in &config.listen {
            let address = url
                .authority()
                .to_socket_addrs()
                .ok()
                .and_then(|mut a| a.next())
                .ok_or_else(|| format!("{url}: not an address of this machine"))?;
            exposure(&config, url, address.ip())?;
            let tls = match (url.transport.tls, &tls) {
                (false, _) => None,
                (true, Some(t)) => Some(t.clone()),
                (true, None) => {
                    return Err(format!(
                        "{url}: TLS needs certificates (`mvf-remote pki init`, then --pki DIR)"
                    ));
                }
            };
            let listener = TcpListener::bind(address).map_err(|e| format!("{url}: {e}"))?;
            let port = listener.local_addr().map_err(|e| e.to_string())?.port();
            open.push((
                listener,
                tls,
                Url {
                    port,
                    ..url.clone()
                },
            ));
        }
        let shared = Arc::new(Shared::default());
        let config = Arc::new(config);
        let urls = open.iter().map(|(_, _, u)| u.clone()).collect();
        let gateway = Self {
            urls,
            config: config.clone(),
            shared: shared.clone(),
        };
        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
            std::thread::Builder::new()
                .name(name.into())
                .spawn(f)
                .map(drop)
                .map_err(|e| e.to_string())
        };
        for (listener, tls, url) in open {
            let (shared, config) = (shared.clone(), config.clone());
            spawn(
                "mvf-egress-listen",
                Box::new(move || accept(&listener, tls.as_ref(), &url, &config, &shared)),
            )?;
        }
        spawn(
            "mvf-egress-source",
            Box::new(move || follow(&config, &shared)),
        )?;
        Ok(gateway)
    }

    /// Where it listens, with the real port for port 0.
    pub fn urls(&self) -> &[Url] {
        &self.urls
    }

    /// Whether the runtime this gateway was started for is gone (see [`GatewayConfig::until_end`]).
    pub fn ended(&self) -> bool {
        let c = &self.config;
        let (true, Some(endpoint)) = (c.until_end, &c.endpoint) else {
            return false;
        };
        let dir = c
            .runtime_dir
            .clone()
            .or_else(|| mvf_management::runtime_dir().ok());
        dir.is_some_and(|d| {
            !mvf_management::list(&d)
                .iter()
                .any(|i| &i.endpoint == endpoint)
        })
    }

    /// Counters.
    pub fn stats(&self) -> GatewayStats {
        let s = &self.shared;
        let waiting: u64 = s.room().seats.iter().map(|c| c.outbox.dropped()).sum();
        GatewayStats {
            connected: s.connected.load(Ordering::Relaxed),
            admitted: s.admitted.load(Ordering::Relaxed),
            refused: s.refused.load(Ordering::Relaxed),
            received: s.received.load(Ordering::Relaxed),
            sent: s.sent.load(Ordering::Relaxed),
            dropped: s.dropped.load(Ordering::Relaxed) + waiting,
        }
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        for seat in &self.shared.room().seats {
            seat.outbox.close();
        }
        for url in &self.urls {
            // Wakes the blocked accept.
            let host = match url.host.as_str() {
                "0.0.0.0" => "127.0.0.1",
                "::" => "::1",
                h => h,
            };
            let _ = TcpStream::connect((host, url.port));
        }
    }
}

// ---- the runtime's side ------------------------------------------------------------------------

fn local_endpoint(config: &GatewayConfig) -> Result<String, String> {
    if let Some(e) = &config.endpoint {
        return Ok(e.clone());
    }
    let dir = match &config.runtime_dir {
        Some(d) => d.clone(),
        None => mvf_management::runtime_dir().map_err(|e| e.to_string())?,
    };
    match mvf_management::list(&dir).as_slice() {
        [one] => Ok(one.endpoint.clone()),
        [] => Err("no runtime is running".into()),
        _ => Err("several runtimes are registered; name one with --endpoint".into()),
    }
}

/// Reads the runtime's stream while somebody watches, over and over.
fn follow(config: &GatewayConfig, shared: &Shared) {
    let mut said = String::new();
    while !shared.stopping() {
        if shared.room().seats.is_empty() {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        let outcome = read_run(config, shared);
        shared.room().shape = None;
        match outcome {
            Ok(()) => said.clear(),
            Err(why) => {
                if why != said {
                    log(format!("waiting for a run: {why}"));
                    said = why;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

fn read_run(config: &GatewayConfig, shared: &Shared) -> Result<(), String> {
    let endpoint = local_endpoint(config)?;
    let client = mvf_management::Client::connect(&endpoint, "mvf-egress")
        .map_err(|e| format!("{endpoint}: {e}"))?;
    let run = client.runtime()["pipeline"].as_str().map(str::to_string);
    let run = run.unwrap_or_default();
    let stream = client.egress().map_err(|e| e.to_string())?;
    log(format!("reading run {run:?}"));
    let mut alone: Option<Instant> = None;
    for record in stream {
        shared.deliver(&record.map_err(|e| e.to_string())?);
        if shared.stopping() {
            return Ok(());
        }
        // A viewer that reloads its page is back in a moment: do not let go at once.
        if !shared.room().seats.is_empty() {
            alone = None;
        } else if alone.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(2) {
            log("nobody is watching: detached from the run");
            return Ok(());
        }
    }
    Err(format!("run {run:?} ended"))
}

// ---- the viewers' side -------------------------------------------------------------------------

fn accept(
    listener: &TcpListener,
    tls: Option<&Arc<ServerConfig>>,
    url: &Url,
    config: &Arc<GatewayConfig>,
    shared: &Arc<Shared>,
) {
    for tcp in listener.incoming() {
        if shared.stopping() {
            return;
        }
        let Ok(tcp) = tcp else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        let peer = tcp.peer_addr().map_or("?".into(), |a| a.to_string());
        if shared.connected.fetch_add(1, Ordering::AcqRel) >= config.max_clients {
            shared.connected.fetch_sub(1, Ordering::AcqRel);
            shared.refused.fetch_add(1, Ordering::Relaxed);
            log(format!(
                "refused {peer}: {} viewers already",
                config.max_clients
            ));
            continue;
        }
        let (tls, config, mine) = (tls.cloned(), config.clone(), shared.clone());
        let transport = url.transport;
        let spawned = std::thread::Builder::new()
            .name("mvf-egress-viewer".into())
            .spawn(move || {
                // A bug with one viewer must not reach the others.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    serve(tcp, &peer, transport, tls, &config, &mine)
                }));
                if let Ok(Err(why)) = result {
                    mine.refused.fetch_add(1, Ordering::Relaxed);
                    log(format!("refused {peer}: {why}"));
                }
                mine.connected.fetch_sub(1, Ordering::AcqRel);
            });
        if spawned.is_err() {
            shared.connected.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// A viewer's connection, with or without TLS.
trait Stream: Read + Write {
    fn tcp(&self) -> &TcpStream;
}

impl Stream for TcpStream {
    fn tcp(&self) -> &TcpStream {
        self
    }
}

impl Stream for StreamOwned<ServerConnection, TcpStream> {
    fn tcp(&self) -> &TcpStream {
        &self.sock
    }
}

/// Handshakes, then serves records until the viewer leaves. `Err` means it was never let in.
fn serve(
    tcp: TcpStream,
    peer: &str,
    transport: Transport,
    tls: Option<Arc<ServerConfig>>,
    config: &GatewayConfig,
    shared: &Shared,
) -> Result<(), String> {
    let text = |e: std::io::Error| e.to_string();
    let local = tcp.local_addr().map_err(text)?.ip().to_canonical();
    tcp.set_nodelay(true).map_err(text)?;
    tcp.set_read_timeout(Some(config.handshake_timeout))
        .map_err(text)?;
    tcp.set_write_timeout(Some(config.handshake_timeout))
        .map_err(text)?;
    let mut who = "a viewer".to_string();
    let mut payloads = true;
    let mut stream: Box<dyn Stream> = match tls {
        None => Box::new(tcp),
        Some(tls) => {
            let conn = ServerConnection::new(tls).map_err(|e| e.to_string())?;
            let mut s = StreamOwned::new(conn, tcp);
            while s.conn.is_handshaking() {
                s.conn
                    .complete_io(&mut s.sock)
                    .map_err(|e| format!("TLS: {e}"))?;
            }
            if let Some(p) = config.pki.as_ref().filter(|p| !p.anonymous) {
                let (name, role) = admit(&s, p)?;
                payloads = role >= Role::Previewer;
                who = format!("{name} ({})", role.as_str());
            }
            Box::new(s)
        }
    };
    if transport.websocket {
        ws::accept(&mut stream, &config.admission, local)?;
    }
    stream
        .tcp()
        .set_write_timeout(Some(config.write_timeout))
        .and_then(|()| {
            stream
                .tcp()
                .set_read_timeout(Some(Duration::from_millis(1)))
        })
        .map_err(text)?;

    let outbox = Arc::new(Outbox::new(config.client_bytes));
    {
        // In one step: the viewer gets the graph first and misses nothing after it.
        let mut room = shared.room();
        if let Some(shape) = &room.shape {
            outbox.push(shape);
        }
        room.seats.push(Seat {
            outbox: outbox.clone(),
            payloads,
        });
    }
    shared.admitted.fetch_add(1, Ordering::Relaxed);
    let sees = if payloads { "" } else { ", state only" };
    log(format!("{peer}: {who} watches{sees}"));
    let mut sent = 0;
    let why = pump(&mut *stream, transport, peer, &outbox, shared, &mut sent);
    shared
        .room()
        .seats
        .retain(|s| !Arc::ptr_eq(&s.outbox, &outbox));
    shared
        .dropped
        .fetch_add(outbox.dropped(), Ordering::Relaxed);
    let dropped = outbox.dropped();
    log(format!(
        "{peer}: {why}; {sent} records sent, {dropped} dropped"
    ));
    Ok(())
}

/// The name and role of a viewer's certificate. The list is read again for every connection, so a
/// revocation counts at once.
fn admit(
    s: &StreamOwned<ServerConnection, TcpStream>,
    pki: &Pki,
) -> Result<(String, Role), String> {
    let certificate = s
        .conn
        .peer_certificates()
        .and_then(|c| c.first())
        .ok_or("no client certificate")?;
    let fingerprint = mvf_remote::pki::fingerprint(certificate.as_ref());
    AccessList::load(&pki.dir.join("access.json"))
        .map_err(|e| format!("access list: {e}"))?
        .admit(&fingerprint)
        .map_err(|r| format!("{r:?} certificate {fingerprint}"))
}

/// Sends what the outbox holds and listens for the viewer leaving. Returns why it ended.
fn pump(
    s: &mut dyn Stream,
    transport: Transport,
    peer: &str,
    outbox: &Outbox,
    shared: &Shared,
    sent: &mut u64,
) -> String {
    const LOOK: Duration = Duration::from_millis(100);
    let mut parser = ws::Parser::default();
    let mut look = Instant::now();
    let (mut told, mut told_at) = (0, Instant::now());
    loop {
        let next = outbox.next(LOOK);
        let result = match &next {
            Next::Idle => Ok(()),
            Next::Closed => {
                if transport.websocket {
                    // 1001: going away.
                    let _ = message(s, opcode::CLOSE, &1001u16.to_be_bytes());
                }
                return "the gateway stops".into();
            }
            Next::Record(r) => {
                *sent += 1;
                shared.sent.fetch_add(1, Ordering::Relaxed);
                if transport.websocket {
                    message(s, opcode::BINARY, r.body())
                } else {
                    s.write_all(r.framed()).and_then(|()| s.flush())
                }
            }
        };
        if let Err(e) = result {
            return match e.kind() {
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                    "took nothing for too long".into()
                }
                _ => format!("left ({e})"),
            };
        }
        let dropped = outbox.dropped();
        if dropped > told && told_at.elapsed() > Duration::from_secs(5) {
            log(format!(
                "{peer}: too slow, {dropped} records dropped so far"
            ));
            (told, told_at) = (dropped, Instant::now());
        }
        if look.elapsed() >= LOOK {
            look = Instant::now();
            if let Err(why) = listen(s, transport, &mut parser) {
                return why;
            }
        }
    }
}

fn message(s: &mut dyn Stream, op: u8, payload: &[u8]) -> std::io::Result<()> {
    s.write_all(&ws::frame_head(op, payload.len()))?;
    s.write_all(payload)?;
    s.flush()
}

/// Looks at what the viewer sent, if anything: pings and goodbyes.
fn listen(s: &mut dyn Stream, transport: Transport, parser: &mut ws::Parser) -> Result<(), String> {
    use std::io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
    let mut buffer = [0u8; 4096];
    match s.read(&mut buffer) {
        Ok(0) => return Err("left".into()),
        Ok(n) if transport.websocket => parser.feed(&buffer[..n]),
        Ok(_) => return Ok(()), // a TCP viewer has nothing to say
        Err(e) if matches!(e.kind(), WouldBlock | TimedOut | Interrupted) => return Ok(()),
        Err(e) => return Err(format!("left ({e})")),
    }
    loop {
        match parser.incoming() {
            Ok(None) => return Ok(()),
            Ok(Some(f)) => match f.op {
                opcode::PING => {
                    message(s, opcode::PONG, &f.payload).map_err(|e| format!("left ({e})"))?;
                }
                opcode::CLOSE => {
                    let code = f.payload.get(..2).unwrap_or_default();
                    let _ = message(s, opcode::CLOSE, code);
                    return Err("left".into());
                }
                _ => {}
            },
            Err(why) => {
                // 1002: protocol error.
                let _ = message(s, opcode::CLOSE, &1002u16.to_be_bytes());
                return Err(format!("broke the protocol: {why}"));
            }
        }
    }
}

/// The socket address of a URL, for a viewer.
pub(crate) fn resolve(url: &Url) -> Result<SocketAddr, String> {
    url.authority()
        .to_socket_addrs()
        .map_err(|e| format!("{url}: {e}"))?
        .next()
        .ok_or_else(|| format!("{url}: no address"))
}
