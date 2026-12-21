//! The egress record format, version 2: byte for byte what the .NET runtime sent, so its viewers keep
//! working (`protocol/egress-v2.md`). Little-endian, one record type with three kinds.

use std::sync::Arc;

use mvf_engine::{Classification, Descriptor, ElementType, MediaType, Value};
use serde_json::json;

/// `EG` as a little-endian u16.
pub const MAGIC: u16 = 0x4745;
/// The version this encoder writes.
pub const VERSION: u8 = 2;
/// The oldest version [`decode`] reads (1 has no topology).
pub const MIN_VERSION: u8 = 1;
/// The largest record accepted from a peer.
pub const MAX_RECORD: usize = 64 << 20;
/// Size of a payload's descriptor header.
pub const DESCRIPTOR: usize = 192;

const CYCLE: u8 = 0;
const NODE: u8 = 1;
const TOPOLOGY: u8 = 2;
/// magic, version, kind, run id, cycle index, sequence.
const HEADER: usize = 28;

/// One encoded record. Cloning shares the bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record(Arc<Vec<u8>>);

impl Record {
    /// With the `u32` length prefix, as a byte stream (TCP) carries it.
    pub fn framed(&self) -> &[u8] {
        &self.0
    }

    /// Without it, as a WebSocket message carries it.
    pub fn body(&self) -> &[u8] {
        &self.0[4..]
    }

    /// Whether this is the graph's shape.
    pub fn is_topology(&self) -> bool {
        self.body().get(3) == Some(&TOPOLOGY)
    }

    /// A record from its body.
    pub fn from_body(body: &[u8]) -> Self {
        let mut bytes = Vec::with_capacity(4 + body.len());
        bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
        bytes.extend_from_slice(body);
        Self(Arc::new(bytes))
    }

    /// Reads one length-prefixed record; `None` at a clean end of stream.
    pub fn read(r: &mut impl std::io::Read) -> std::io::Result<Option<Self>> {
        let mut prefix = [0u8; 4];
        let mut got = 0;
        while got < 4 {
            match r.read(&mut prefix[got..]) {
                Ok(0) if got == 0 => return Ok(None),
                Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        let len = u32::from_le_bytes(prefix) as usize;
        if !(HEADER..=MAX_RECORD).contains(&len) {
            return Err(std::io::Error::other(format!(
                "implausible record of {len} bytes"
            )));
        }
        let mut bytes = vec![0u8; 4 + len];
        bytes[..4].copy_from_slice(&prefix);
        r.read_exact(&mut bytes[4..])?;
        Ok(Some(Self(Arc::new(bytes))))
    }

    /// Where the `has payload` byte is, when it is set.
    fn payload_flag(&self) -> Option<usize> {
        let body = self.body();
        if *body.get(3)? != NODE {
            return None;
        }
        let mut at = HEADER;
        for _ in 0..2 {
            at += 2 + usize::from(u16::from_le_bytes([*body.get(at)?, *body.get(at + 1)?]));
        }
        at += 17; // duration, flags, size
        (*body.get(at)? == 1).then_some(at)
    }

    /// The same record without its payload (for a client that may see state only).
    pub fn without_payload(&self) -> Self {
        let Some(at) = self.payload_flag() else {
            return self.clone();
        };
        let mut body = self.body()[..=at].to_vec();
        body[at] = 0;
        Self::from_body(&body)
    }
}

/// What every record starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// The run.
    pub run: [u8; 16],
    /// Cycle, counted from 0.
    pub cycle: u32,
    /// Sequence over all node and cycle records of a run; a gap is what was dropped. Topology: 0.
    pub seq: u32,
}

/// A port in a [`Shape`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapePort {
    /// Name.
    pub name: String,
    /// `data` or `control`.
    pub channel: String,
    /// Payload type.
    pub data_type: String,
}

/// A node in a [`Shape`]. There is deliberately no config: this goes to whoever attaches, and a
/// config holds addresses, paths and credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShapeNode {
    /// Instance id.
    pub id: String,
    /// `integration-module`, `embedded-primitive` or `runtime-builtin`.
    pub kind: String,
    /// `source`, `compute`, `classify`, `flow`, `sink` or `value`.
    pub category: String,
    /// `id@version` of a module.
    pub module: String,
    /// Primitive kind.
    pub primitive: String,
    /// Builtin contract.
    pub builtin: String,
    /// Inputs.
    pub inputs: Vec<ShapePort>,
    /// Outputs.
    pub outputs: Vec<ShapePort>,
}

/// An edge in a [`Shape`]: `(control, from node, from port, to node, to port)`.
pub type ShapeEdge = (bool, String, String, String, String);

/// The graph's shape.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shape {
    /// Pipeline name.
    pub name: String,
    /// Nodes.
    pub nodes: Vec<ShapeNode>,
    /// Edges.
    pub edges: Vec<ShapeEdge>,
}

