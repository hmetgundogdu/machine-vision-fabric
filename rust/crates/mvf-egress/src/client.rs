//! A viewer: connects to a gateway by URL and yields its records, whatever the transport.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

use mvf_management::egress::wire::{MAX_RECORD, Record};
use rustls::pki_types::ServerName;
use rustls::{ClientConnection, StreamOwned};

use crate::url::Url;
use crate::ws::{self, opcode};

/// What a viewer needs for `tcps` and `wss`.
#[derive(Debug, Clone)]
pub struct TlsIdentity {
    /// The CA that signed the gateway's certificate.
    pub ca: PathBuf,
    /// This viewer's certificate and key; absent for a gateway that lets anyone in.
    pub certificate: Option<(PathBuf, PathBuf)>,
}

trait Duplex: Read + Write + Send {}
impl<T: Read + Write + Send> Duplex for T {}

/// A connected viewer: an iterator over records.
pub struct Viewer {
    stream: Box<dyn Duplex>,
    /// WebSocket frames being put together; `None` on a plain byte stream.
    parser: Option<ws::Parser>,
}

impl std::fmt::Debug for Viewer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Viewer").finish_non_exhaustive()
    }
}

impl Viewer {
    /// Connects to `url`. A connection that stays silent for `silence` ends with an error.
    pub fn connect(
        url: &Url,
        tls: Option<&TlsIdentity>,
        origin: Option<&str>,
        silence: Duration,
    ) -> Result<Self, String> {
        let tcp =
            TcpStream::connect(crate::gateway::resolve(url)?).map_err(|e| format!("{url}: {e}"))?;
        tcp.set_nodelay(true).map_err(|e| e.to_string())?;
        tcp.set_read_timeout(Some(silence))
            .map_err(|e| e.to_string())?;
        let mut stream: Box<dyn Duplex> = if url.transport.tls {
            let id = tls.ok_or_else(|| format!("{url}: TLS needs the gateway's CA"))?;
            let config = match &id.certificate {
                Some((cert, key)) => mvf_remote::tls::client(&id.ca, cert, key),
                None => mvf_remote::tls::client_anonymous(&id.ca),
            }
            .map_err(|e| format!("TLS: {e}"))?;
            let name = ServerName::try_from(url.host.clone()).map_err(|e| e.to_string())?;
            let conn = ClientConnection::new(config, name).map_err(|e| e.to_string())?;
            let mut s = StreamOwned::new(conn, tcp);
            while s.conn.is_handshaking() {
                s.conn
                    .complete_io(&mut s.sock)
                    .map_err(|e| format!("TLS: {e}"))?;
            }
            Box::new(s)
        } else {
            Box::new(tcp)
        };
        let parser = if url.transport.websocket {
            ws::connect(&mut stream, &url.authority(), origin)?;
            Some(ws::Parser::default())
        } else {
            None
        };
        Ok(Self { stream, parser })
    }

    /// Sends a ping (WebSocket only).
    pub fn ping(&mut self, payload: &[u8]) -> std::io::Result<()> {
        self.stream
            .write_all(&ws::masked(opcode::PING, payload, [7, 1, 5, 9]))?;
        self.stream.flush()
    }

    fn read(&mut self) -> std::io::Result<Option<Record>> {
        let Some(parser) = &mut self.parser else {
            return Record::read(&mut self.stream);
        };
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            match parser
                .take(false, MAX_RECORD)
                .map_err(std::io::Error::other)?
            {
                Some(f) if f.op == opcode::BINARY => {
                    return Ok(Some(Record::from_body(&f.payload)));
                }
                Some(f) if f.op == opcode::CLOSE => return Ok(None),
                Some(_) => continue,
                None => {}
            }
            match self.stream.read(&mut buffer)? {
                0 => return Ok(None),
                n => parser.feed(&buffer[..n]),
            }
        }
    }
}

impl Iterator for Viewer {
    type Item = std::io::Result<Record>;

    fn next(&mut self) -> Option<Self::Item> {
        self.read().transpose()
    }
}
