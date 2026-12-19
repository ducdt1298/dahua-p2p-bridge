//! PTCP ("phony TCP") wire format used by Dahua P2P on top of UDP.
//!
//! Every datagram: `"PTCP" | seq u32 | ack u32 | pid u32 | lmid u32 | rmid u32 | body`
//! (all big endian), reverse engineered from captures (see docs/protocol.md):
//!
//! * `seq`  — byte offset of `body` in the sender's stream (the 4-byte Sync counts).
//! * `ack`  — next byte expected from the peer (cumulative).
//! * `pid`  — `0x0002FFFF` on Sync; otherwise low 16 bits look like a receive
//!   window (`0xFFFF` minus unread bytes on the device side).
//! * `lmid` — sender's own id/timestamp; `rmid` echoes the peer's last `lmid`.
//!
//! An empty body is a pure ACK and occupies no sequence space.

pub const MAGIC: &[u8; 4] = b"PTCP";
pub const HEADER_LEN: usize = 24;
pub const SYNC_BODY: [u8; 4] = [0x00, 0x03, 0x01, 0x00];
pub const PID_SYNC: u32 = 0x0002_FFFF;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Header {
    pub seq: u32,
    pub ack: u32,
    pub pid: u32,
    pub lmid: u32,
    pub rmid: u32,
}

pub fn encode(h: &Header, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.extend_from_slice(MAGIC);
    for v in [h.seq, h.ack, h.pid, h.lmid, h.rmid] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    out.extend_from_slice(body);
    out
}

pub fn decode(buf: &[u8]) -> Option<(Header, &[u8])> {
    if buf.len() < HEADER_LEN || &buf[0..4] != MAGIC {
        return None;
    }
    let r = |i: usize| u32::from_be_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
    Some((
        Header {
            seq: r(4),
            ack: r(8),
            pid: r(12),
            lmid: r(16),
            rmid: r(20),
        },
        &buf[HEADER_LEN..],
    ))
}

/// Parsed PTCP message body.
#[derive(Debug, PartialEq, Eq)]
pub enum Body<'a> {
    Empty,
    Sync,
    /// 0x10: tunneled TCP data for a realm (connection id).
    Payload {
        realm: u32,
        data: &'a [u8],
    },
    /// 0x11: open a connection to `port` on the device.
    Bind {
        realm: u32,
        port: u32,
    },
    /// 0x12: connection status, e.g. `CONN` / `DISC`.
    Status {
        realm: u32,
        status: &'a [u8],
    },
    /// 0x13: keep-alive.
    Heartbeat,
    /// Anything else (handshake commands 0x17..0x1b etc).
    Other(&'a [u8]),
}

fn be(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

pub fn parse_body(b: &[u8]) -> Body<'_> {
    if b.is_empty() {
        return Body::Empty;
    }
    match b[0] {
        0x00 if b == SYNC_BODY => Body::Sync,
        0x10 if b.len() >= 12 => {
            let len = (be(b, 0) & 0xFFFF) as usize;
            let data = &b[12..];
            if data.len() != len {
                return Body::Other(b);
            }
            Body::Payload {
                realm: be(b, 4),
                data,
            }
        }
        0x11 if b.len() >= 16 => Body::Bind {
            realm: be(b, 4),
            port: be(b, 12),
        },
        0x12 if b.len() >= 12 => Body::Status {
            realm: be(b, 4),
            status: &b[12..],
        },
        0x13 => Body::Heartbeat,
        _ => Body::Other(b),
    }
}

pub fn payload(realm: u32, data: &[u8]) -> Vec<u8> {
    assert!(data.len() <= 0xFFFF);
    let mut out = Vec::with_capacity(12 + data.len());
    out.extend_from_slice(&(0x1000_0000u32 | data.len() as u32).to_be_bytes());
    out.extend_from_slice(&realm.to_be_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(data);
    out
}

pub fn bind(realm: u32, port: u16) -> Vec<u8> {
    let mut out = vec![0x11, 0, 0, 0];
    out.extend_from_slice(&realm.to_be_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(port as u32).to_be_bytes());
    out.extend_from_slice(&[127, 0, 0, 1]);
    out
}

pub fn status(realm: u32, s: &[u8]) -> Vec<u8> {
    let mut out = vec![0x12, 0, 0, 0];
    out.extend_from_slice(&realm.to_be_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(s);
    out
}

pub fn heartbeat() -> Vec<u8> {
    let mut out = vec![0x13, 0, 0, 0];
    out.extend_from_slice(&[0; 8]);
    out
}

/// Wrapping sequence comparison: `a < b`.
pub fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

pub fn seq_le(a: u32, b: u32) -> bool {
    a == b || seq_lt(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip() {
        let h = Header {
            seq: 1,
            ack: 2,
            pid: 3,
            lmid: 4,
            rmid: 5,
        };
        let buf = encode(&h, b"xyz");
        let (h2, body) = decode(&buf).unwrap();
        assert_eq!(h, h2);
        assert_eq!(body, b"xyz");
    }

    #[test]
    fn bodies() {
        let p = payload(0xdeadbeef, b"hello");
        assert_eq!(
            parse_body(&p),
            Body::Payload {
                realm: 0xdeadbeef,
                data: b"hello"
            }
        );
        // matches bytes seen on the wire from dh-p2p
        assert_eq!(
            bind(0x01020304, 554),
            vec![0x11, 0, 0, 0, 1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 2, 0x2a, 127, 0, 0, 1]
        );
        assert_eq!(
            parse_body(&bind(7, 554)),
            Body::Bind {
                realm: 7,
                port: 554
            }
        );
        assert_eq!(
            parse_body(&status(9, b"CONN")),
            Body::Status {
                realm: 9,
                status: b"CONN"
            }
        );
        assert_eq!(parse_body(&heartbeat()), Body::Heartbeat);
        assert_eq!(parse_body(&SYNC_BODY), Body::Sync);
        assert_eq!(heartbeat().len(), 12);
    }

    #[test]
    fn seq_wrap() {
        assert!(seq_lt(0xFFFF_FFF0, 0x10));
        assert!(!seq_lt(0x10, 0xFFFF_FFF0));
        assert!(seq_le(5, 5));
    }
}