/// One node execution (or skip) in one cycle.
#[derive(Debug, Clone, Default)]
pub struct Transition<'a> {
    /// Node id.
    pub node: &'a str,
    /// Output port, `""` when none or not known.
    pub port: &'a str,
    /// Execution time.
    pub micros: i64,
    /// It produced something.
    pub has_output: bool,
    /// It failed.
    pub faulted: bool,
    /// Size of the output on `port`, -1 when there is none or the node is not published.
    pub bytes: i64,
}

struct Writer(Vec<u8>);

impl Writer {
    fn new(kind: u8, h: Header, capacity: usize) -> Self {
        let mut w = Self(Vec::with_capacity(4 + HEADER + capacity));
        w.0.extend_from_slice(&[0; 4]);
        w.0.extend_from_slice(&MAGIC.to_le_bytes());
        w.0.extend_from_slice(&[VERSION, kind]);
        w.0.extend_from_slice(&h.run);
        w.u32(h.cycle);
        w.u32(h.seq);
        w
    }

    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn i64(&mut self, v: i64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn str(&mut self, s: &str) {
        let mut end = s.len().min(usize::from(u16::MAX));
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        self.0.extend_from_slice(&(end as u16).to_le_bytes());
        self.0.extend_from_slice(&s.as_bytes()[..end]);
    }

    fn ports(&mut self, ports: &[ShapePort]) {
        self.u32(ports.len() as u32);
        for p in ports {
            self.str(&p.name);
            self.str(&p.channel);
            self.str(&p.data_type);
        }
    }

    fn finish(mut self) -> Record {
        let len = (self.0.len() - 4) as u32;
        self.0[..4].copy_from_slice(&len.to_le_bytes());
        Record(Arc::new(self.0))
    }
}

/// A `cycle` record.
pub fn cycle(h: Header, total: u32, accepted: u32, this_accepted: bool, elapsed_ms: i64) -> Record {
    let mut w = Writer::new(CYCLE, h, 17);
    w.u32(total);
    w.u32(accepted);
    w.0.push(u8::from(this_accepted));
    w.i64(elapsed_ms);
    w.finish()
}

fn transition(h: Header, t: &Transition<'_>, payload: usize) -> Writer {
    let mut w = Writer::new(NODE, h, 32 + t.node.len() + t.port.len() + payload);
    w.str(t.node);
    w.str(t.port);
    w.i64(t.micros);
    w.0.push(u8::from(t.has_output) | (u8::from(t.faulted) << 1));
    w.i64(t.bytes);
    w.0.push(u8::from(payload > 0));
    w
}

/// A `node` record without a payload.
pub fn node(h: Header, t: &Transition<'_>) -> Record {
    transition(h, t, 0).finish()
}

/// A `node` record that carries `descriptor` and `bytes`. Falls back to a record without them when
/// the descriptor cannot be written.
pub fn node_with(h: Header, t: &Transition<'_>, descriptor: &Descriptor, bytes: &[u8]) -> Record {
    let mut head = [0u8; DESCRIPTOR];
    if descriptor.write_header(&mut head).is_err() {
        return node(h, t);
    }
    let mut w = transition(h, t, DESCRIPTOR + bytes.len());
    w.0.extend_from_slice(&head);
    w.0.extend_from_slice(bytes);
    w.finish()
}

/// The descriptor of `bytes` of JSON text.
pub fn json_descriptor(bytes: &[u8]) -> Descriptor {
    Descriptor {
        media: MediaType::Json,
        element: ElementType::U8,
        shape: vec![bytes.len() as u64],
        epoch: 0,
    }
}

/// A value as JSON text, for the kinds that have no payload of their own. `None` for the others.
pub fn as_json(value: &Value) -> Option<Vec<u8>> {
    let v = match value {
        Value::Json(v) | Value::Scalar(v) => return serde_json::to_vec(v).ok(),
        Value::Classification(Classification {
            label,
            measurement,
            unit,
            details,
        }) => json!({"label": label, "measurement": measurement, "unit": unit, "details": details}),
        _ => return None,
    };
    serde_json::to_vec(&v).ok()
}

/// A `topology` record.
pub fn topology(run: [u8; 16], shape: &Shape) -> Record {
    let h = Header {
        run,
        cycle: 0,
        seq: 0,
    };
    let mut w = Writer::new(TOPOLOGY, h, 1024);
    w.str(&shape.name);
    w.u32(shape.nodes.len() as u32);
    for n in &shape.nodes {
        w.str(&n.id);
        w.str(&n.id); // display name: the Rust graph has none
        w.str(&n.kind);
        w.str(&n.category);
        w.str(&n.module);
        w.str(&n.primitive);
        w.str(&n.builtin);
        w.ports(&n.inputs);
        w.ports(&n.outputs);
    }
    w.u32(shape.edges.len() as u32);
    for (control, from, from_port, to, to_port) in &shape.edges {
        w.str(&format!("{from}.{from_port}->{to}.{to_port}"));
        w.str(if *control { "control" } else { "data" });
        w.str(from);
        w.str(from_port);
        w.str(to);
        w.str(to_port);
    }
    w.finish()
}

/// A payload as received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    /// Media type (0 blob, 1 tensor, 2 image, 3 JSON).
    pub media: u16,
    /// Element type (0 = u8, see `mvf_memory::ElementType`).
    pub element: u8,
    /// Shape.
    pub shape: Vec<i64>,
    /// The bytes.
    pub bytes: Vec<u8>,
}

/// A decoded record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decoded {
    /// A completed cycle.
    Cycle {
        /// Header.
        header: Header,
        /// Cycles completed so far.
        total: u32,
        /// Cycles in which a last node of the graph ran.
        accepted: u32,
        /// Whether this one did.
        this_accepted: bool,
        /// Milliseconds since the run started.
        elapsed_ms: i64,
    },
    /// A node execution.
    Node {
        /// Header.
        header: Header,
        /// Node id.
        node: String,
        /// Output port.
        port: String,
        /// Execution time.
        micros: i64,
        /// It produced something.
        has_output: bool,
        /// It failed.
        faulted: bool,
        /// Output size, or -1.
        bytes: i64,
        /// The output itself.
        payload: Option<Received>,
    },
    /// The graph's shape.
    Topology {
        /// Header.
        header: Header,
        /// The shape.
        shape: Shape,
    },
}

const CUT: &str = "the record is cut short";

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let (a, b) = self.0.split_at_checked(n).ok_or(CUT)?;
        self.0 = b;
        Ok(a)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        self.take(N)?.try_into().map_err(|_| CUT.to_string())
    }

    fn u8(&mut self) -> Result<u8, String> {
        self.array::<1>().map(|b| b[0])
    }

    fn u32(&mut self) -> Result<u32, String> {
        self.array().map(u32::from_le_bytes)
    }

    fn i64(&mut self) -> Result<i64, String> {
        self.array().map(i64::from_le_bytes)
    }

    fn str(&mut self) -> Result<String, String> {
        let n = u16::from_le_bytes(self.array()?);
        Ok(String::from_utf8_lossy(self.take(usize::from(n))?).into_owned())
    }

    fn ports(&mut self) -> Result<Vec<ShapePort>, String> {
        (0..self.u32()?)
            .map(|_| {
                Ok(ShapePort {
                    name: self.str()?,
                    channel: self.str()?,
                    data_type: self.str()?,
                })
            })
            .collect()
    }

    fn payload(&mut self) -> Result<Option<Received>, String> {
        if self.u8()? == 0 {
            return Ok(None);
        }
        let d = self.take(DESCRIPTOR)?;
        let rank = usize::from(d[15]).min(8);
        let shape = d[24..24 + rank * 8]
            .chunks_exact(8)
            .filter_map(|c| c.try_into().ok().map(i64::from_le_bytes))
            .collect();
        Ok(Some(Received {
            media: u16::from_le_bytes([d[12], d[13]]),
            element: d[14],
            shape,
            bytes: self.0.to_vec(),
        }))
    }
}

/// Decodes a record body.
pub fn decode(body: &[u8]) -> Result<Decoded, String> {
    let mut r = Reader(body);
    let magic = u16::from_le_bytes(r.array()?);
    if magic != MAGIC {
        return Err(format!("bad magic {magic:#06x}"));
    }
    let version = r.u8()?;
    if !(MIN_VERSION..=VERSION).contains(&version) {
        return Err(format!(
            "version {version}, this build reads {MIN_VERSION}..{VERSION}"
        ));
    }
    let kind = r.u8()?;
    let header = Header {
        run: r.array()?,
        cycle: r.u32()?,
        seq: r.u32()?,
    };
    match kind {
        CYCLE => Ok(Decoded::Cycle {
            header,
            total: r.u32()?,
            accepted: r.u32()?,
            this_accepted: r.u8()? != 0,
            elapsed_ms: r.i64()?,
        }),
        NODE => {
            let (node, port, micros, flags) = (r.str()?, r.str()?, r.i64()?, r.u8()?);
            Ok(Decoded::Node {
                header,
                node,
                port,
                micros,
                has_output: flags & 1 != 0,
                faulted: flags & 2 != 0,
                bytes: r.i64()?,
                payload: r.payload()?,
            })
        }
        TOPOLOGY => {
            let name = r.str()?;
            let mut nodes = Vec::new();
            for _ in 0..r.u32()? {
                let id = r.str()?;
                r.str()?;
                nodes.push(ShapeNode {
                    id,
                    kind: r.str()?,
                    category: r.str()?,
                    module: r.str()?,
                    primitive: r.str()?,
                    builtin: r.str()?,
                    inputs: r.ports()?,
                    outputs: r.ports()?,
                });
            }
            let mut edges = Vec::new();
            for _ in 0..r.u32()? {
                r.str()?;
                let control = r.str()? == "control";
                edges.push((control, r.str()?, r.str()?, r.str()?, r.str()?));
            }
            Ok(Decoded::Topology {
                header,
                shape: Shape { name, nodes, edges },
            })
        }
        k => Err(format!("unknown record kind {k}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: Header = Header {
        run: [
            0x33, 0x22, 0x11, 0x00, 0x55, 0x44, 0x77, 0x66, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ],
        cycle: 7,
        seq: 41,
    };

    fn hex(b: &[u8]) -> String {
        b.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn plain(s: &str) -> String {
        s.replace(' ', "")
    }

    /// The layout of the .NET encoder, written out by hand: any change here breaks its viewers.
    #[test]
    fn the_bytes_are_those_of_version_2() {
        let head = "4547 02 0K 33221100554477668899aabbccddeeff 07000000 29000000";
        let expected = head.replace('K', "0") + "08000000 06000000 01 d204000000000000";
        let r = cycle(H, 8, 6, true, 1234);
        assert_eq!(hex(r.body()), plain(&expected));
        assert_eq!(r.framed()[..4], (r.body().len() as u32).to_le_bytes());

        let t = Transition {
            node: "cam",
            port: "frame",
            micros: 482,
            has_output: true,
            faulted: false,
            bytes: 3,
        };
        let state = head.replace('K', "1")
            + "0300 63616d 0500 6672616d65 e201000000000000 01 0300000000000000";
        assert_eq!(hex(node(H, &t).body()), plain(&state) + "00");
        let with = node_with(H, &t, &Descriptor::image_u8(1, 1, 3), &[9, 8, 7]);
        // hasPayload, then the arena's own descriptor: `MVF1`, version 1, …
        let body = hex(with.body());
        assert!(
            body.starts_with(&(plain(&state) + "01 4d564631 0100").replace(' ', "")),
            "{body}"
        );
        assert!(body.ends_with("090807"));
        assert_eq!(
            with.body().len(),
            plain(&state).len() / 2 + 1 + DESCRIPTOR + 3
        );
        assert_eq!(with.without_payload(), node(H, &t));
        assert_eq!(node(H, &t).without_payload(), node(H, &t));
    }

    #[test]
    fn every_kind_is_read_back_and_a_cut_record_is_refused() {
        let port = |n: &str| ShapePort {
            name: n.into(),
            channel: "data".into(),
            data_type: "frame".into(),
        };
        let shape = Shape {
            name: "çizgi".into(),
            nodes: vec![ShapeNode {
                id: "cam".into(),
                kind: "integration-module".into(),
                category: "source".into(),
                module: "m@1.0.0".into(),
                outputs: vec![port("frame"), port("x")],
                ..ShapeNode::default()
            }],
            edges: vec![(true, "cam".into(), "frame".into(), "b".into(), "in".into())],
        };
        let t = Transition {
            node: "a",
            port: "p",
            bytes: 2,
            faulted: true,
            ..Transition::default()
        };
        let records = [
            topology(H.run, &shape),
            cycle(H, 1, 1, false, 5),
            node_with(H, &t, &json_descriptor(b"{}"), b"{}"),
        ];
        for r in &records {
            let mut stream = r.framed();
            assert_eq!(Record::read(&mut stream).expect("read").as_ref(), Some(r));
            assert_eq!(Record::read(&mut stream).expect("end"), None);
            assert!(decode(r.body()).is_ok());
            for cut in 0..r.without_payload().body().len() {
                assert!(decode(&r.body()[..cut]).is_err(), "cut at {cut}");
                assert!(Record::read(&mut &r.framed()[..cut + 1]).is_err());
            }
        }
        match decode(records[0].body()) {
            Ok(Decoded::Topology { shape: s, .. }) => assert_eq!(s, shape),
            other => panic!("{other:?}"),
        }
        match decode(records[2].body()) {
            Ok(Decoded::Node {
                payload: Some(p),
                faulted: true,
                has_output: false,
                ..
            }) => assert_eq!(
                (p.media, p.element, p.shape, p.bytes),
                (3, 0, vec![2], b"{}".to_vec())
            ),
            other => panic!("{other:?}"),
        }
        assert!(records[0].is_topology() && !records[1].is_topology());
        assert!(Record::read(&mut &[255u8, 255, 255, 255][..]).is_err());
        assert!(decode(&[0x45, 0x47, 3, 0]).is_err(), "a later version");
    }
}
